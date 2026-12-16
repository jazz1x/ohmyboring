//! `drudge card advice-write` — `agents/slack/card_advice_write.py` `main()` over
//! `card.build_advice_graph`: the pre-card advice step. Once a morning, before the card, it picks
//! the day's proposals the way the card's advise node used to, rewrites each once for a first-time
//! reader, and leaves one `card_advice_written` event per proposal and one `card_advice_run` event
//! per run. The 08:00 card then only reads them back.
//!
//! The graph is six straight nodes (read registers, cross-check, read history, advise, resolve,
//! store), so here they are six calls in a row. What the card will share with the morning step
//! (S9-4) lives in [`crate::card`]; this module is what only the advice step does: the model
//! calls, the grounding of what the model says, the rewrite and the two events.
//!
//! `tests/advice_write_parity.rs` runs both against a fake door and a fake Ollama and compares what
//! they send, store and print. Only that test calls this today; the card runner moves over in S9-5.

pub mod prompt;
pub mod revise;

use crate::card::cross_check::{Resolver, cross_check};
use crate::card::history::{History, past_verdicts};
use crate::card::py::{Exc, Py, sorted_keys_repr};
use crate::card::registers::{self, merge_candidates};
use crate::card::types::{Proposal, Resolved};
use crate::card::verdicts::{SUPPRESS_WINDOW_HOURS, resting_notes, suppressed};
use crate::card::{Stop, door::Door, env_float, pyd, search, stop_of, vault};
use crate::hook::events;
use crate::hook::pyfmt::{J, collapse, rstrip};
use crate::hook::{Env, Outcome};
use crate::llm::ollama::{ChatRequest, Message, OllamaChat};
use crate::verdict_window::py_repr;
use crate::weekly::Clock;
use prompt::{Advised, Sufficiency};
use revise::{Revise, revise};
use std::collections::BTreeMap;

/// The event the card reads.
pub const EVENT: &str = "card_advice_written";
/// One row per finished run, however many proposals it wrote — what says why a day's [`EVENT`]
/// rows are zero.
pub const RUN_EVENT: &str = "card_advice_run";
/// Bumped whenever the stored shape changes; the card reads only the version it knows.
pub const PROMPT_VERSION: i64 = 1;
/// One model call per candidate, at most this many tried per run.
pub const ADVISE_CALL_CAP: usize = 8;
/// How many proposals a run keeps.
pub const MAX_PROPOSALS: usize = 3;
/// The 「과거 결정」 block's size.
pub const DECISION_LINES: usize = 3;

const DEFAULT_MODEL: &str = "gemma4:12b";
const NUM_CTX: u32 = 16384;
const DEFAULT_ENGINE_TIMEOUT: f64 = 30.0;
const DEFAULT_REPAIR_TIMEOUT: f64 = 600.0;
const DEFAULT_ANSWERABLE_HOURS: f64 = 23.0;
const KST_HOURS: i64 = 9;

/// The model seam (`make_propose`): a prompt in, the raw completion out.
pub struct Model<'a> {
    pub chat: &'a OllamaChat,
    pub name: &'a str,
}

impl Model<'_> {
    pub async fn invoke(&self, prompt: &str) -> Result<String, Stop> {
        self.chat
            .chat(&ChatRequest {
                model: self.name,
                messages: &[Message {
                    role: "user",
                    content: prompt,
                }],
                format: Some(serde_json::json!("json")),
                temperature: Some(0.0),
                num_ctx: Some(NUM_CTX),
                think: Some(false),
            })
            .await
            .map_err(|e| stop_of(&e))
    }
}

/// `AdviseStats`, in its own field order.
#[derive(Debug, Default)]
struct Stats {
    calls: usize,
    proposals_passed: usize,
    not_worth: usize,
    ungrounded: usize,
    skipped_resting: usize,
    refetched_own_note: usize,
    not_worth_reasons: Vec<String>,
    ungrounded_reasons: Vec<String>,
    sufficiency_reasons: Vec<String>,
}

