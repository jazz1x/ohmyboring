//! `drudge card repair-judge` — `agents/slack/card_repair_judge.py` `main()`: once a day, before
//! the morning card, a model sorts the candidate groups of 「이름 맞추기」 into same name, common
//! phrase or unsure, and one event per group says so.
//!
//! The run reads the door (the groups, then four event windows by name, then the facts under each
//! group it picks), asks Ollama's native `/api/chat` once per group that has facts, and writes
//! `repair_judged` / `repair_judge_failed` rows through the same writer the hooks use. It never
//! merges anything: a merge has no undo yet.
//!
//! `tests/repair_judge_parity.rs` runs both against a fake door and a fake Ollama and compares what
//! they send, store and print. Only that test calls this today; the card runner (`card_runner.py`)
//! moves over in S9-5.

mod door;
mod fold;
mod prompt;

use crate::hook::events;
use crate::hook::pyfmt::{collapse, py_repr_value, py_str, py_type_name, strip};
use crate::hook::{Env, Outcome};
use crate::llm::ollama::{ChatRequest, Message, OllamaChat, OllamaError};
use crate::weekly::Clock;
use door::Door;
use fold::OwnerComment;
use prompt::Parsed;
use serde_json::{Map, Value, json};

/// A run asks the model at most this many times: the door's order (most rows first) until the
/// cap, the rest tomorrow.
pub(crate) const DAILY_JUDGE_CAP: usize = 20;
/// The door's own `_MAX_REPAIR_LIMIT`.
pub(crate) const DOOR_GROUP_LIMIT: u32 = 50;
pub(crate) const EVENTS_LIMIT: u32 = 1000;
const NO_FACTS_REASON: &str = "이 주제로 남은 사실이 없어 가를 근거가 없다";
const JUDGED_WINDOW_HOURS: u32 = 24 * 30;
const REVIEW_WINDOW_HOURS: u32 = 168;
const COMMENT_WINDOW_HOURS: u32 = 168;
pub(crate) const JUDGE_REASON_MAX: usize = 400;
pub(crate) const COMMENTS_IN_PROMPT: usize = 5;
/// Bumped whenever the question changes; a judgment asked under another version is not read.
pub(crate) const PROMPT_VERSION: i32 = 2;
const JUDGE: &str = "agent:repair-judge";
pub(crate) const VERDICTS: [&str; 3] = ["same_name", "generic", "unsure"];
const DEFAULT_MODEL: &str = "gemma4:12b";
const NUM_CTX: u32 = 16384;
const DEFAULT_ENGINE_TIMEOUT: f64 = 30.0;

/// One group of the door's `/repairs/split-subjects`, as the door sent it. The keys the run needs
/// are read where Python reads them, so a group missing one ends the run at the same step.
pub(crate) type Group = Map<String, Value>;

/// How a run ends early. `Refused` is what `main` catches (`ValueError`, `OSError`): one line,
/// exit 3. `Crashed` is what nothing catches (a traceback in Python): exit 1.
#[derive(Debug)]
pub(crate) enum Stop {
    Refused(String),
    Crashed(String),
}

fn key_error(key: &str) -> Stop {
    Stop::Crashed(format!("KeyError: {}", crate::verdict_window::py_repr(key)))
}

/// `str(v)` of a JSON-decoded value: lists and dicts print as Python prints them.
pub(crate) fn text_of(v: &Value) -> String {
    match v {
        Value::Array(_) | Value::Object(_) => py_repr_value(v),
        other => py_str(other),
    }
}

/// `for item in value` over what the door sent: a list, a string (its characters) or a dict
/// (its keys); anything else is the `TypeError` Python raises.
fn items_of(v: &Value) -> Result<Vec<Value>, Stop> {
    match v {
        Value::Array(items) => Ok(items.clone()),
        Value::String(s) => Ok(s.chars().map(|c| Value::String(c.to_string())).collect()),
        Value::Object(map) => Ok(map.keys().map(|k| Value::String(k.clone())).collect()),
        other => Err(Stop::Crashed(format!(
            "TypeError: '{}' object is not iterable",
            py_type_name(other)
        ))),
    }
}

/// `str(group["subject"])`.
pub(crate) fn subject_of(group: &Group) -> Result<String, Stop> {
    group
        .get("subject")
        .map(text_of)
        .ok_or_else(|| key_error("subject"))
}

