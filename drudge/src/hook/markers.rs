//! Session markers under `~/.cache/boring-distill` (`agents/shared/markers.py`): `<sid>.ts` done,
//! `<sid>.pending` queued, `<sid>.retry` failed once, `<sid>.dead` given up. The distill hook
//! reads their times and writes the first two; the retry and dead markers it only removes or reads.

use super::{Crash, Env, Outcome};
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;

pub(crate) fn mark_dir(env: &Env) -> PathBuf {
    env.mark_dir_override().map_or_else(
        || PathBuf::from(env.under_home(".cache/boring-distill")),
        std::path::Path::to_path_buf,
    )
}

/// `markers.DEFAULT_RETRY_MAX_ATTEMPTS`.
const DEFAULT_RETRY_MAX_ATTEMPTS: u32 = 5;

/// `markers.safe_id` — ASCII letters, digits, `_` and `-` only; nothing left is `nosession`.
#[must_use]
pub fn safe_id(session_id: &str) -> String {
    let kept: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if kept.is_empty() {
        "nosession".to_owned()
    } else {
        kept
    }
}

fn path(env: &Env, session_id: &str, suffix: &str) -> PathBuf {
    mark_dir(env).join(format!("{}.{suffix}", safe_id(session_id)))
}

/// `os.path.getmtime`: whole seconds plus nanoseconds times 1e-9, the way CPython adds them.
pub(crate) fn mtime(p: &std::path::Path) -> Option<f64> {
    let meta = std::fs::metadata(p).ok()?;
    #[allow(clippy::cast_precision_loss)]
    Some(meta.mtime() as f64 + meta.mtime_nsec() as f64 * 1e-9)
}

#[must_use]
pub fn done_time(env: &Env, session_id: &str) -> Option<f64> {
    mtime(&path(env, session_id, "ts"))
}

#[must_use]
pub fn dead_time(env: &Env, session_id: &str) -> Option<f64> {
    mtime(&path(env, session_id, "dead"))
}

#[must_use]
pub fn is_dead(env: &Env, session_id: &str) -> bool {
    path(env, session_id, "dead").exists()
}

/// `str(time.time())`.
fn clock_text() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    #[allow(clippy::cast_precision_loss)]
    let secs = now.as_secs() as f64 + f64::from(now.subsec_nanos()) * 1e-9;
    format!("{secs:?}")
}

fn io_crash(what: &str, e: &std::io::Error) -> Crash {
    Crash(format!("OSError: {what}: {e}"))
}

fn remove(p: &std::path::Path) -> Result<(), Crash> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_crash("remove marker", &e)),
    }
}

/// `markers._transition_marker` — write the target, then clear the others.
fn transition(env: &Env, session_id: &str, target: &str, clear: &[&str]) -> Result<(), Crash> {
    transition_with(env, session_id, target, &clock_text(), clear)
}

/// [`transition`] for a marker whose text is more than the clock (`.retry`, `.dead`).
fn transition_with(
    env: &Env,
    session_id: &str,
    target: &str,
    text: &str,
    clear: &[&str],
) -> Result<(), Crash> {
    std::fs::create_dir_all(mark_dir(env)).map_err(|e| io_crash("create marker dir", &e))?;
    std::fs::write(path(env, session_id, target), text)
        .map_err(|e| io_crash("write marker", &e))?;
    for suffix in clear {
        remove(&path(env, session_id, suffix))?;
    }
    Ok(())
}

/// `markers._read_retry_count` — the attempts a `.retry` marker records, 0 when there is none. A
/// marker with no second line is from before counting and reads as one attempt.
fn read_retry_count(env: &Env, session_id: &str) -> Result<i64, Crash> {
    let Ok(bytes) = std::fs::read(path(env, session_id, "retry")) else {
        return Ok(0);
    };
    let text = String::from_utf8(bytes).map_err(|e| Crash(format!("UnicodeDecodeError: {e}")))?;
    let content = super::pyfmt::strip(&text);
    if content.is_empty() {
        return Ok(0);
    }
    Ok(content
        .split('\n')
        .nth(1)
        .map_or(1, |n| super::pyfmt::strip(n).parse::<i64>().unwrap_or(1)))
}

/// `markers._retry_max_attempts` — `MARKER_RETRY_MAX_ATTEMPTS`, at least 1; 5 when unset or not a
/// number.
fn retry_max_attempts(env: &Env) -> i64 {
    env.nonempty("MARKER_RETRY_MAX_ATTEMPTS")
        .and_then(|raw| super::pyfmt::strip(raw).parse::<i64>().ok())
        .map_or(i64::from(DEFAULT_RETRY_MAX_ATTEMPTS), |n| n.max(1))
}

/// `markers.mark_retry` — write or increment the retry marker and return the attempts recorded.
/// At the limit the session goes to a `.dead` marker instead, and one stderr line says why.
pub fn mark_retry(
    env: &Env,
    session_id: &str,
    reason: &str,
    out: &mut Outcome,
) -> Result<i64, Crash> {
    std::fs::create_dir_all(mark_dir(env)).map_err(|e| io_crash("create marker dir", &e))?;
    let attempts = read_retry_count(env, session_id)? + 1;
    let clock = clock_text();
    if attempts >= retry_max_attempts(env) {
        transition_with(
            env,
            session_id,
            "dead",
            &format!("{clock}\n{attempts}\n{reason}"),
            &["ts", "pending", "retry"],
        )?;
        let why = if reason.is_empty() {
            String::new()
        } else {
            format!(" ({reason})")
        };
        out.warn(&format!(
            "[markers] {session_id} dead-lettered after {attempts} attempts{why}"
        ));
        return Ok(attempts);
    }
    transition_with(
        env,
        session_id,
        "retry",
        &format!("{clock}\n{attempts}"),
        &["ts", "pending"],
    )?;
    Ok(attempts)
}

/// `markers.is_done`.
#[must_use]
pub fn is_done(env: &Env, session_id: &str) -> bool {
    path(env, session_id, "ts").exists()
}

/// A marker that exists and, when `ttl` is given, is younger than it (`is_pending`, `is_retry`).
fn fresh(p: &std::path::Path, ttl: Option<f64>) -> bool {
    if !p.exists() {
        return false;
    }
    let Some(ttl) = ttl else {
        return true;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    mtime(p).is_some_and(|m| now - m < ttl)
}

/// `markers.is_pending`.
#[must_use]
pub fn is_pending(env: &Env, session_id: &str, ttl: Option<f64>) -> bool {
    fresh(&path(env, session_id, "pending"), ttl)
}

/// `markers.is_retry`.
#[must_use]
pub fn is_retry(env: &Env, session_id: &str, ttl: Option<f64>) -> bool {
    fresh(&path(env, session_id, "retry"), ttl)
}

/// `markers.mark_done` — a done marker, and no pending, retry or dead one beside it.
pub fn mark_done(env: &Env, session_id: &str) -> Result<(), Crash> {
    transition(env, session_id, "ts", &["pending", "retry", "dead"])
}

/// `markers.mark_pending` — a pending marker; a retry marker stays, it holds the attempt count.
pub fn mark_pending(env: &Env, session_id: &str) -> Result<(), Crash> {
    transition(env, session_id, "pending", &["ts", "dead"])
}