fn int(n: usize) -> J {
    J::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

fn strings(items: &[String]) -> J {
    J::Arr(items.iter().map(J::str).collect())
}

impl Stats {
    fn fields(&self) -> Vec<(&'static str, J)> {
        vec![
            ("calls", int(self.calls)),
            ("proposals_passed", int(self.proposals_passed)),
            ("not_worth", int(self.not_worth)),
            ("ungrounded", int(self.ungrounded)),
            ("skipped_resting", int(self.skipped_resting)),
            ("refetched_own_note", int(self.refetched_own_note)),
            ("not_worth_reasons", strings(&self.not_worth_reasons)),
            ("ungrounded_reasons", strings(&self.ungrounded_reasons)),
            ("sufficiency_reasons", strings(&self.sufficiency_reasons)),
        ]
    }
}

/// `card_advice_write.event_fields`.
fn written_fields(
    p: &Proposal,
    day: &str,
    run: &str,
    rank: usize,
    revise: Revise,
) -> Vec<(&'static str, J)> {
    vec![
        ("prompt_version", J::Int(PROMPT_VERSION)),
        ("day", J::str(day)),
        ("run", J::str(run)),
        ("rank", int(rank)),
        ("revise", J::str(revise.tag())),
        ("register", J::str(&p.register)),
        ("project", J::str(&p.project)),
        ("subject", J::str(&p.subject)),
        ("note", J::str(&p.note)),
        ("bottleneck", J::str(&p.bottleneck)),
        ("advice", J::str(&p.advice)),
        (
            "evidence",
            J::Arr(
                p.evidence
                    .iter()
                    .map(crate::card::types::Evidence::to_j)
                    .collect(),
            ),
        ),
    ]
}

/// What the resolve node counted besides the proposals it kept.
struct Resolution {
    kept: Vec<Proposal>,
    suppressed: usize,
    unresolved: usize,
    same_note: usize,
}

/// `datetime.now(KST).date().isoformat()`.
fn day_kst(now: chrono::DateTime<chrono::Utc>) -> String {
    (now + chrono::Duration::hours(KST_HOURS))
        .format("%Y-%m-%d")
        .to_string()
}

/// `datetime.isoformat()` of the run stamp.
fn run_stamp(now: chrono::DateTime<chrono::Utc>) -> String {
    let form = if now.timestamp_subsec_micros() == 0 {
        chrono::SecondsFormat::Secs
    } else {
        chrono::SecondsFormat::Micros
    };
    now.to_rfc3339_opts(form, false)
}

/// `Path(note).stem`.
fn stem(note: &str) -> String {
    let name = note
        .split('/')
        .rfind(|part| !part.is_empty() && *part != ".")
        .unwrap_or("");
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => name[..i].to_owned(),
        _ => name.to_owned(),
    }
}

/// `x in some_dict` hashes `x`: a list or a dict cannot be.
fn hashed(v: &Py) -> Result<(), Stop> {
    match v {
        Py::List(_) | Py::Dict(_) => {
            Err(Exc::new("TypeError", format!("unhashable type: '{}'", v.type_name())).crash())
        }
        _ => Ok(()),
    }
}

