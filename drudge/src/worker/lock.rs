//! One tick at a time: an advisory lock on a file in the marker folder, held for the life of the
//! process. Two ticks over one queue would distill a session twice, and a model call is money.
//! Python had no lock. The kernel drops the lock when the process ends, however it ends, so there
//! is no age, no pid and no takeover to get wrong.
//!
//! Known limit: a worker inside the hermes container and one on the host do not see each other's
//! lock (a bind mount does not carry it). The overlap this guards is inside the container: the cron
//! tick and `make distill-now`'s `docker exec`.

use crate::hook::{Crash, Env, markers};
use crate::lock_file::open_after_making;
use std::fs::{File, TryLockError};

/// The lock, held until this value is dropped (or the process ends).
#[derive(Debug)]
pub struct Tick {
    _file: File,
}

/// Take the tick. `Ok(Err(why))`: another tick holds it, and this one must do nothing. `Err`: the
/// lock could not be asked for at all, which is not "held" and must not be read as it.
pub fn acquire(env: &Env) -> Result<Result<Tick, String>, Crash> {
    acquire_file(env, "ingest-worker.lock")
}

pub(crate) fn acquire_file(env: &Env, name: &str) -> Result<Result<Tick, String>, Crash> {
    let dir = markers::mark_dir(env);
    std::fs::create_dir_all(&dir).map_err(|e| Crash(format!("OSError: {e}")))?;
    let path = dir.join(name);
    let file = open_after_making(&path, File::options().append(true))
        .map_err(|e| Crash(format!("cannot open the tick lock {}: {e}", path.display())))?;
    match file.try_lock() {
        Ok(()) => Ok(Ok(Tick { _file: file })),
        Err(TryLockError::WouldBlock) => Ok(Err("another tick holds the lock".to_owned())),
        Err(TryLockError::Error(e)) => Err(Crash(format!(
            "cannot lock {} (flock failed: {e}); not running",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn env_in(dir: &std::path::Path) -> Env {
        Env::from_pairs(&[("HOME", dir.to_str().unwrap())])
    }

    #[test]
    fn a_second_taker_is_told_it_is_held_and_gets_it_when_the_first_lets_go() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        let first = acquire(&env).unwrap().unwrap();
        assert_eq!(
            acquire(&env).unwrap().unwrap_err(),
            "another tick holds the lock"
        );
        drop(first);
        assert!(acquire(&env).unwrap().is_ok());
    }

    #[test]
    fn a_lock_file_left_by_a_dead_run_does_not_hold_anything() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        let dir = markers::mark_dir(&env);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ingest-worker.lock"), "999999\nelsewhere\nhost\n").unwrap();
        assert!(acquire(&env).unwrap().is_ok());
    }

    #[test]
    fn the_tick_lock_is_opened_again_after_it_is_made() {
        let tmp = tempfile::tempdir().unwrap();
        let _lost = crate::lock_file::LockFileLost::between_the_opens();
        let why = acquire(&env_in(tmp.path())).unwrap_err();
        assert!(why.0.contains("cannot open the tick lock"), "{}", why.0);
    }

    #[test]
    fn a_lock_that_cannot_be_asked_for_is_not_read_as_held() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        let dir = markers::mark_dir(&env);
        std::fs::create_dir_all(dir.join("ingest-worker.lock")).unwrap();
        let why = acquire(&env).unwrap_err();
        assert!(why.0.contains("cannot open the tick lock"), "{}", why.0);
    }
}
