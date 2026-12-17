//! `drudge hook codex-distill` — `agents/codex/distill-session.py`, the hook the Codex collector
//! runs once per session it picks up: read the session's text, keep its head and tail when it is
//! long, queue it for the ingest worker.
//!
//! The model is not called here; the worker drains the queue. The order is the contract: stdin →
//! transcript file (exit 2) → throttle for anything but `SessionEnd` → origin and repo → read the
//! transcript → 500 characters (a short read of a large transcript is a retry, exit 1) → clamp →
//! the `input_budget` event → queue.

use super::pyfmt::{py_str, strip, truthy};
use super::queue::{self, QueueItem};
use super::transcript::{self, parse_line};
use super::{Crash, Env, Outcome, distill, events, markers, repo_table, str_or_empty};
use crate::verdict_window::py_repr;
use serde_json::{Map, Value, json};

const MIN_CHARS: usize = 500;
const AGENT: &str = "codex";
const EXTERNAL_IMPORT_MESSAGE: &str = "<EXTERNAL SESSION IMPORTED>";
/// An acknowledgement is not a session: the review flag is for a large transcript whose parse came
/// back short while the assistant had really answered (`MIN_SUBSTANTIVE_ASSISTANT_CHARS`).
const MIN_SUBSTANTIVE_ASSISTANT_CHARS: usize = 200;

/// What this process knows before it reads stdin: the knobs Python reads when it imports.
struct Imports {
    throttle_min: i64,
    clamp: i64,
}

fn imports(env: &Env, out: &mut Outcome) -> Result<Imports, Crash> {
    let throttle_min = distill::import_knobs(env)?;
    repo_table::import_time_notes(env, &mut out.stderr).map_err(Crash)?;
    let clamp = transcript::codex_distill_clamp(env)?;
    Ok(Imports {
        throttle_min,
        clamp,
    })
}

pub async fn run(stdin: &str, env: &Env) -> Outcome {
    super::collect::test_panic(stdin, env);
    let mut out = Outcome::default();
    let known = match imports(env, &mut out) {
        Ok(k) => k,
        Err(crash) => {
            out.warn(&format!("[omb-distill-codex] import failed: {crash}"));
            out.exit = 1;
            return out;
        }
    };
    match main(stdin, env, &known, &mut out).await {
        Ok(code) => {
            out.exit = code;
            out
        }
        Err(crash) => {
            out.stdout.clear();
            out.warn(&format!("[omb-distill-codex] crashed: {crash}"));
            out.exit = 1;
            out
        }
    }
}

/// `int(value)` of a JSON-decoded value: a number cuts at the point, a string must read as an
/// integer, anything else is the `TypeError` or `ValueError` Python raises.
fn py_int(v: &Value) -> Result<i64, Crash> {
    match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| {
                n.as_f64().filter(|f| f.is_finite()).map(|f| {
                    #[allow(clippy::cast_possible_truncation)]
                    let whole = f.trunc() as i64;
                    whole
                })
            })
            .ok_or_else(|| Crash("ValueError: cannot convert to int".to_owned())),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::String(s) => strip(s).parse::<i64>().map_err(|_| {
            Crash(format!(
                "ValueError: invalid literal for int() with base 10: {s:?}"
            ))
        }),
        other => Err(Crash(format!(
            "TypeError: int() argument must be a string or a number, not {}",
            super::pyfmt::py_type_name(other)
        ))),
    }
}

fn file_size(path: &str) -> Result<i64, Crash> {
    std::fs::metadata(path)
        .map_err(|e| Crash(format!("OSError: {e}")))
        .map(|m| i64::try_from(m.len()).unwrap_or(i64::MAX))
}

/// `_raw_bytes` — what the collector says the transcript weighs, else the file's size.
fn raw_bytes(data: &Map<String, Value>, path: &str) -> Result<i64, Crash> {
    match data.get("raw_bytes") {
        None | Some(Value::Null) => file_size(path),
        Some(v) => py_int(v),
    }
}

/// `_clamp_limit` — the collector's `distill_clamp`, else this process's own.
fn clamp_limit(data: &Map<String, Value>, own: i64) -> Result<i64, Crash> {
    match data.get("distill_clamp") {
        None | Some(Value::Null) => Ok(own),
        Some(v) => py_int(v),
    }
}