/// The newest `DECISION_LINES` decisions of `project` that resolve to a note, each led by its note
/// number, read once per project per run.
async fn decision_lines(
    door: &Door,
    cache: &mut Vec<(String, Vec<String>)>,
    project: &str,
) -> Result<Vec<String>, Stop> {
    if let Some((_, lines)) = cache.iter().find(|(p, _)| p == project) {
        return Ok(lines.clone());
    }
    let data = door.fetch("/decisions", project).await?;
    let answer = data.get("answer").map_err(Exc::crash)?;
    let items = data.get("items").map_err(Exc::crash)?;
    let (Some(Py::Str(answer)), Some(Py::List(items))) = (answer, items) else {
        return Err(Stop::Refused(format!(
            "register decisions: expected answer text and items, got keys {}",
            sorted_keys_repr(&data)
        )));
    };
    let mut path_of: Vec<(String, Py)> = Vec::new();
    for item in items {
        let subject = item.item("subject").map_err(Exc::crash)?;
        let path = item.item("source_path").map_err(Exc::crash)?;
        hashed(subject)?;
        if let Py::Str(s) = subject
            && !path_of.iter().any(|(k, _)| k == s)
        {
            path_of.push((s.clone(), path.clone()));
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for (subject, text) in prompt::parse_decision_rows(answer) {
        if lines.len() >= DECISION_LINES {
            break;
        }
        let Some((_, note)) = path_of.iter().find(|(k, _)| *k == subject) else {
            continue;
        };
        match note {
            Py::Str(note) if !note.is_empty() => lines.push(format!("{} — {text}", stem(note))),
            other if other.truthy() => {
                return Err(Exc::new(
                    "TypeError",
                    format!(
                        "argument should be a str or an os.PathLike object where __fspath__ returns a str, not '{}'",
                        other.type_name()
                    ),
                )
                .crash());
            }
            _ => {}
        }
    }
    cache.push((project.to_owned(), lines.clone()));
    Ok(lines)
}

/// `_note_texts_for_hits`: each unread hit's own note, read from the vault.
fn note_texts_for_hits(vault_dir: &str, hits: &[&Py]) -> Result<Vec<(String, String)>, Stop> {
    let mut out: Vec<(String, String)> = Vec::new();
    for hit in hits {
        let Some(note) = hit.get_truthy("source_path").map_err(Exc::crash)? else {
            continue;
        };
        hashed(note)?;
        if let Py::Str(note) = note {
            if out.iter().any(|(n, _)| n == note) {
                continue;
            }
            if let Some(text) = vault::read_note(vault_dir, note) {
                out.push((note.clone(), text));
            }
        } else {
            return Err(Exc::new(
                "AttributeError",
                format!(
                    "'{}' object has no attribute 'startswith'",
                    note.type_name()
                ),
            )
            .crash());
        }
    }
    Ok(out)
}

/// `h.get("source_path") not in note_texts`.
fn unread<'a>(hits: &'a [Py], read: &[(String, String)]) -> Result<Vec<&'a Py>, Stop> {
    let mut out = Vec::new();
    for hit in hits {
        let source = hit.get("source_path").map_err(Exc::crash)?;
        if let Some(source) = source {
            hashed(source)?;
        }
        let known = source
            .and_then(Py::as_str)
            .is_some_and(|s| read.iter().any(|(n, _)| n == s));
        if !known {
            out.push(hit);
        }
    }
    Ok(out)
}

struct Advise {
    proposals: Vec<Proposal>,
    stats: Stats,
    candidates: usize,
}

/// Everything `run` carries from node to node besides the reads themselves.
struct Run<'a> {
    env: &'a Env,
    door: &'a Door,
    model: &'a Model<'a>,
    lang: &'a str,
    vault: &'a str,
    clock: Clock,
}

/// A candidate's past record and the text of each note it names.
struct Grounding {
    hits: Vec<Py>,
    note_texts: Vec<(String, String)>,
}

/// The search hits for one candidate, the check that they carry its own note (a miss costs one
/// read of the note, which then rides first in the prompt's hits), and the notes' texts.
async fn ground(
    run: &Run<'_>,
    subject: &str,
    note: Option<&str>,
    recurrence: bool,
    stats: &mut Stats,
) -> Result<Grounding, Stop> {
    // A recurrence subject is a note path, and /search on that path answers unrelated notes
    // only — skip it; the check below reads the candidate's own note instead.
    let mut hits: Vec<Py> = if recurrence {
        Vec::new()
    } else {
        search::search(run.door, subject).await?
    };
    let mut note_texts: Vec<(String, String)> = Vec::new();
    match prompt::check_sufficiency(note, &hits).map_err(Exc::crash)? {
        Sufficiency::Sufficient => {}
        Sufficiency::MissingOwnNote(own) => match vault::read_note(run.vault, &own) {
            None => stats
                .sufficiency_reasons
                .push(format!("own note {own} absent from hits and unreadable")),
            Some(text) => {
                stats.refetched_own_note += 1;
                hits.insert(0, prompt::own_note_hit(&own, &text));
                let title = if recurrence {
                    prompt::note_title(&text)
                } else {
                    None
                };
                note_texts.push((own.clone(), text));
                if let Some(title) = title {
                    let mut extra = Vec::new();
                    for h in search::search(run.door, &title).await? {
                        let same = h
                            .get("source_path")
                            .map_err(Exc::crash)?
                            .and_then(Py::as_str)
                            == Some(own.as_str());
                        if !same {
                            extra.push(h);
                        }
                    }
                    extra.truncate(2);
                    hits.extend(extra);
                }
            }
        },
        Sufficiency::Unknown(reason) => stats.sufficiency_reasons.push(reason.to_owned()),
    }
    let more = {
        let pending = unread(&hits, &note_texts)?;
        note_texts_for_hits(run.vault, &pending)?
    };
    note_texts.extend(more);
    Ok(Grounding { hits, note_texts })
}