/// `[str(v) for v in group["variants"]]`, in the order the door gave them.
pub(crate) fn variants_of(group: &Group) -> Result<Vec<String>, Stop> {
    let raw = group.get("variants").ok_or_else(|| key_error("variants"))?;
    Ok(items_of(raw)?.iter().map(text_of).collect())
}

/// `os.environ.get("CARD_ENGINE_TIMEOUT") or "30"` as `float(...)`, which Python does at import.
fn engine_timeout(env: &Env) -> Result<f64, String> {
    let Some(raw) = env.nonempty("CARD_ENGINE_TIMEOUT") else {
        return Ok(DEFAULT_ENGINE_TIMEOUT);
    };
    strip(raw).parse::<f64>().map_err(|_| {
        format!(
            "ValueError: could not convert string to float: {}",
            crate::verdict_window::py_repr(raw)
        )
    })
}

/// A judgment pydantic would refuse: a group with fewer than two spellings is no group.
fn too_few_variants(model: &str, variants: &[String]) -> Stop {
    let shown: Vec<String> = variants
        .iter()
        .map(|v| crate::verdict_window::py_repr(v))
        .collect();
    Stop::Refused(format!(
        "1 validation error for {model} variants List should have at least 2 items after validation, not {} [type=too_short, input_value=[{}], input_type=list]",
        variants.len(),
        shown.join(", ")
    ))
}

fn stop_of(error: &OllamaError) -> Stop {
    let text = crate::llm::ollama::one_line(error);
    match error {
        OllamaError::NoData | OllamaError::BadLine(_) | OllamaError::Invalid(_) => {
            Stop::Refused(text)
        }
        _ => Stop::Crashed(text),
    }
}

