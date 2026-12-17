//! `drudge hook distill` — `agents/claude-code/distill-session.py`, the SessionEnd and PreCompact
//! hook: record whether the session used what was injected, then queue the session's text for the
//! ingest worker.
//!
//! The order is the contract: stdin → transcript file (exit 2) → throttle for anything but
//! SessionEnd → origin and repo → read the transcript → SessionEnd scores the injections (before
//! the length gate, on purpose) → `BORING_DISTILL_SKIP` → automated run → the tail of a resumed
//! session → 500 characters → queue. The LLM is not called here; the worker drains the queue.

use super::pyfmt::{py_str, strip, truthy};
use super::queue::{self, QueueItem};
use super::{Crash, Env, Outcome, env_int, events, markers, repo_table, transcript, uptake};
use crate::verdict_window::py_repr;
use crate::workflow::{WorkflowNode, WorkflowOutcome};
use serde_json::{Map, Value, json};

const MIN_CHARS: usize = 500;
const AGENT: &str = "claude-code";
const ALLOWED_RESOLUTIONS: [&str; 4] = ["compact", "standard", "evidence", "forensic"];

/// `distill_settings.distill_resolution` — `BORING_DISTILL_RESOLUTION`, `evidence` when unset or
/// not one of the four levels (and then saying so).
pub(crate) fn resolution(env: &Env, out: &mut Outcome) -> String {
    let raw = env.get("BORING_DISTILL_RESOLUTION");
    let wanted = raw.filter(|r| !r.is_empty()).unwrap_or("evidence");
    let level = strip(wanted).to_lowercase();
    let level = if ALLOWED_RESOLUTIONS.contains(&level.as_str()) {
        level
    } else {
        "evidence".to_owned()
    };
    if let Some(raw) = raw.filter(|r| !r.is_empty())
        && !ALLOWED_RESOLUTIONS.contains(&strip(raw).to_lowercase().as_str())
    {
        out.warn(&format!(
            "[distill-session] invalid BORING_DISTILL_RESOLUTION={}; using 'evidence'",
            py_repr(raw)
        ));
    }
    level
}

/// `resolution_event.log_skip_event` — a skip named in the ledger instead of dropped in silence.
pub(super) async fn log_skip_event(
    env: &Env,
    session_id: &str,
    origin: &str,
    repo: &str,
    reason: &str,
    out: &mut Outcome,
) {
    let level = resolution(env, out);
    let (node, outcome) = (WorkflowNode::Skipped, WorkflowOutcome::Skip);
    events::try_append(
        env,
        "distill-session",
        "distill_resolution",
        "ok",
        &[
            ("session_id", json!(session_id)),
            ("origin", json!(origin)),
            ("repo", json!(repo)),
            ("resolution", json!(level)),
            ("verifier_status", json!("skipped")),
            ("missing_fields", json!([])),
            ("claim_count", json!(0)),
            ("numbers_seen", json!(0)),
            ("numbers_kept", json!(0)),
            ("remember_status", json!("skipped")),
            ("reason", json!(reason)),
            ("workflow", json!(crate::workflow::MEMORY_INGEST_GRAPH.name)),
            ("workflow_node", json!(node.as_str())),
            ("workflow_outcome", json!(outcome.as_str())),
        ],
        out,
    )
    .await;
}

/// `distill_core._mark` — a done marker, unless the launcher asked for none.
pub(super) fn mark(env: &Env, session_id: &str) -> Result<(), Crash> {
    if env.nonempty("BORING_DISTILL_NO_MARK").is_some() || session_id.is_empty() {
        return Ok(());
    }
    markers::mark_done(env, session_id, None)
}