/// The bottleneck pick, one candidate at a time: up to [`MAX_PROPOSALS`] proposals, at most
/// [`ADVISE_CALL_CAP`] calls, shared across every active project. A candidate that fails to
/// ground is not an error — it just does not become a proposal, and its reason is kept.
async fn advise(
    run: &Run<'_>,
    resolver: &mut Resolver<'_>,
    all: &registers::ProjectRegisters,
    priority: &[(String, String)],
    history: &History,
    decisions: &mut Vec<(String, Vec<String>)>,
    out: &mut Outcome,
) -> Result<Advise, Stop> {
    let candidates = merge_candidates(all, priority);
    let mut proposals: Vec<Proposal> = Vec::new();
    let mut stats = Stats::default();
    let resting = resting_notes(history, run.clock.now())?;
    let mut warned_empty_vault = false;
    for (project, subject, register) in &candidates {
        if proposals.len() >= MAX_PROPOSALS || stats.calls >= ADVISE_CALL_CAP {
            break;
        }
        let recurrence = *register == "recurrences";
        let note: Option<String> = if recurrence {
            Some(subject.clone())
        } else {
            match resolver.resolve(subject, register).await? {
                Resolved::Note(n) => Some(n),
                Resolved::Unresolved { .. } => None,
            }
        };
        if note.as_ref().is_some_and(|n| resting.contains(n)) {
            stats.skipped_resting += 1;
            continue;
        }
        let Grounding { hits, note_texts } =
            ground(run, subject, note.as_deref(), recurrence, &mut stats).await?;
        if !hits.is_empty() && note_texts.is_empty() && !warned_empty_vault {
            // Search had something to say, but every note it pointed at came back unreadable — a
            // wrong BORING_VAULT_DIR looks identical to a quiet morning otherwise.
            out.warn(&format!(
                "[card] 검색 결과 {}건은 있었지만 노트 본문을 하나도 못 읽었다 — BORING_VAULT_DIR={} 확인",
                hits.len(),
                py_repr(run.vault)
            ));
            warned_empty_vault = true;
        }
        let lines = decision_lines(run.door, decisions, project).await?;
        let question = prompt::build_prompt(subject, register, &hits, run.lang, &lines)?;
        stats.calls += 1;
        let mut superseded_by: Vec<(String, Vec<String>)> = Vec::new();
        for h in &hits {
            let Some(source) = h.get_truthy("source_path").map_err(Exc::crash)? else {
                continue;
            };
            hashed(source)?;
            let names = prompt::superseded_names(h).map_err(Exc::crash)?;
            if let Py::Str(s) = source {
                superseded_by.push((s.clone(), names));
            }
        }
        let raw = run.model.invoke(&question).await?;
        match prompt::parse_advised(&raw, &note_texts, &superseded_by)? {
            Advised::Advice {
                bottleneck,
                advice,
                evidence,
            } => {
                if subject.is_empty() {
                    let e = pyd::string(&["subject".to_owned()], &Py::str(""), 1)
                        .err()
                        .map(|e| pyd::render("Proposal", &[e]));
                    return Err(Stop::Refused(e.unwrap_or_default()));
                }
                proposals.push(Proposal {
                    subject: subject.clone(),
                    note: String::new(),
                    project: project.clone(),
                    register: (*register).to_owned(),
                    bottleneck,
                    advice,
                    evidence,
                });
            }
            Advised::NotWorth(reason) => stats.not_worth_reasons.push(reason),
            Advised::Ungrounded(reason) => stats.ungrounded_reasons.push(reason),
        }
    }
    stats.proposals_passed = proposals.len();
    stats.not_worth = stats.not_worth_reasons.len();
    stats.ungrounded = stats.ungrounded_reasons.len();
    Ok(Advise {
        proposals,
        stats,
        candidates: candidates.len(),
    })
}

/// subject to note path, for whatever advise picked, then the 7-day / 72-hour suppression.
async fn resolve(
    run: &Run<'_>,
    resolver: &mut Resolver<'_>,
    proposals: Vec<Proposal>,
    history: &History,
) -> Result<Resolution, Stop> {
    let mut picked: Vec<Proposal> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let (mut unresolved, mut same_note) = (0, 0);
    for mut proposal in proposals {
        match resolver
            .resolve(&proposal.subject, &proposal.register)
            .await?
        {
            Resolved::Unresolved { .. } => unresolved += 1,
            Resolved::Note(note) if seen.contains(&note) => same_note += 1,
            Resolved::Note(note) => {
                seen.push(note.clone());
                proposal.note = note;
                picked.push(proposal);
            }
        }
    }
    let (kept, dropped) = suppressed(picked, history, run.clock.now())?;
    Ok(Resolution {
        kept,
        suppressed: dropped.len(),
        unresolved,
        same_note,
    })
}