/// What one group's run leaves behind: the event to write and whether it counts as a judgment.
struct Answer {
    event: &'static str,
    fields: Vec<(&'static str, Value)>,
    judged: bool,
}

fn answer_of(
    parsed: Parsed,
    subject: &str,
    variants: &[String],
    comment_ids: &[i64],
) -> Result<Answer, Stop> {
    let spellings = Value::Array(variants.iter().cloned().map(Value::String).collect());
    match parsed {
        Parsed::Failed(reason) => {
            if variants.len() < 2 {
                return Err(too_few_variants("RepairJudgeFailed", variants));
            }
            Ok(Answer {
                event: "repair_judge_failed",
                fields: vec![
                    ("subject", json!(subject)),
                    ("variants", spellings),
                    ("reason", json!(reason)),
                ],
                judged: false,
            })
        }
        Parsed::Judged { verdict, reason } => {
            if variants.len() < 2 {
                return Err(too_few_variants("RepairJudgment", variants));
            }
            Ok(Answer {
                event: "repair_judged",
                fields: vec![
                    ("subject", json!(subject)),
                    ("variants", spellings),
                    ("verdict", json!(verdict)),
                    ("reason", json!(reason)),
                    ("judge", json!(JUDGE)),
                    ("prompt_version", json!(PROMPT_VERSION)),
                    ("comment_ids", json!(comment_ids)),
                ],
                judged: true,
            })
        }
    }
}

/// Everything the run reads before it asks the model anything.
struct Day {
    groups: Vec<Group>,
    judged_at: std::collections::BTreeMap<fold::Key, String>,
    reviews: std::collections::BTreeMap<String, Vec<Map<String, Value>>>,
    comments: std::collections::BTreeMap<String, Vec<OwnerComment>>,
    unclear: std::collections::BTreeMap<String, bool>,
}

/// The reads of `main()`, in its order — the door sees the requests in the same order.
async fn read_day(door: &Door) -> Result<Day, Stop> {
    let groups = door.groups().await?;
    let judged_at = fold::judged(&door.events("repair_judged", JUDGED_WINDOW_HOURS).await?)?;
    let reviews = fold::reviews(&door.events("repair_reviewed", REVIEW_WINDOW_HOURS).await?)?;
    let comment_rows = door.events("card_comment", COMMENT_WINDOW_HOURS).await?;
    let subjects = fold::subjects(&groups)?;
    let comments = fold::comments_by_subject(&comment_rows, &subjects)?;
    let unclear_rows = door.events("card_unclear", COMMENT_WINDOW_HOURS).await?;
    let unclear = fold::unclear_by_subject(&unclear_rows, &subjects);
    Ok(Day {
        groups,
        judged_at,
        reviews,
        comments,
        unclear,
    })
}

async fn judge_day(
    env: &Env,
    clock: Clock,
    timeout: f64,
    diag: &mut Outcome,
) -> Result<(usize, usize), Stop> {
    let door = Door::new(&env.door_url(), timeout).map_err(Stop::Crashed)?;
    let day = read_day(&door).await?;
    let reopened = fold::reopened(&day.judged_at, &day.comments);
    let model = env.nonempty("CARD_MODEL").unwrap_or(DEFAULT_MODEL);
    let chat =
        OllamaChat::from_host(env.get("OLLAMA_HOST").unwrap_or("")).map_err(Stop::Refused)?;

    let (mut judged, mut failed) = (0, 0);
    for group in fold::pick(&day.groups, &day.judged_at, &reopened)? {
        let subject = subject_of(group)?;
        let mut variants = variants_of(group)?;
        variants.sort();
        let facts = door.samples(&variants).await?;
        let comments = day.comments.get(&subject).map_or(&[][..], Vec::as_slice);
        let read = &comments[..comments.len().min(COMMENTS_IN_PROMPT)];
        let answer = if facts.is_empty() {
            let parsed = Parsed::Judged {
                verdict: "unsure".to_owned(),
                reason: NO_FACTS_REASON.to_owned(),
            };
            answer_of(parsed, &subject, &variants, &[])?
        } else {
            let reviews = day.reviews.get(&subject).map_or(&[][..], Vec::as_slice);
            let unclear = day.unclear.get(&subject).copied().unwrap_or(false);
            let question = prompt::build_prompt(group, reviews, &facts, read, unclear)?;
            let raw = chat
                .chat(&ChatRequest {
                    model,
                    messages: &[Message {
                        role: "user",
                        content: &question,
                    }],
                    format: Some(json!("json")),
                    temperature: Some(0.0),
                    num_ctx: Some(NUM_CTX),
                    think: Some(false),
                })
                .await
                .map_err(|e| stop_of(&e))?;
            let ids: Vec<i64> = read.iter().map(|c| c.id).collect();
            answer_of(prompt::parse(&raw), &subject, &variants, &ids)?
        };
        events::append_at(
            env,
            "slack-card",
            answer.event,
            "ok",
            &answer.fields,
            diag,
            clock.now(),
        )
        .await
        .map_err(|e| {
            let text = e.to_string();
            Stop::Refused(
                text.strip_prefix("ValueError: ")
                    .unwrap_or(&text)
                    .to_owned(),
            )
        })?;
        if answer.judged {
            judged += 1;
        } else {
            failed += 1;
        }
    }
    Ok((judged, failed))
}

/// `card_repair_judge.main()`: exit 2 without a door, 3 for a run refused (a dead door, a clipped
/// window, a malformed row), 4 when every group failed, 1 for what Python does not catch.
pub async fn run(env: &Env, clock: Clock) -> Outcome {
    let said = |text: &str| format!("[repair-judge] {text}\n");
    let timeout = match engine_timeout(env) {
        Ok(secs) => secs,
        Err(why) => {
            return Outcome {
                stderr: said(&why),
                exit: 1,
                ..Outcome::default()
            };
        }
    };
    if env.nonempty("BORING_DOOR_URL").is_none() {
        return Outcome {
            stderr: said("BORING_DOOR_URL must be set — 판정은 문을 통해 읽고 쓴다"),
            exit: 2,
            ..Outcome::default()
        };
    }
    // what the event log said on the way (`out.stderr`) was printed before the ending
    let mut out = Outcome::default();
    match judge_day(env, clock, timeout, &mut out).await {
        Ok((judged, failed)) => {
            out.stdout = format!("[repair-judge] judged={judged} failed={failed}\n");
            out.exit = if failed > 0 && judged == 0 { 4 } else { 0 };
        }
        Err(Stop::Refused(why)) => {
            out.stderr
                .push_str(&said(&format!("판정 거부: {}", collapse(&why))));
            out.exit = 3;
        }
        Err(Stop::Crashed(why)) => {
            out.stderr.push_str(&said(&why));
            out.exit = 1;
        }
    }
    out
}