/// The text an assistant row carries, as `_has_substantive_assistant_turn` reads it.
fn assistant_text(obj: &Map<String, Value>) -> Result<String, Crash> {
    let empty = Map::new();
    // `payload = obj.get("payload") or {}` costs nothing in Python; it is `payload.get` on a row
    // of the right type that dies on a payload that is not an object, so the check waits for it.
    let payload_of = || -> Result<&Map<String, Value>, Crash> {
        match obj.get("payload") {
            None => Ok(&empty),
            Some(Value::Object(p)) => Ok(p),
            Some(v) if !truthy(v) => Ok(&empty),
            Some(_) => Err(Crash(
                "AttributeError: payload has no attribute 'get'".to_owned(),
            )),
        }
    };
    let kind = obj.get("type").and_then(Value::as_str);
    let text = if kind == Some("response_item")
        && payload_of()?.get("role").and_then(Value::as_str) == Some("assistant")
    {
        let payload = payload_of()?;
        match payload.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => {
                let mut texts = Vec::new();
                for part in parts {
                    let Some(part) = part.as_object() else {
                        continue;
                    };
                    if part.get("type").and_then(Value::as_str) != Some("output_text") {
                        continue;
                    }
                    match part.get("text") {
                        None => texts.push(String::new()),
                        Some(Value::String(s)) => texts.push(s.clone()),
                        Some(_) => {
                            return Err(Crash(
                                "TypeError: sequence item: expected str instance".to_owned(),
                            ));
                        }
                    }
                }
                texts.join(" ")
            }
            _ => String::new(),
        }
    } else if kind == Some("event_msg")
        && payload_of()?.get("type").and_then(Value::as_str) == Some("agent_message")
    {
        let payload = payload_of()?;
        let picked = ["last_agent_message", "message"]
            .iter()
            .filter_map(|k| payload.get(*k))
            .find(|v| truthy(v));
        match picked {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(Crash("AttributeError: no attribute 'strip'".to_owned())),
        }
    } else {
        String::new()
    };
    Ok(text)
}

