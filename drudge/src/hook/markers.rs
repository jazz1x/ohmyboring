//! Session markers under `~/.cache/boring-distill` (`agents/shared/markers.py`): `<sid>.ts` done,
//! `<sid>.pending` queued, `<sid>.retry` failed once, `<sid>.dead` given up. The distill hook
//! reads their times and writes the first two; the retry and dead markers it only removes or reads.

use super::{Crash, Env};
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;

pub(crate) fn mark_dir(env: &Env) -> PathBuf {
    PathBuf::from(env.under_home(".cache/boring-distill"))
}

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
fn mtime(p: &std::path::Path) -> Option<f64> {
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
    std::fs::create_dir_all(mark_dir(env)).map_err(|e| io_crash("create marker dir", &e))?;
    std::fs::write(path(env, session_id, target), clock_text())
        .map_err(|e| io_crash("write marker", &e))?;
    for suffix in clear {
        remove(&path(env, session_id, suffix))?;
    }
    Ok(())
}

/// `markers.mark_done` — a done marker, and no pending, retry or dead one beside it.
pub fn mark_done(env: &Env, session_id: &str) -> Result<(), Crash> {
    transition(env, session_id, "ts", &["pending", "retry", "dead"])
}

/// `markers.mark_pending` — a pending marker; a retry marker stays, it holds the attempt count.
pub fn mark_pending(env: &Env, session_id: &str) -> Result<(), Crash> {
    transition(env, session_id, "pending", &["ts", "dead"])
}
