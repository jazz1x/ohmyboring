//! What a press leaves behind, the names it leaves it under, and the tidying of both.
//!
//! The press owns one folder of its own, `<configured dir>/boring-card-press` (or the default
//! `~/.cache/oh-my-boring/card-press`). Inside it: `claims/`, `cards/`, `events/` and `press.log`.
//! A press tidies only inside that folder, and only files whose whole name this module makes:
//! `press-<card>-<row>`, `more-<card>-<lane>` (each with an optional `.done` or `.settled`),
//! `card-<card>.lock`, `<pid>-<nanos>.json`. The same functions that tidy make the names, so
//! a name cannot be written that tidy would not recognise, and nothing else is ever deleted:
//! not a stranger's file, not a symlink, not anything in a folder that is itself a symlink.
//!
//! A claim file only has to outlive the card's answerable window — a press older than that is
//! refused before it reads its claim — so claims are kept for the larger of fourteen days and that
//! window plus a day. A file whose lock is held (a press running right now) is never removed.

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::lock_file::{make_then_open, open_after_making};

/// The press's own folder inside a configured state directory.
pub const OWN_DIR: &str = "boring-card-press";
/// The suffix of a claim whose effects ran.
pub const DONE: &str = ".done";
/// The suffix of a claim whose effects ran and whose row was drawn settled.
pub const SETTLED: &str = ".settled";

/// Claims and card locks are kept at least this long.
pub const KEEP_STATE: Duration = Duration::from_hours(14 * 24);
/// An event file nobody holds, this old, is a press that never ended.
pub const UNFINISHED_AFTER: Duration = Duration::from_mins(15);
/// `press.log` is cut back to [`LOG_KEEP`] bytes once it passes this.
pub const LOG_CAP: u64 = 1024 * 1024;
/// How much of the log's end is kept when it is cut.
pub const LOG_KEEP: u64 = 256 * 1024;

/// A name part that cannot climb out of its folder or break the pattern.
fn safe(part: &str) -> String {
    part.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `press-<card_ts>-<idx>`: the claim of one row's press.
#[must_use]
pub fn press_claim(card_ts: &str, idx: i64) -> String {
    format!("press-{}-{idx}", safe(card_ts))
}

/// `more-<card_ts>-<lane>`: the claim of one lane's [더보기].
#[must_use]
pub fn more_claim(card_ts: &str, lane: &str) -> String {
    format!("more-{}-{}", safe(card_ts), safe(lane))
}

/// `card-<card_ts>.lock`: the lock one card's read-and-write holds.
#[must_use]
pub fn card_lock(card_ts: &str) -> String {
    format!("card-{}.lock", safe(card_ts))
}

/// `<pid>-<nanos>.json`: an event the hook hands to one press.
#[must_use]
pub fn event_file(pid: u32, nanos: u128) -> String {
    format!("{pid}-{nanos}.json")
}

/// A card's ts as the names carry it: digits, dots (and the `_` that [`safe`] puts for the rest).
fn ts_part(p: &str) -> bool {
    !p.is_empty()
        && p.bytes()
            .all(|b| b.is_ascii_digit() || b == b'.' || b == b'_')
}

/// `press-<ts>-<idx>` or `more-<ts>-<lane>`, with `.done` or `.settled` after it, as
/// [`press_claim`] and [`more_claim`] make them; nothing else is ours.
fn is_claim(name: &str) -> bool {
    let base = name
        .strip_suffix(DONE)
        .or_else(|| name.strip_suffix(SETTLED))
        .unwrap_or(name);
    if let Some(rest) = base.strip_prefix("press-") {
        return rest.split_once('-').is_some_and(|(ts, idx)| {
            ts_part(ts) && !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit())
        });
    }
    if let Some(rest) = base.strip_prefix("more-") {
        return rest.split_once('-').is_some_and(|(ts, lane)| {
            ts_part(ts) && !lane.is_empty() && lane.bytes().all(|b| b.is_ascii_alphanumeric())
        });
    }
    false
}

/// `card-<ts>.lock`, as [`card_lock`] makes it.
fn is_lock(name: &str) -> bool {
    name.strip_prefix("card-")
        .and_then(|rest| rest.strip_suffix(".lock"))
        .is_some_and(ts_part)
}

