//! What a press leaves behind and nobody else removes: claim and card-lock files, event files a
//! crashed hook or press never read, and `press.log`. Each press tidies before it reads its own
//! event, so the folders stay the size of the last two weeks and the log the size of its cap.
//!
//! Nothing here can make a press run twice. A claim file only has to outlive the card's
//! answerable window (23 hours by default), and 14 days is far past it; a file whose lock is
//! held — a press running right now — is never removed whatever its age.

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Claim and card-lock files older than this are removed.
pub const KEEP_STATE: Duration = Duration::from_hours(14 * 24);
/// An event file the hook wrote and no press read, older than this, is a crash's leftover.
pub const KEEP_EVENTS: Duration = Duration::from_hours(24);
/// `press.log` is cut back to [`LOG_KEEP`] bytes once it passes this.
pub const LOG_CAP: u64 = 1024 * 1024;
/// How much of the log's end is kept when it is cut.
pub const LOG_KEEP: u64 = 256 * 1024;

/// What one tidy removed, for the press's own log line.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tidied {
    pub removed: usize,
    pub log_cut: bool,
}

fn older_than(path: &Path, age: Duration, now: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| now.duration_since(at).ok())
        .is_some_and(|d| d > age)
}

/// Remove the files of `dir` older than `age`; with `locked` the files are lock files, and one
/// that is held is skipped. A folder that is not there is nothing to do.
fn sweep(dir: &Path, age: Duration, now: SystemTime, locked: bool) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || !older_than(&path, age, now) {
            continue;
        }
        if locked {
            // The lock is tried on the file itself: held → a press is running on it.
            let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
                continue;
            };
            if file.try_lock().is_err() {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
            drop(file);
        } else if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Cut `log` back to its last [`LOG_KEEP`] bytes when it is over [`LOG_CAP`]. The file is rewritten
/// in place, not replaced, so a press that holds it open in append mode keeps writing to it.
fn cap_log(log: &Path) -> bool {
    let Ok(len) = std::fs::metadata(log).map(|m| m.len()) else {
        return false;
    };
    if len <= LOG_CAP {
        return false;
    }
    let cut = || -> std::io::Result<()> {
        let mut file: File = OpenOptions::new().read(true).write(true).open(log)?;
        file.seek(SeekFrom::Start(len - LOG_KEEP))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        // start at a line, not in the middle of one
        let from = tail.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&tail[from..])
    };
    cut().is_ok()
}

/// Tidy the press's state folder at `now`.
pub fn tidy(state: &Path, now: SystemTime) -> Tidied {
    let removed = sweep(&state.join("claims"), KEEP_STATE, now, true)
        + sweep(&state.join("cards"), KEEP_STATE, now, true)
        + sweep(&state.join("events"), KEEP_EVENTS, now, false);
    Tidied {
        removed,
        log_cut: cap_log(&state.join("press.log")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn aged(path: &Path, age: Duration) {
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    fn put(dir: &Path, name: &str, age: Duration) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, "done").unwrap();
        aged(&path, age);
        path
    }

    #[test]
    fn old_claims_and_locks_go_and_young_ones_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let day = Duration::from_hours(24);
        let old = put(&tmp.path().join("claims"), "press-1-0", day * 15);
        let young = put(&tmp.path().join("claims"), "press-2-0", day * 13);
        let old_lock = put(&tmp.path().join("cards"), "card-1.lock", day * 20);
        let t = tidy(tmp.path(), SystemTime::now());
        assert_eq!(t.removed, 2);
        assert!(!old.exists() && !old_lock.exists());
        assert!(young.exists());
    }

    #[test]
    fn a_file_whose_lock_is_held_is_never_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let day = Duration::from_hours(24);
        let path = put(&tmp.path().join("claims"), "press-1-0", day * 30);
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        holder.lock().unwrap();
        let t = tidy(tmp.path(), SystemTime::now());
        assert_eq!(t.removed, 0);
        assert!(path.exists(), "a held claim was removed");
        drop(holder);
        assert_eq!(tidy(tmp.path(), SystemTime::now()).removed, 1);
    }

    #[test]
    fn event_files_a_crash_left_go_after_a_day() {
        let tmp = tempfile::tempdir().unwrap();
        let hour = Duration::from_secs(3600);
        let old = put(&tmp.path().join("events"), "1-1.json", hour * 25);
        let young = put(&tmp.path().join("events"), "2-2.json", hour * 2);
        tidy(tmp.path(), SystemTime::now());
        assert!(!old.exists());
        assert!(young.exists());
    }

    #[test]
    fn the_log_is_cut_to_whole_lines_over_the_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("press.log");
        let line = "boring-card: a press line of some length\n";
        let n = usize::try_from(LOG_CAP).unwrap() / line.len() + 10;
        std::fs::write(&log, line.repeat(n)).unwrap();
        assert!(tidy(tmp.path(), SystemTime::now()).log_cut);
        let kept = std::fs::read_to_string(&log).unwrap();
        assert!(u64::try_from(kept.len()).unwrap() <= LOG_KEEP);
        assert!(
            kept.starts_with("boring-card: a press line"),
            "cut mid-line"
        );
        assert!(
            !tidy(tmp.path(), SystemTime::now()).log_cut,
            "cut again under the cap"
        );
    }

    #[test]
    fn a_state_folder_that_is_not_there_is_nothing_to_tidy() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("nothing-here");
        assert_eq!(tidy(&gone, SystemTime::now()), Tidied::default());
    }
}