/// `_has_substantive_assistant_turn` — the assistant wrote 200 characters that are not the
/// import placeholder.
fn has_substantive_assistant_turn(path: &str) -> Result<bool, Crash> {
    let mut total = 0usize;
    for line in transcript::read_lines(path)? {
        let line = line?;
        let Some(row) = parse_line(&line) else {
            continue;
        };
        let Value::Object(obj) = row else {
            return Err(Crash(
                "AttributeError: row has no attribute 'get'".to_owned(),
            ));
        };
        let text = assistant_text(&obj)?;
        let text = strip(&text);
        if !text.is_empty() && text != EXTERNAL_IMPORT_MESSAGE {
            total += text.chars().count();
            if total >= MIN_SUBSTANTIVE_ASSISTANT_CHARS {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// `should_retry_short_extract` — a short read of a transcript big enough to need review.
fn should_retry_short_extract(data: &Map<String, Value>, path: &str) -> Result<bool, Crash> {
    let min_raw = match data.get("min_raw_bytes_for_retry") {
        None | Some(Value::Null) => return Ok(false),
        Some(v) => v,
    };
    let raw = raw_bytes(data, path)?;
    Ok(raw >= py_int(min_raw)? && has_substantive_assistant_turn(path)?)
}

/// `distill_core._mark(session_id, retry=True, reason=…)` — a retry marker, unless the launcher
/// asked for none or there is no session to mark.
pub(super) fn mark_retry(
    env: &Env,
    session_id: &str,
    reason: &str,
    out: &mut Outcome,
) -> Result<(), Crash> {
    if env.nonempty("BORING_DISTILL_NO_MARK").is_some() || session_id.is_empty() {
        return Ok(());
    }
    markers::mark_retry(env, session_id, reason, out).map(|_| ())
}

/// A transcript that cannot be read (cut in the middle of a character, no permission, a row that
/// is not an object) used to end the run with exit 1 and no marker, so the next run took the very
/// same session first and everything behind it waited for ever. It is a failed attempt like any
/// other: a retry marker with the reason, a dead letter after the fifth, which `--strict` reports.
fn unreadable(env: &Env, session_id: &str, crash: &Crash, out: &mut Outcome) -> Result<i32, Crash> {
    out.warn(&format!(
        "[omb-distill-codex] crashed: {crash}; marked for retry"
    ));
    mark_retry(
        env,
        session_id,
        &format!("unreadable transcript: {crash}"),
        out,
    )?;
    Ok(1)
}

#[allow(clippy::too_many_lines)]
async fn main(stdin: &str, env: &Env, known: &Imports, out: &mut Outcome) -> Result<i32, Crash> {
    let data = match serde_json::from_str::<Value>(stdin) {
        Ok(Value::Object(map)) => map,
        Ok(_) => {
            return Err(Crash(
                "AttributeError: stdin JSON is not an object".to_owned(),
            ));
        }
        Err(e) => {
            out.warn(&format!("[omb-distill-codex] invalid stdin JSON: {e}"));
            return Ok(2);
        }
    };

    let transcript_path = str_or_empty(&data, "transcript_path")?;
    if transcript_path.is_empty() || !std::path::Path::new(transcript_path).exists() {
        out.warn(&format!(
            "[omb-distill-codex] transcript not found: {}",
            py_repr(transcript_path)
        ));
        return Ok(2);
    }

    // The marker id carries a prefix so Codex session ids never collide with Claude ids.
    let raw_session_id = data
        .get("session_id")
        .filter(|v| truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let session_id = if raw_session_id.is_empty() {
        String::new()
    } else {
        format!("codex-{raw_session_id}")
    };
    let is_final = data.get("hook_event_name").and_then(Value::as_str) == Some("SessionEnd");
    if !is_final && distill::throttled(env, known.throttle_min, &session_id) {
        return Ok(0);
    }

    let cwd = str_or_empty(&data, "cwd")?;
    let (origin, repo) = repo_table::origin_and_repo(env, cwd, &mut out.stderr).await;
    let read = match transcript::extract_codex(transcript_path, env) {
        Ok(read) => read,
        Err(crash) => return unreadable(env, &session_id, &crash, out),
    };
    let Some(read) = distill::settle_torn_tail(env, &session_id, "omb-distill-codex", read, out)?
    else {
        return Ok(0);
    };
    if read.skipped_lines > 0 {
        out.warn(&format!(
            "[omb-distill-codex] skipped {} unreadable transcript line(s)",
            read.skipped_lines
        ));
    }
    let text = read.text;
    if text.chars().count() < MIN_CHARS {
        let retry = match should_retry_short_extract(&data, transcript_path) {
            Ok(retry) => retry,
            Err(crash) => return unreadable(env, &session_id, &crash, out),
        };
        if retry {
            out.warn(
                "[omb-distill-codex] extracted text too short for large transcript; marked for retry",
            );
            mark_retry(env, &session_id, "remember failed", out)?;
            return Ok(1);
        }
        out.warn("[omb-distill-codex] transcript too short; skipping");
        distill::log_skip_event(env, &session_id, &origin, &repo, "too_short", out).await;
        distill::mark(env, &session_id)?;
        return Ok(0);
    }
    let source_chars = text.chars().count();
    let limit = clamp_limit(&data, known.clamp)?;
    let (text, was_clamped) = transcript::clamp_text(&text, limit);
    if was_clamped {
        out.warn(&format!(
            "[omb-distill-codex] transcript clamped to {} chars",
            text.chars().count()
        ));
    }
    events::try_append(
        env,
        "codex-distill",
        "input_budget",
        "ok",
        &[
            ("session_id", json!(session_id)),
            ("raw_bytes", json!(raw_bytes(&data, transcript_path)?)),
            ("source_chars", json!(source_chars)),
            ("emitted_chars", json!(text.chars().count())),
            ("distill_clamp", json!(limit)),
            ("clamped", json!(was_clamped)),
        ],
        out,
    )
    .await;

    let until = match transcript::last_timestamp(transcript_path, None) {
        Ok(until) => until,
        Err(crash) => return unreadable(env, &session_id, &crash, out),
    };
    #[allow(clippy::cast_precision_loss)]
    let now = chrono::Utc::now().timestamp_micros() as f64 / 1e6;
    let item = QueueItem {
        session_id,
        agent: AGENT.to_owned(),
        origin,
        repo,
        text,
        enqueued_at: now,
        since: None,
        until,
    };
    if queue::enqueue(env, &item, out).await? {
        out.warn("[omb-distill-codex] queued for hermes");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_count_is_an_integer_the_way_python_reads_one() {
        assert_eq!(py_int(&json!(5)).unwrap(), 5);
        assert_eq!(py_int(&json!(5.9)).unwrap(), 5);
        assert_eq!(py_int(&json!(" 7 ")).unwrap(), 7);
        assert_eq!(py_int(&json!(true)).unwrap(), 1);
        assert!(py_int(&json!("5.0")).is_err());
        assert!(py_int(&json!([1])).is_err());
    }
}