/// Is `file` an event file of ours: named as [`event_file`] names it, a plain file, in the
/// `events` folder of `state`? A press removes its event file only then.
#[must_use]
pub fn is_own_event(state: &Path, file: &Path) -> bool {
    let named = file
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_event);
    let plain_file = std::fs::symlink_metadata(file).is_ok_and(|m| m.file_type().is_file());
    let there = match (
        file.parent().map(std::fs::canonicalize),
        std::fs::canonicalize(state.join("events")),
    ) {
        (Some(Ok(a)), Ok(b)) => a == b,
        _ => false,
    };
    named && plain_file && there
}

/// `<digits>-<digits>.json`, as [`event_file`] makes it.
fn is_event(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else {
        return false;
    };
    let mut parts = stem.split('-');
    let digits =
        |p: Option<&str>| p.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    digits(parts.next()) && digits(parts.next()) && parts.next().is_none()
}

/// The claim files of `card_ts` and the row they are for: `(path, idx)`, whatever their state.
#[must_use]
pub fn claims_of_card(dir: &Path, card_ts: &str) -> Vec<(PathBuf, i64)> {
    let prefix = format!("press-{}-", safe(card_ts));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if !is_claim(&name) {
                return None;
            }
            let rest = name.strip_prefix(&prefix)?;
            let digits = rest
                .strip_suffix(DONE)
                .or_else(|| rest.strip_suffix(SETTLED))
                .unwrap_or(rest);
            Some((e.path(), digits.parse::<i64>().ok()?))
        })
        .collect()
}

/// A state folder that is a real folder, not a link to somewhere else.
fn real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

fn older_than(path: &Path, age: Duration, now: SystemTime) -> bool {
    std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| now.duration_since(at).ok())
        .is_some_and(|d| d > age)
}

/// The regular files of `dir` that `ours` names and that are older than `age`. A folder that is a
/// link, and every entry that is a link or not a plain file, is left alone.
fn old_files(dir: &Path, ours: fn(&str) -> bool, age: Duration, now: SystemTime) -> Vec<PathBuf> {
    if !real_dir(dir) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file() && !t.is_symlink()))
        .filter(|e| e.file_name().to_str().is_some_and(ours))
        .map(|e| e.path())
        .filter(|p| older_than(p, age, now))
        .collect()
}

/// Remove `path` unless a press holds its lock right now.
fn remove_unheld(path: &Path) -> bool {
    let Ok(Locked::Got(file)) = lock_path(path, false) else {
        return false;
    };
    let removed = std::fs::remove_file(path).is_ok();
    drop(file);
    removed
}

/// Cut `log` back to its last [`LOG_KEEP`] bytes when it is over [`LOG_CAP`]: the tail goes to a
/// file of its own beside it and replaces the log in one rename, under a lock of its own, so
/// presses tidying together never see an emptied log. A log that is a link is not ours to cut.
fn cap_log(state: &Path) -> bool {
    let log = state.join("press.log");
    let regular = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file());
    let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
    if !regular(&log) || size(&log) <= LOG_CAP {
        return false;
    }
    let lock = state.join("tidy.lock");
    if std::fs::symlink_metadata(&lock).is_ok_and(|m| m.file_type().is_symlink()) {
        return false;
    }
    let Ok(held) = open_after_making(&lock, OpenOptions::new().read(true).write(true)) else {
        return false;
    };
    if held.try_lock().is_err() {
        return false;
    }
    let len = size(&log);
    if len <= LOG_CAP {
        return false;
    }
    let cut = || -> std::io::Result<()> {
        let mut source: File = File::open(&log)?;
        source.seek(SeekFrom::Start(len - LOG_KEEP))?;
        let mut tail = Vec::new();
        source.read_to_end(&mut tail)?;
        // start at a line, not in the middle of one
        let from = tail.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
        let temp = state.join(format!("press.log.tmp-{}", std::process::id()));
        let _ = std::fs::remove_file(&temp);
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        out.write_all(&tail[from..])?;
        out.sync_all()?;
        std::fs::rename(&temp, &log).inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
    };
    cut().is_ok()
}