/// What a failed event write ends the run as: `OSError`, which `main` catches.
fn write_failed(e: &std::io::Error) -> Stop {
    let text = e.to_string();
    Stop::Refused(
        text.strip_prefix("ValueError: ")
            .unwrap_or(&text)
            .to_owned(),
    )
}

async fn record(
    run: &Run<'_>,
    event: &str,
    fields: &[(&str, J)],
    out: &mut Outcome,
) -> Result<(), Stop> {
    events::append_ordered_at(
        run.env,
        "slack-card",
        event,
        "ok",
        fields,
        out,
        run.clock.now(),
    )
    .await
    .map_err(|e| write_failed(&e))
}

/// Each surviving proposal rewritten once and stored, rank in the order the card will show them;
/// then the one row that closes every run, zero proposals included.
async fn store(
    run: &Run<'_>,
    advised: &Advise,
    resolution: &Resolution,
    decisions: &[(String, Vec<String>)],
    out: &mut Outcome,
) -> Result<Vec<Revise>, Stop> {
    let stamp = run_stamp(run.clock.now());
    let day = day_kst(run.clock.now());
    let mut revisions = Vec::new();
    for (rank, proposal) in resolution.kept.iter().enumerate() {
        let revised = revise(proposal, run.model, run.lang).await?;
        revisions.push(revised.revise);
        let fields = written_fields(&revised.proposal, &day, &stamp, rank, revised.revise);
        record(run, EVENT, &fields, out).await?;
    }
    let seen = J::Obj(
        decisions
            .iter()
            .map(|(project, lines)| {
                let notes = lines
                    .iter()
                    .map(|l| J::str(l.split(" — ").next().unwrap_or("")))
                    .collect();
                (
                    project.clone(),
                    J::obj([("lines", int(lines.len())), ("notes", J::Arr(notes))]),
                )
            })
            .collect(),
    );
    let mut fields: Vec<(&str, J)> = vec![
        ("day", J::str(&day)),
        ("run", J::str(&stamp)),
        ("candidates", int(advised.candidates)),
    ];
    fields.extend(advised.stats.fields());
    fields.extend([
        ("unresolved", int(resolution.unresolved)),
        ("same_note", int(resolution.same_note)),
        ("suppressed", int(resolution.suppressed)),
        ("written", int(revisions.len())),
        ("decisions", seen),
    ]);
    record(run, RUN_EVENT, &fields, out).await?;
    Ok(revisions)
}

/// `boring_config.note_lang()` folded by `resolve_lang`: ko / ja / en stay, anything else reads as
/// English. A config that is wrong says so on stderr and reads as empty.
fn note_lang(env: &Env, out: &mut Outcome) -> Result<String, Stop> {
    use crate::card::pyjson::{JsonError, loads};
    let Some(path) = crate::hook::repo_table::discover_config(env) else {
        return Ok("en".to_owned());
    };
    let shown = path.display();
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            out.warn(&format!(
                "[boring_config] cannot read {shown}: {e} — using empty policy"
            ));
            return Ok("en".to_owned());
        }
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| Stop::Refused(crate::hook::pyfmt::utf8_error_text(&bytes, &e)))?;
    let doc = match loads(text) {
        Ok(doc) => doc,
        Err(JsonError::Decode { line, column, .. }) => {
            out.warn(&format!(
                "[boring_config] {shown} is not valid JSON ({line}:{column}) — using empty policy"
            ));
            return Ok("en".to_owned());
        }
        Err(JsonError::Unsupported(what)) => {
            return Err(Stop::Crashed(format!("unsupported: {what}")));
        }
    };
    let Some(raw) = doc.get_truthy("note_lang").map_err(Exc::crash)? else {
        return Ok("en".to_owned());
    };
    match raw.as_str() {
        Some(lang @ ("ko" | "ja" | "en")) => Ok(lang.to_owned()),
        Some("auto") => Ok("en".to_owned()),
        _ => {
            out.warn(&format!(
                "[boring_config] note_lang {} is not one of en/ko/ja/auto — using auto",
                raw.repr()
            ));
            Ok("en".to_owned())
        }
    }
}

