//! The queue folder as the worker reads it (`agents/shared/distill_queue.py`: `drain`, `is_queued`,
//! `remove`). The hooks write it (`hook::queue`); the worker takes sessions out of it.

use crate::hook::queue::{QueueItem, item_path, parse_item, queue_dir};
use crate::hook::{Crash, Env, Outcome};
use std::path::Path;

/// `distill_queue.is_queued` — a queue file exists for the session.
#[must_use]
pub fn is_queued(env: &Env, session_id: &str) -> bool {
    item_path(env, session_id).exists()
}

/// `distill_queue._parse` on a file: `None` for a file that cannot be read, is not UTF-8, or is not
/// an item.
/// An item with no `enqueued_at` is not one either: Python stamps it with the time of each read, so
/// it would sort last for ever, never equal itself, and fill the room of every tick.
fn read_item(path: &Path) -> Option<QueueItem> {
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let has_time = serde_json::from_str::<serde_json::Value>(&text)
        .is_ok_and(|v| v.get("enqueued_at").is_some_and(|t| !t.is_null()));
    if !has_time {
        return None;
    }
    parse_item(&text)
}

/// The session's queue file as it is now: `None` when there is none or nothing can read it.
#[must_use]
pub fn read_current(env: &Env, session_id: &str) -> Option<QueueItem> {
    read_item(&item_path(env, session_id))
}