/// How long a claim or card lock is kept: fourteen days, or the answerable window and a day.
#[must_use]
pub fn claim_keep(answerable_hours: f64) -> Duration {
    let window =
        Duration::try_from_secs_f64((answerable_hours + 24.0) * 3600.0).unwrap_or(KEEP_STATE);
    window.max(KEEP_STATE)
}

/// What one tidy did, for the press's own log line.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tidied {
    pub removed: usize,
    pub log_cut: bool,
}

/// Tidy the press's own folder `state` at `now`; claims and card locks go after `keep`.
pub fn tidy(state: &Path, now: SystemTime, keep: Duration) -> Tidied {
    let mut removed = 0;
    for (dir, ours) in [("claims", is_claim as fn(&str) -> bool), ("cards", is_lock)] {
        for path in old_files(&state.join(dir), ours, keep, now) {
            removed += usize::from(remove_unheld(&path));
        }
    }
    Tidied {
        removed,
        log_cut: cap_log(state),
    }
}

/// Is `file` (already open) still what `path` names now, not a link and not a file put there since?
fn is_same_file(path: &Path, file: &File) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        file.metadata()
            .is_ok_and(|f| (m.dev(), m.ino()) == (f.dev(), f.ino()))
    })
}

/// What [`lock_path`] found.
pub enum Locked {
    /// The file, locked, and still the one `path` names.
    Got(File),
    /// Another process holds it.
    Held,
    /// `path` names another file than the one that was opened (renamed or replaced meanwhile).
    Moved,
}

#[cfg(test)]
type Hook = Box<dyn Fn(&Path)>;

#[cfg(test)]
thread_local! {
    /// Test only: what happens between the open and the lock (a file is swapped in).
    pub static AFTER_OPEN: std::cell::RefCell<Option<Hook>> =
        const { std::cell::RefCell::new(None) };
}

/// Open `path` (made when `create`), lock it, and only then check that the path still names the
/// file that was locked: a name can be given to another file between the open and the lock, and
/// an inode number is reused at once on some file systems, so the check is on the name, after.
pub fn lock_path(path: &Path, create: bool) -> std::io::Result<Locked> {
    let how = |append: bool| {
        let mut how = OpenOptions::new();
        how.read(true).append(append);
        how
    };
    let file = if create {
        match make_then_open(path, &how(true))? {
            // renamed or removed between the two opens: a name that moved, like the one below
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Locked::Moved),
            opened => opened?,
        }
    } else {
        // a file nobody may write to (read-only) is still locked and read: only appending is lost
        match how(true).open(path) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => how(false).open(path)?,
            other => other?,
        }
    };
    #[cfg(test)]
    AFTER_OPEN.with(|h| {
        if let Some(hook) = h.borrow().as_ref() {
            hook(path);
        }
    });
    if file.try_lock().is_err() {
        return Ok(Locked::Held);
    }
    Ok(if is_same_file(path, &file) {
        Locked::Got(file)
    } else {
        Locked::Moved
    })
}