/// The six nodes in order.
async fn graph(
    env: &Env,
    clock: Clock,
    timeout: f64,
    answerable_hours: f64,
    vault_dir: &str,
    out: &mut Outcome,
) -> Result<Vec<Revise>, Stop> {
    let door = Door::new(env, timeout).map_err(Stop::Crashed)?;
    // `_live_collaborators()`: the model first, then the language
    let chat =
        OllamaChat::from_host(env.get("OLLAMA_HOST").unwrap_or("")).map_err(Stop::Refused)?;
    let name = env.nonempty("CARD_MODEL").unwrap_or(DEFAULT_MODEL);
    let model = Model { chat: &chat, name };
    let lang = note_lang(env, out)?;
    let run = Run {
        env,
        door: &door,
        model: &model,
        lang: &lang,
        vault: vault_dir,
        clock,
    };
    let mut resolver = Resolver::new(&door);
    let all = registers::read_all(&door).await?;
    let checked = cross_check(&door, &mut resolver, &all).await?;
    let history = past_verdicts(&door, SUPPRESS_WINDOW_HOURS, answerable_hours).await?;
    let mut decisions: Vec<(String, Vec<String>)> = Vec::new();
    let advised = advise(
        &run,
        &mut resolver,
        &all,
        &checked.priority,
        &history,
        &mut decisions,
        out,
    )
    .await?;
    let resolution = resolve(&run, &mut resolver, advised.proposals.clone(), &history).await?;
    store(&run, &advised, &resolution, &decisions, out).await
}

/// `card_advice_write.main()`: exit 2 without a door, 4 for a vault with no notes, 3 for a run
/// refused (a dead door, a clipped window, a malformed row, an unusable model answer), 1 for what
/// Python does not catch.
pub async fn run(env: &Env, clock: Clock) -> Outcome {
    let said = |text: &str| format!("[advice-write] {text}\n");
    if env.nonempty("BORING_DOOR_URL").is_none() {
        return Outcome {
            stderr: said("BORING_DOOR_URL must be set — 조언은 문을 통해 읽고 쓴다"),
            exit: 2,
            ..Outcome::default()
        };
    }
    // the floats `import card` reads: the answerable window, then the two engine timeouts
    let floats = env_float(env, "CARD_ANSWERABLE_HOURS", DEFAULT_ANSWERABLE_HOURS).and_then(|a| {
        let engine = env_float(env, "CARD_ENGINE_TIMEOUT", DEFAULT_ENGINE_TIMEOUT)?;
        env_float(env, "CARD_REPAIR_TIMEOUT", DEFAULT_REPAIR_TIMEOUT)?;
        Ok((a, engine))
    });
    let (answerable_hours, timeout) = match floats {
        Ok(pair) => pair,
        Err(why) => {
            return Outcome {
                stderr: said(&why),
                exit: 1,
                ..Outcome::default()
            };
        }
    };
    let vault_dir = vault::vault_dir(env);
    if !vault::has_notes(&vault_dir) {
        return Outcome {
            stderr: said(&format!(
                "vault {} 에 노트(.md)가 0개 — 마운트·BORING_VAULT_DIR 확인",
                py_repr(&vault_dir)
            )),
            exit: 4,
            ..Outcome::default()
        };
    }
    // what the event log and the config said on the way was printed before the ending
    let mut out = Outcome::default();
    match graph(env, clock, timeout, answerable_hours, &vault_dir, &mut out).await {
        Ok(revisions) => {
            let mut tags: BTreeMap<&str, usize> = BTreeMap::new();
            for r in &revisions {
                *tags.entry(r.tag()).or_default() += 1;
            }
            let summary: Vec<String> = tags.iter().map(|(t, n)| format!("{t}={n}")).collect();
            let line = format!(
                "[advice-write] written={} {}",
                revisions.len(),
                summary.join(" ")
            );
            out.stdout = format!("{}\n", rstrip(&line));
            out.exit = 0;
        }
        Err(Stop::Refused(why)) => {
            out.stderr
                .push_str(&said(&format!("조언 거부: {}", collapse(&why))));
            out.exit = 3;
        }
        Err(Stop::Crashed(why)) => {
            out.stderr.push_str(&said(&why));
            out.exit = 1;
        }
    }
    out
}