/// A read whose last line stops inside a character is a session still being written: it is read
/// again later (`None`, nothing queued, no done marker) until the cut has stayed for four tries,
/// then it is taken as final and counted as an unreadable line.
pub(crate) fn settle_torn_tail(
    env: &Env,
    session_id: &str,
    tag: &str,
    mut read: transcript::Read,
    out: &mut Outcome,
) -> Result<Option<transcript::Read>, Crash> {
    if !read.torn_tail {
        return Ok(Some(read));
    }
    if markers::defer_torn_tail(env, session_id, out)? {
        out.warn(&format!(
            "[{tag}] transcript ends inside a character (still being written); read again later"
        ));
        return Ok(None);
    }
    read.skipped_lines += 1;
    Ok(Some(read))
}

/// `distill_core.is_automated_run` — the first `[user]` turn opens like a tool driving itself.
fn is_automated_run(text: &str) -> bool {
    for line in super::pyfmt::splitlines(text) {
        let Some(rest) = line.strip_prefix("[user]") else {
            continue;
        };
        let opening = strip(rest).to_lowercase();
        return uptake::AUTOMATED_RUN_OPENINGS
            .iter()
            .any(|m| opening.starts_with(m));
    }
    false
}

fn crash_outcome(mut out: Outcome, crash: &Crash) -> Outcome {
    out.stdout.clear();
    out.warn(&format!("[omb-distill] crashed: {crash}"));
    out.exit = 1;
    out
}

/// What this process knows before it reads stdin: the knobs Python reads when it imports.
struct Imports {
    throttle_min: i64,
    format: String,
}

/// The two module-level integers every hook that imports `distill_core` and `transcript` reads.
pub(crate) fn import_knobs(env: &Env) -> Result<i64, Crash> {
    let throttle_min = env_int(env, "DISTILL_THROTTLE_MIN", 25)?;
    env_int(env, "CLAUDE_TOOL_ARG_CHARS", 200)?;
    env_int(env, "CODEX_TOOL_ARG_CHARS", 200)?;
    Ok(throttle_min)
}

fn imports(env: &Env, out: &mut Outcome) -> Result<Imports, Crash> {
    let throttle_min = import_knobs(env)?;
    let format = repo_table::import_time_format(env, &mut out.stderr).map_err(Crash)?;
    Ok(Imports {
        throttle_min,
        format,
    })
}

pub async fn run(stdin: &str, env: &Env) -> Outcome {
    super::collect::test_panic(stdin, env);
    let mut out = Outcome::default();
    let known = match imports(env, &mut out) {
        Ok(k) => k,
        Err(crash) => {
            out.warn(&format!("[omb-distill] import failed: {crash}"));
            out.exit = 1;
            return out;
        }
    };
    match main(stdin, env, &known, &mut out).await {
        Ok(code) => {
            out.exit = code;
            out
        }
        Err(crash) => crash_outcome(out, &crash),
    }
}

fn text_field<'a>(data: &'a Map<String, Value>, key: &str) -> Result<&'a str, Crash> {
    super::str_or_empty(data, key)
}

fn shown(data: &Map<String, Value>, key: &str) -> String {
    data.get(key)
        .filter(|v| truthy(v))
        .map_or_else(|| "?".to_owned(), py_str)
}