/// Event files that no press holds and that are old enough to be a press that never ended: the
/// press took the file's lock at its start and held it to its end, so a free lock on an old file
/// is a press that was killed. Each comes back with its text and with the file still locked: the
/// caller records it, removes it, and only then lets go — so presses that come together find a
/// dead press once. A file that was removed after it was opened is not handed out.
pub fn unfinished_events(state: &Path, now: SystemTime) -> Vec<(PathBuf, String, File)> {
    old_files(&state.join("events"), is_event, UNFINISHED_AFTER, now)
        .into_iter()
        .filter_map(|path| {
            let Ok(Locked::Got(mut file)) = lock_path(&path, false) else {
                return None;
            };
            let mut text = String::new();
            let _ = file.read_to_string(&mut text);
            Some((path, text, file))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::lock_file::{BETWEEN, LockFileLost};

    const DAY: Duration = Duration::from_hours(24);

    fn aged(path: &Path, age: Duration) {
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    fn put(dir: &Path, name: &str, age: Duration) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, "done").unwrap();
        aged(&path, age);
        path
    }

    fn now() -> SystemTime {
        SystemTime::now()
    }

    #[test]
    fn a_dead_events_lock_is_kept_until_the_finder_lets_go() {
        let tmp = tempfile::tempdir().unwrap();
        let events = tmp.path().join("events");
        put(&events, &event_file(4242, 1), DAY);
        let first = unfinished_events(tmp.path(), now());
        assert_eq!(first.len(), 1);
        // while the first finder holds it, a second finds nothing
        assert!(unfinished_events(tmp.path(), now()).is_empty());
        drop(first);
        assert_eq!(unfinished_events(tmp.path(), now()).len(), 1);
    }

    /// Swap `path` for a new file the first time the hook is reached.
    fn swap_once() {
        let done = std::cell::Cell::new(false);
        AFTER_OPEN.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |p: &Path| {
                if !done.replace(true) {
                    std::fs::remove_file(p).unwrap();
                    std::fs::write(p, "other").unwrap();
                }
            }));
        });
    }

    #[test]
    fn a_path_that_changed_hands_between_the_open_and_the_lock_is_not_handed_out() {
        let tmp = tempfile::tempdir().unwrap();
        put(&tmp.path().join("events"), &event_file(4242, 1), DAY);
        swap_once();
        let found = unfinished_events(tmp.path(), now());
        assert!(
            found.is_empty(),
            "a file that was swapped out was handed out"
        );
        AFTER_OPEN.with(|h| *h.borrow_mut() = None);
        // and a claim being tidied: the new file is not removed under the old one's lock
        let claim = put(&tmp.path().join("claims"), &press_claim("1.2", 0), DAY * 20);
        swap_once();
        assert_eq!(tidy(tmp.path(), now(), claim_keep(23.0)).removed, 0);
        AFTER_OPEN.with(|h| *h.borrow_mut() = None);
        assert_eq!(std::fs::read_to_string(&claim).unwrap(), "other");
    }

    #[test]
    fn a_name_gone_between_the_two_opens_has_moved_and_other_absences_are_errors() {
        let tmp = tempfile::tempdir().unwrap();
        BETWEEN.with(|h| {
            *h.borrow_mut() = Some(Box::new(|p: &Path| std::fs::remove_file(p).unwrap()));
        });
        let gone = lock_path(&tmp.path().join("press-1-1"), true);
        BETWEEN.with(|h| *h.borrow_mut() = None);
        assert!(matches!(gone, Ok(Locked::Moved)));
        // no folder to make it in, and nothing to open without making: still errors
        assert!(lock_path(&tmp.path().join("no-folder/press-1-1"), true).is_err());
        assert!(lock_path(&tmp.path().join("press-1-2"), false).is_err());
    }

    #[test]
    fn a_file_put_in_the_place_of_the_one_opened_is_not_the_same_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = put(tmp.path(), "a.json", Duration::ZERO);
        let open = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(is_same_file(&path, &open));
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "other").unwrap();
        assert!(!is_same_file(&path, &open));
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("nowhere"), &path).unwrap();
        assert!(!is_same_file(&path, &open));
    }

    #[test]
    fn old_claims_and_locks_go_and_young_ones_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let old = put(&tmp.path().join("claims"), &press_claim("1.2", 0), DAY * 15);
        let old_done = put(
            &tmp.path().join("claims"),
            &format!("{}{DONE}", more_claim("1.2", "advice")),
            DAY * 15,
        );
        let young = put(&tmp.path().join("claims"), &press_claim("2.2", 0), DAY * 13);
        let old_lock = put(&tmp.path().join("cards"), &card_lock("1.2"), DAY * 20);
        let t = tidy(tmp.path(), now(), claim_keep(23.0));
        assert_eq!(t.removed, 3);
        assert!(!old.exists() && !old_done.exists() && !old_lock.exists());
        assert!(young.exists());
    }

    #[test]
    fn a_file_that_is_not_one_the_press_names_is_never_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let claims = tmp.path().join("claims");
        let cards = tmp.path().join("cards");
        let events = tmp.path().join("events");
        let kept = [
            put(&claims, "insurance-claim.pdf", DAY * 400),
            put(&claims, "press-notes.txt ", DAY * 400),
            put(&claims, "press-a b", DAY * 400),
            put(&cards, "mom.vcf", DAY * 400),
            put(&cards, "card-x.txt", DAY * 400),
            put(&events, "notes.json", DAY * 400),
            put(&events, "12-ab.json", DAY * 400),
        ];
        tidy(tmp.path(), now(), claim_keep(23.0));
        unfinished_events(tmp.path(), now());
        for path in kept {
            assert!(path.exists(), "{} was removed", path.display());
        }
    }

    #[test]
    fn a_folder_or_a_file_that_is_a_link_is_not_followed() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let victim = put(elsewhere.path(), &press_claim("1.2", 0), DAY * 400);
        let log = put(elsewhere.path(), "press.log", DAY);
        std::fs::write(&log, "x".repeat(usize::try_from(LOG_CAP).unwrap() + 10)).unwrap();
        symlink(elsewhere.path(), tmp.path().join("claims")).unwrap();
        symlink(&log, tmp.path().join("press.log")).unwrap();
        let cards = tmp.path().join("cards");
        std::fs::create_dir_all(&cards).unwrap();
        symlink(&victim, cards.join(card_lock("1.2"))).unwrap();
        let t = tidy(tmp.path(), now(), claim_keep(23.0));
        assert_eq!(t, Tidied::default());
        assert!(victim.exists(), "a file behind a linked folder was removed");
        assert!(
            std::fs::metadata(&log).unwrap().len() > LOG_CAP,
            "a linked log was cut"
        );
    }

    #[test]
    fn claims_outlive_the_answerable_window() {
        let tmp = tempfile::tempdir().unwrap();
        // 400 hours: a claim 16 days old is inside the window and a day, so it stays
        let claims = tmp.path().join("claims");
        let inside = put(
            &claims,
            &press_claim("1.2", 0),
            Duration::from_hours(16 * 24),
        );
        let outside = put(
            &claims,
            &press_claim("2.2", 0),
            Duration::from_hours(18 * 24),
        );
        assert!(claim_keep(400.0) > KEEP_STATE);
        tidy(tmp.path(), now(), claim_keep(400.0));
        assert!(
            inside.exists(),
            "a claim still inside the window was removed"
        );
        assert!(!outside.exists());
        assert_eq!(claim_keep(23.0), KEEP_STATE);
    }

    #[test]
    fn a_file_whose_lock_is_held_is_never_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = put(&tmp.path().join("claims"), &press_claim("1.2", 0), DAY * 30);
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        holder.lock().unwrap();
        assert_eq!(tidy(tmp.path(), now(), claim_keep(23.0)).removed, 0);
        assert!(path.exists(), "a held claim was removed");
        drop(holder);
        assert_eq!(tidy(tmp.path(), now(), claim_keep(23.0)).removed, 1);
    }

    #[test]
    fn an_event_nobody_holds_is_an_unfinished_press_and_a_held_one_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let events = tmp.path().join("events");
        let old = put(&events, &event_file(7, 8), Duration::from_mins(40));
        let held = put(&events, &event_file(9, 10), Duration::from_mins(40));
        let young = put(&events, &event_file(11, 12), Duration::from_mins(2));
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&held)
            .unwrap();
        holder.lock().unwrap();
        let found = unfinished_events(tmp.path(), now());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, old);
        assert!(held.exists() && young.exists());
        // while the first finder holds it, nobody else is handed the file
        assert!(unfinished_events(tmp.path(), now()).is_empty());
    }

    #[test]
    fn the_log_is_cut_to_whole_lines_over_the_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("press.log");
        let line = "boring-card: a press line of some length\n";
        let n = usize::try_from(LOG_CAP).unwrap() / line.len() + 10;
        std::fs::write(&log, line.repeat(n)).unwrap();
        assert!(tidy(tmp.path(), now(), claim_keep(23.0)).log_cut);
        let kept = std::fs::read_to_string(&log).unwrap();
        assert!(u64::try_from(kept.len()).unwrap() <= LOG_KEEP);
        assert!(
            kept.starts_with("boring-card: a press line"),
            "cut mid-line"
        );
        assert!(
            !tidy(tmp.path(), now(), claim_keep(23.0)).log_cut,
            "cut again under the cap"
        );
    }

    #[test]
    fn tidying_together_never_leaves_the_log_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("press.log");
        let line = "boring-card: a press line of some length\n";
        let n = usize::try_from(LOG_CAP).unwrap() / line.len() + 10;
        std::fs::write(&log, line.repeat(n)).unwrap();
        let state = tmp.path().to_path_buf();
        let done = std::sync::atomic::AtomicBool::new(false);
        let cuts = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            // a reader that looks at the log all the time, and a writer that keeps it over the cap
            let reader = s.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    let len = std::fs::metadata(&log).unwrap().len();
                    assert!(len > 0, "the log was seen empty");
                }
            });
            let grower = s.spawn(|| {
                for _ in 0..150 {
                    let mut f = OpenOptions::new().append(true).open(&log).unwrap();
                    f.write_all(line.repeat(n).as_bytes()).unwrap();
                }
            });
            let cutters: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        for _ in 0..150 {
                            if tidy(&state, now(), claim_keep(23.0)).log_cut {
                                cuts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            }
                        }
                    })
                })
                .collect();
            for c in cutters {
                c.join().unwrap();
            }
            grower.join().unwrap();
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            reader.join().unwrap();
        });
        assert!(
            cuts.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "nothing was cut"
        );
    }

    #[test]
    fn a_log_is_not_cut_while_another_tidy_holds_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("press.log");
        let line = "boring-card: a press line of some length\n";
        let n = usize::try_from(LOG_CAP).unwrap() / line.len() + 10;
        std::fs::write(&log, line.repeat(n)).unwrap();
        let before = std::fs::metadata(&log).unwrap().len();
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(tmp.path().join("tidy.lock"))
            .unwrap();
        holder.lock().unwrap();
        assert!(!tidy(tmp.path(), now(), claim_keep(23.0)).log_cut);
        assert_eq!(std::fs::metadata(&log).unwrap().len(), before);
        drop(holder);
        assert!(tidy(tmp.path(), now(), claim_keep(23.0)).log_cut);
    }

    #[test]
    fn the_log_cuts_lock_is_opened_again_after_it_is_made() {
        let tmp = tempfile::tempdir().unwrap();
        let line = "boring-card: a press line of some length\n";
        let n = usize::try_from(LOG_CAP).unwrap() / line.len() + 10;
        std::fs::write(tmp.path().join("press.log"), line.repeat(n)).unwrap();
        let lost = LockFileLost::between_the_opens();
        assert!(!cap_log(tmp.path()));
        drop(lost);
        assert!(cap_log(tmp.path()));
    }

    #[test]
    fn a_state_folder_that_is_not_there_is_nothing_to_tidy() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("nothing-here");
        assert_eq!(tidy(&gone, now(), claim_keep(23.0)), Tidied::default());
    }

    #[test]
    fn names_are_made_the_way_tidy_reads_them() {
        for name in [
            press_claim("1790000000.000100", 3),
            more_claim("1790000000.000100", "advice"),
            format!("{}{DONE}", press_claim("1.2", 1)),
            format!("{}{SETTLED}", more_claim("1.2", "review")),
        ] {
            assert!(is_claim(&name), "{name}");
        }
        assert!(is_lock(&card_lock("1790000000.000100")));
        assert!(is_event(&event_file(123, 456_789)));
        // what a hostile ts cannot do: climb out or break the pattern
        assert!(is_claim(&press_claim("../../1.2", 0)));
        assert!(!press_claim("../../etc/x", 0).contains('/'));
        // and names that only look like ours are not ours
        for name in [
            "press-release.pdf",
            "press-2024-report",
            "more-notes-2024",
            "more-1.2-advice.bak",
            "press-1.2-3.done.old",
            "press-1.2-",
        ] {
            assert!(!is_claim(name), "{name}");
        }
        assert!(!is_lock("card-photo.lock") && !is_lock("card-1.2.lock.bak"));
        assert!(!is_event("1-2-3.json") && !is_event("a-b.json") && !is_event("1-2.jsonx"));
    }
}