/// `<name>.bad`, or the first `<name>.bad.<n>` nobody has taken: a file set aside never overwrites
/// one set aside before.
fn bad_name(dir: &Path, name: &str) -> std::path::PathBuf {
    let first = dir.join(format!("{name}.bad"));
    if !first.exists() {
        return first;
    }
    (1..1_000_000)
        .map(|n| dir.join(format!("{name}.bad.{n}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

/// `distill_queue.drain(limit)` — the queued sessions, oldest first. A file nothing can read is set
/// aside as `<name>.bad` (one stderr line) so it neither blocks the queue nor vanishes; when even
/// the renaming fails the file is left where it is and said so, and the tick goes on without it
/// (Python raises there and the tick ends before it has drained anything).
#[allow(clippy::case_sensitive_file_extension_comparisons)]
pub fn drain(env: &Env, limit: Option<usize>, out: &mut Outcome) -> Result<Vec<QueueItem>, Crash> {
    let dir = queue_dir(env);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .map_err(|e| Crash(format!("OSError: {e}")))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".json"))
        .collect();
    names.sort();
    let mut items = Vec::new();
    for name in names {
        let path = dir.join(&name);
        if let Some(item) = read_item(&path) {
            items.push(item);
            continue;
        }
        let aside = bad_name(&dir, &name);
        match std::fs::rename(&path, &aside) {
            Ok(()) => out.warn(&format!(
                "[distill-queue] unreadable queue file set aside: {}",
                aside.file_name().unwrap_or_default().to_string_lossy()
            )),
            Err(e) => out.warn(&format!(
                "[distill-queue] unreadable queue file {name} could not be set aside: {e}"
            )),
        }
    }
    items.sort_by(|a, b| a.enqueued_at.total_cmp(&b.enqueued_at));
    if let Some(n) = limit {
        items.truncate(n);
    }
    Ok(items)
}

/// Whether two reads of a queue file are the same item: what the hooks rewrite whole when a session
/// that was queued gets new turns.
#[must_use]
pub fn same_item(a: &QueueItem, b: &QueueItem) -> bool {
    a.session_id == b.session_id
        && a.agent == b.agent
        && a.origin == b.origin
        && a.repo == b.repo
        && a.text == b.text
        && a.enqueued_at.to_bits() == b.enqueued_at.to_bits()
        && a.since.map(|s| s.secs.to_bits()) == b.since.map(|s| s.secs.to_bits())
        && a.until.map(f64::to_bits) == b.until.map(f64::to_bits)
}

/// What [`remove_if_unchanged`] did to the queue file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removed {
    /// The file was the item that was read, and is gone.
    Yes,
    /// The file is a different item now (the session was queued again while it was distilled): it
    /// stays for the next tick.
    Changed,
    /// There was no file.
    Absent,
}

/// `distill_queue.remove`, for a worker that read `item` some time ago: delete the session's queue
/// file only if it still is that item. Python deletes whatever is there, so new turns queued while
/// the session was being distilled are lost with it.
///
/// The file is read again just before it is unlinked; a writer that replaces it in the instant
/// between the two is not seen (only a rename can close that, and a crash in the middle of one
/// would leave a session in a file nobody reads).
pub fn remove_if_unchanged(env: &Env, item: &QueueItem) -> Result<Removed, Crash> {
    let path = item_path(env, &item.session_id);
    if !path.exists() {
        return Ok(Removed::Absent);
    }
    match read_item(&path) {
        Some(now) if same_item(&now, item) => match std::fs::remove_file(&path) {
            Ok(()) => Ok(Removed::Yes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Removed::Absent),
            Err(e) => Err(Crash(format!("OSError: {e}"))),
        },
        _ => Ok(Removed::Changed),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn env_in(dir: &Path) -> Env {
        Env::from_pairs(&[]).with_mark_dir(dir.to_str().unwrap())
    }

    fn put(env: &Env, name: &str, body: &str) {
        let dir = queue_dir(env);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), body).unwrap();
    }

    fn item_json(sid: &str, at: f64, text: &str) -> String {
        format!(
            r#"{{"session_id": "{sid}", "agent": "a", "origin": "o", "repo": "r", "text": "{text}", "enqueued_at": {at}}}"#
        )
    }

    #[test]
    fn the_oldest_comes_first_and_the_limit_cuts_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        put(&env, "b.json", &item_json("b", 2.0, "t"));
        put(&env, "a.json", &item_json("a", 3.0, "t"));
        put(&env, "c.json", &item_json("c", 1.0, "t"));
        let mut out = Outcome::default();
        let all = drain(&env, None, &mut out).unwrap();
        let ids: Vec<_> = all.iter().map(|i| i.session_id.as_str()).collect();
        assert_eq!(ids, ["c", "b", "a"]);
        let two = drain(&env, Some(2), &mut out).unwrap();
        assert_eq!(two.len(), 2);
        assert_eq!(out.stderr, "");
    }

    #[test]
    fn a_file_nothing_can_read_is_set_aside_not_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        put(&env, "good.json", &item_json("good", 1.0, "t"));
        put(&env, "torn.json", "{\"session_id\": ");
        put(
            &env,
            "extra.json",
            r#"{"session_id": "x", "agent": "a", "origin": "o", "repo": "r", "text": "t", "surprise": 1}"#,
        );
        std::fs::create_dir(queue_dir(&env).join("dir.json")).unwrap();
        std::fs::write(queue_dir(&env).join("latin.json"), [0xff, 0xfe, b'{']).unwrap();
        let mut out = Outcome::default();
        let items = drain(&env, None, &mut out).unwrap();
        assert_eq!(items.len(), 1);
        let left: Vec<String> = {
            let mut v: Vec<_> = std::fs::read_dir(queue_dir(&env))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        assert_eq!(
            left,
            [
                "dir.json.bad",
                "extra.json.bad",
                "good.json",
                "latin.json.bad",
                "torn.json.bad"
            ]
        );
        assert_eq!(out.stderr.lines().count(), 4, "{}", out.stderr);
        // A second drain does not meet them again.
        let mut again = Outcome::default();
        assert_eq!(drain(&env, None, &mut again).unwrap().len(), 1);
        assert_eq!(again.stderr, "");
    }

    #[test]
    fn a_queue_file_is_removed_only_while_it_is_the_item_that_was_read() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        put(&env, "s.json", &item_json("s", 1.5, "old"));
        let mut out = Outcome::default();
        let read = drain(&env, None, &mut out).unwrap().remove(0);
        // The session ends again while it is distilled: the file now holds the new tail.
        put(&env, "s.json", &item_json("s", 9.5, "old and new"));
        assert_eq!(remove_if_unchanged(&env, &read).unwrap(), Removed::Changed);
        assert!(is_queued(&env, "s"));
        // The control: the item that is there is the item that was read.
        let current = drain(&env, None, &mut out).unwrap().remove(0);
        assert_eq!(remove_if_unchanged(&env, &current).unwrap(), Removed::Yes);
        assert!(!is_queued(&env, "s"));
        assert_eq!(
            remove_if_unchanged(&env, &current).unwrap(),
            Removed::Absent
        );
    }

    #[test]
    fn the_same_time_with_other_words_is_another_item() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        put(&env, "s.json", &item_json("s", 1.5, "first"));
        let mut out = Outcome::default();
        let read = drain(&env, None, &mut out).unwrap().remove(0);
        put(&env, "s.json", &item_json("s", 1.5, "second"));
        assert_eq!(remove_if_unchanged(&env, &read).unwrap(), Removed::Changed);
    }

    #[test]
    fn the_same_words_queued_again_later_is_another_item() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        put(&env, "s.json", &item_json("s", 1.5, "same"));
        let mut out = Outcome::default();
        let read = drain(&env, None, &mut out).unwrap().remove(0);
        put(&env, "s.json", &item_json("s", 7.5, "same"));
        assert_eq!(remove_if_unchanged(&env, &read).unwrap(), Removed::Changed);
        assert!(is_queued(&env, "s"));
    }

    #[test]
    fn a_file_that_became_unreadable_is_not_the_item_and_is_not_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        put(&env, "s.json", &item_json("s", 1.5, "first"));
        let mut out = Outcome::default();
        let read = drain(&env, None, &mut out).unwrap().remove(0);
        put(&env, "s.json", "{\"session_id\": ");
        assert_eq!(remove_if_unchanged(&env, &read).unwrap(), Removed::Changed);
        assert!(is_queued(&env, "s"), "the next drain sets it aside as .bad");
    }
}