/// A transcript that cannot be read (no permission, a file that vanished) used to end the run with
/// exit 1 and no marker, so a collector took the same session first on every run and everything
/// behind it waited for ever. It is a failed attempt like any other: a retry marker, a dead letter
/// after the fifth (the same as the Codex hook; the collector's `--now` writes no marker).
fn unreadable(env: &Env, session_id: &str, crash: &Crash, out: &mut Outcome) -> Result<i32, Crash> {
    out.warn(&format!("[omb-distill] crashed: {crash}; marked for retry"));
    mark_retry(
        env,
        session_id,
        &format!("unreadable transcript: {crash}"),
        out,
    )?;
    Ok(1)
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
            out.warn(&format!("[omb-distill] invalid stdin JSON: {e}"));
            return Ok(2);
        }
    };
    let distill_skipped = env.get("BORING_DISTILL_SKIP") == Some("1");
    out.warn(&format!(
        "[omb-distill] session={} event={}",
        shown(&data, "session_id"),
        shown(&data, "hook_event_name")
    ));

    let transcript_path = text_field(&data, "transcript_path")?;
    if transcript_path.is_empty() || !std::path::Path::new(transcript_path).exists() {
        out.warn(&format!(
            "[omb-distill] transcript not found: {}",
            py_repr(transcript_path)
        ));
        return Ok(2);
    }

    let session_id = text_field(&data, "session_id")?;
    let is_final = data.get("hook_event_name").and_then(Value::as_str) == Some("SessionEnd");
    if !is_final && throttled(env, known.throttle_min, session_id) {
        return Ok(0);
    }

    let cwd = text_field(&data, "cwd")?;
    let (origin, repo) = repo_table::origin_and_repo(env, cwd, &mut out.stderr).await;
    let read = match transcript::extract(transcript_path, &known.format, env) {
        Ok(read) => read,
        Err(crash) => return unreadable(env, session_id, &crash, out),
    };
    let Some(read) = settle_torn_tail(env, session_id, "omb-distill", read, out)? else {
        return Ok(0);
    };
    if read.skipped_lines > 0 {
        out.warn(&format!(
            "[omb-distill] skipped {} unreadable transcript line(s)",
            read.skipped_lines
        ));
    }
    let mut text = read.text;
    if is_final {
        // Before the length gate on purpose: a session too short to be worth distilling still
        // received injections, and whether the agent used them is the same measurement.
        uptake::log_uptake_event(env, session_id, &repo, &text, AGENT, distill_skipped, out).await;
    }
    if distill_skipped {
        out.warn("[omb-distill] BORING_DISTILL_SKIP=1; not queued");
        return Ok(0);
    }
    if is_automated_run(&text) {
        out.warn("[omb-distill] automated run; not memory");
        log_skip_event(env, session_id, &origin, &repo, "automated_run", out).await;
        mark(env, session_id)?;
        return Ok(0);
    }

    // A resumed session: memory already holds it up to `since`, and the door would drop a second
    // note of the same session as its duplicate. Send only the turns after that point.
    let mut since = if !session_id.is_empty() && known.format == "claude-json" {
        queue::resume_since(env, session_id)?
    } else {
        None
    };
    let tail = match since {
        Some(s) => transcript::extract_claude(transcript_path, Some(s.secs), env)?.text,
        None => String::new(),
    };
    // Only a dead session needs a new user turn: an assistant-only tail after its death is not new
    // work. A live resumed session keeps sending whatever came after `since`.
    let dead = !session_id.is_empty() && markers::dead_time(env, session_id).is_some();
    if !tail.is_empty() && (!dead || transcript::has_user_turn(&tail)) {
        text = tail;
    } else {
        since = None;
    }

    if text.chars().count() < MIN_CHARS {
        out.warn("[omb-distill] transcript too short; skipping");
        log_skip_event(env, session_id, &origin, &repo, "too_short", out).await;
        mark(env, session_id)?;
        return Ok(0);
    }

    let until = match transcript::last_timestamp(transcript_path, since.map(|s| s.secs)) {
        Ok(until) => until,
        Err(crash) => return unreadable(env, session_id, &crash, out),
    };
    #[allow(clippy::cast_precision_loss)]
    let now = chrono::Utc::now().timestamp_micros() as f64 / 1e6;
    let item = QueueItem {
        session_id: session_id.to_owned(),
        agent: AGENT.to_owned(),
        origin,
        repo,
        text,
        enqueued_at: now,
        since,
        until,
    };
    if queue::enqueue(env, &item, out).await? {
        out.warn("[omb-distill] queued for hermes");
    }
    Ok(0)
}

/// `distill_core._throttled` — this session was distilled less than `DISTILL_THROTTLE_MIN` minutes ago.
pub(super) fn throttled(env: &Env, throttle_min: i64, session_id: &str) -> bool {
    if session_id.is_empty() {
        return false;
    }
    let Some(done) = markers::done_time(env, session_id) else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    #[allow(clippy::cast_precision_loss)]
    let window = (throttle_min * 60) as f64;
    now - done < window
}
