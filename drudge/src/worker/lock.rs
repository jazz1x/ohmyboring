//! One tick at a time. The worker runs every twenty minutes from cron on the host and from the
//! hermes container, over the same marker folder; two ticks over one queue would distill a
//! session twice, and a model call is money. Python had no lock.
//!
//! A lock file in the marker folder, made whole and linked into place (a bind mount between the
//! container and the host does not carry `flock`). It goes stale when nobody has touched it for the
//! TTL, or at once when it was taken on this side and its process is gone.

use crate::hook::collect::{now, py_g};
use crate::hook::collect_codex::{node_name, pid_alive};
use crate::hook::pyfmt::strip;
use crate::hook::{Crash, Env, Outcome, markers};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

const DEFAULT_TTL: f64 = 3600.0;

fn path_of(env: &Env) -> PathBuf {
    markers::mark_dir(env).join("ingest-worker.lock")
}

fn owner(env: &Env) -> &'static str {
    if env.in_container() {
        "container"
    } else {
        "host"
    }
}

struct Held {
    pid: i64,
    host: String,
    owner: String,
}

/// What is at the lock path: its holder, or a file that does not read as a lock (a write cut
/// short), which holds like any other until the TTL runs out.
enum Found {
    None,
    Held(Held),
    Unreadable,
}

fn read(path: &Path) -> Found {
    let Ok(bytes) = std::fs::read(path) else {
        return if path.exists() {
            Found::Unreadable
        } else {
            Found::None
        };
    };
    let text = String::from_utf8_lossy(&bytes);
    let parts: Vec<&str> = strip(&text).split('\n').collect();
    let Some(pid) = parts.first().and_then(|p| strip(p).parse::<i64>().ok()) else {
        return Found::Unreadable;
    };
    Found::Held(Held {
        pid,
        host: parts.get(1).map(|s| (*s).to_owned()).unwrap_or_default(),
        owner: parts.get(2).map(|s| (*s).to_owned()).unwrap_or_default(),
    })
}

/// The seconds since anyone touched the lock file.
fn idle(path: &Path) -> f64 {
    markers::mtime(path).map_or(0.0, |t| now() - t)
}

/// A lock this process holds.
#[derive(Debug)]
pub struct Tick {
    path: PathBuf,
    pid: i64,
}

fn ttl(env: &Env) -> f64 {
    env.nonempty("INGEST_WORKER_LOCK_TTL")
        .and_then(|raw| strip(raw).parse::<f64>().ok())
        .filter(|t| *t > 0.0)
        .unwrap_or(DEFAULT_TTL)
}

/// Put `content` at `path` whole in one step, failing with `AlreadyExists` if something is there.
fn create_exclusive(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_file_name(format!(".ingest-worker.lock.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o666)
        .open(&tmp)?;
    let written = file.write_all(content.as_bytes());
    drop(file);
    let linked = written.and_then(|()| std::fs::hard_link(&tmp, path));
    let _ = std::fs::remove_file(&tmp);
    linked
}

/// Take the tick, or say who has it. `Err(reason)` is a worker that must do nothing this time.
pub fn acquire(env: &Env, out: &mut Outcome) -> Result<Result<Tick, String>, Crash> {
    std::fs::create_dir_all(markers::mark_dir(env)).map_err(|e| Crash(format!("OSError: {e}")))?;
    let path = path_of(env);
    let limit = ttl(env);
    match read(&path) {
        Found::None => {}
        Found::Held(held) => {
            let age = idle(&path);
            let dead = held.owner == owner(env) && !pid_alive(held.pid);
            if age <= limit && !dead {
                return Ok(Err(format!(
                    "another tick holds the lock: pid={} host={} owner={} idle={age:.0}s (ttl={}s)",
                    held.pid,
                    held.host,
                    held.owner,
                    py_g(limit)
                )));
            }
            out.warn(&format!(
                "[ingest-worker] taking over a stale tick lock (idle={age:.0}s pid={} owner={})",
                held.pid, held.owner
            ));
            let _ = std::fs::remove_file(&path);
        }
        Found::Unreadable => {
            let age = idle(&path);
            if age <= limit {
                return Ok(Err(format!(
                    "another tick holds the lock: unreadable lock file idle={age:.0}s (ttl={}s)",
                    py_g(limit)
                )));
            }
            out.warn(&format!(
                "[ingest-worker] taking over a stale tick lock (idle={age:.0}s, unreadable)"
            ));
            let _ = std::fs::remove_file(&path);
        }
    }
    let pid = i64::from(std::process::id());
    let content = format!("{pid}\n{}\n{}\n", node_name(), owner(env));
    match create_exclusive(&path, &content) {
        Ok(()) => Ok(Ok(Tick { path, pid })),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Err(
            "another tick holds the lock: it was taken a moment ago".to_owned(),
        )),
        Err(e) => Err(Crash(format!("OSError: {e}"))),
    }
}

impl Tick {
    /// Say the tick is alive, so a long drain is not taken for a dead one.
    pub fn touch(&self) {
        if let Ok(file) = std::fs::File::options().write(true).open(&self.path) {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
    }

    /// Let go, if the lock is still ours: another tick may have taken it over as stale.
    pub fn release(self) {
        if let Found::Held(held) = read(&self.path)
            && held.pid == self.pid
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn env_in(dir: &Path, ttl: &str) -> Env {
        Env::from_pairs(&[
            ("HOME", dir.to_str().unwrap()),
            ("INGEST_WORKER_LOCK_TTL", ttl),
        ])
    }

    #[test]
    fn a_second_taker_is_told_who_has_it() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path(), "3600");
        let mut out = Outcome::default();
        let first = acquire(&env, &mut out).unwrap().unwrap();
        let second = acquire(&env, &mut out).unwrap().unwrap_err();
        assert!(second.contains("another tick holds the lock"), "{second}");
        first.release();
        assert!(acquire(&env, &mut out).unwrap().is_ok());
    }

    #[test]
    fn a_lock_nobody_touched_for_the_ttl_is_taken_over() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path(), "100");
        let mut out = Outcome::default();
        let old = acquire(&env, &mut out).unwrap().unwrap();
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(500);
        std::fs::File::options()
            .write(true)
            .open(&old.path)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        // The holder is alive (this process) and on this side; only the idle time says stale.
        let taken = acquire(&env, &mut out).unwrap();
        assert!(taken.is_ok());
        assert!(out.stderr.contains("taking over a stale tick lock"));
    }

    #[test]
    fn a_dead_holder_on_this_side_is_replaced_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path(), "3600");
        let dir = markers::mark_dir(&env);
        std::fs::create_dir_all(&dir).unwrap();
        // A pid that no process has: the highest a pid can be on this system, less one.
        std::fs::write(dir.join("ingest-worker.lock"), "999999\nelsewhere\nhost\n").unwrap();
        let mut out = Outcome::default();
        assert!(acquire(&env, &mut out).unwrap().is_ok());
    }

    #[test]
    fn a_tick_does_not_release_a_lock_that_became_another_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path(), "3600");
        let mut out = Outcome::default();
        let mine = acquire(&env, &mut out).unwrap().unwrap();
        std::fs::write(&mine.path, "4242\nhost\nhost\n").unwrap();
        let path = mine.path.clone();
        mine.release();
        assert!(path.exists());
    }
}
