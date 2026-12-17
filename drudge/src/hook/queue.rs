//! The hand-off queue between the host hook and the ingest worker (`agents/shared/distill_queue.py`):
//! one JSON file per session under `~/.cache/boring-distill/queue`, written through a temporary
//! file and renamed so a reader sees the old item or the new one and never half of either.

use super::markers::{self, mark_dir, safe_id};
use super::pyfmt::{J, dumps};
use super::transcript::parse_line;
use super::{Crash, Env, Outcome, events};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;

/// `distill_queue.QueueItem`.
#[derive(Debug, Clone)]
pub struct QueueItem {
    pub session_id: String,
    pub agent: String,
    pub origin: String,
    pub repo: String,
    pub text: String,
    pub enqueued_at: f64,
    /// `text` holds only the turns after this transcript time; `None` is from the start.
    pub since: Option<Since>,
    /// Transcript time of the last row in the text.
    pub until: Option<f64>,
}

/// A resume point. A queued item written by hand may carry it as an integer, and Python writes
/// it back the way it read it.
#[derive(Debug, Clone, Copy)]
pub struct Since {
    pub secs: f64,
    whole: Option<i64>,
}

impl Since {
    #[must_use]
    pub fn float(secs: f64) -> Self {
        Self { secs, whole: None }
    }

    fn json(self) -> J {
        self.whole.map_or(J::Float(self.secs), J::Int)
    }
}

fn float_or_null(v: Option<f64>) -> J {
    v.map_or(J::Null, J::Float)
}

impl QueueItem {
    fn json(&self) -> J {
        J::obj([
            ("session_id", J::str(&self.session_id)),
            ("agent", J::str(&self.agent)),
            ("origin", J::str(&self.origin)),
            ("repo", J::str(&self.repo)),
            ("text", J::str(&self.text)),
            ("enqueued_at", J::Float(self.enqueued_at)),
            ("since", self.since.map_or(J::Null, Since::json)),
            ("until", float_or_null(self.until)),
        ])
    }
}

pub(crate) fn queue_dir(env: &Env) -> PathBuf {
    mark_dir(env).join("queue")
}

pub(crate) fn item_path(env: &Env, session_id: &str) -> PathBuf {
    queue_dir(env).join(format!("{}.json", safe_id(session_id)))
}

/// `distill_queue._parse` — `None` for anything `QueueItem(**json.load(f))` refuses. The value is
/// the item's `since`.
fn parsed_since(env: &Env, session_id: &str) -> Result<Queued, Crash> {
    let Ok(bytes) = std::fs::read(item_path(env, session_id)) else {
        return Ok(Queued::Unreadable);
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(Queued::Unreadable);
    };
    let Some(Value::Object(map)) = parse_line(&text) else {
        return Ok(Queued::Unreadable);
    };
    let required = ["session_id", "agent", "origin", "repo", "text"];
    let optional = ["enqueued_at", "since", "until"];
    if required.iter().any(|k| !map.contains_key(*k))
        || map
            .keys()
            .any(|k| !required.contains(&k.as_str()) && !optional.contains(&k.as_str()))
    {
        return Ok(Queued::Unreadable);
    }
    match map.get("since") {
        None | Some(Value::Null) => Ok(Queued::Item(None)),
        Some(Value::Number(n)) => Ok(Queued::Item(n.as_f64().map(|secs| Since {
            secs,
            whole: n.as_i64(),
        }))),
        Some(_) => Err(Crash(
            "TypeError: queued `since` is not a number".to_owned(),
        )),
    }
}

/// `distill_queue._parse` for the text of one queue file: the item, or `None` for anything
/// `QueueItem(**json.load(f))` refuses (a missing or unknown key) or whose values are not the
/// strings and numbers the queue writes.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn parse_item(text: &str) -> Option<QueueItem> {
    let Some(Value::Object(map)) = parse_line(text) else {
        return None;
    };
    let required = ["session_id", "agent", "origin", "repo", "text"];
    let optional = ["enqueued_at", "since", "until"];
    if required.iter().any(|k| !map.contains_key(*k))
        || map
            .keys()
            .any(|k| !required.contains(&k.as_str()) && !optional.contains(&k.as_str()))
    {
        return None;
    }
    let field = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_owned);
    let since = match map.get("since") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(Since {
            secs: n.as_f64()?,
            whole: n.as_i64(),
        }),
        Some(_) => return None,
    };
    let enqueued_at = match map.get("enqueued_at") {
        None => chrono::Utc::now().timestamp_micros() as f64 / 1e6,
        Some(Value::Number(n)) => n.as_f64()?,
        Some(_) => return None,
    };
    let until = match map.get("until") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(n.as_f64()?),
        Some(_) => return None,
    };
    Some(QueueItem {
        session_id: field("session_id")?,
        agent: field("agent")?,
        origin: field("origin")?,
        repo: field("repo")?,
        text: field("text")?,
        enqueued_at,
        since,
        until,
    })
}

/// What the queue file of a session says: nothing usable, or an item and where it starts.
enum Queued {
    Unreadable,
    Item(Option<Since>),
}

/// `distill_queue.resume_since` — the transcript time after which this session is not yet in
/// memory. A dead session resumes after its death; a queued item carries its own start over;
/// otherwise the done marker says how far memory goes.
pub fn resume_since(env: &Env, session_id: &str) -> Result<Option<Since>, Crash> {
    if let Some(dead) = markers::dead_time(env, session_id) {
        return Ok(Some(Since::float(dead)));
    }
    if item_path(env, session_id).exists()
        && let Queued::Item(since) = parsed_since(env, session_id)?
    {
        return Ok(since);
    }
    Ok(markers::done_time(env, session_id).map(Since::float))
}

async fn dead_event(env: &Env, item: &QueueItem, status: &str, reason: &str, out: &mut Outcome) {
    events::try_append(
        env,
        "distill-queue",
        "distill_queue_dead",
        status,
        &[
            ("reason", json!(reason)),
            ("agent", json!(item.agent)),
            ("session_id", json!(item.session_id)),
        ],
        out,
    )
    .await;
}

/// `mkstemp(dir, suffix=".tmp")` — `tmp<8 random chars>.tmp`, mode 0600, created exclusively.
fn create_temp(dir: &std::path::Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    let mut attempt = 0u32;
    loop {
        let seed = format!(
            "{}-{attempt}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        );
        let random = &hex::encode(Sha256::digest(seed.as_bytes()))[..8];
        let tmp = dir.join(format!("tmp{random}.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// `distill_queue.enqueue` — write `item` atomically over any earlier item of the same session and
/// mark it pending. `false` when a dead session has no tail to offer.
pub async fn enqueue(env: &Env, item: &QueueItem, out: &mut Outcome) -> Result<bool, Crash> {
    if env.cancelled() {
        return Ok(false);
    }
    if markers::is_dead(env, &item.session_id) {
        if item.since.is_none() {
            dead_event(env, item, "skipped", "dead_no_new_turns", out).await;
            out.warn(&format!(
                "[distill-queue] dead session not queued: {}",
                item.session_id
            ));
            return Ok(false);
        }
        dead_event(env, item, "requeued", "dead_requeued_tail", out).await;
        out.warn(&format!(
            "[distill-queue] dead session re-queued with its tail: {}",
            item.session_id
        ));
    }
    let io = |e: &std::io::Error| Crash(format!("OSError: {e}"));
    let dir = queue_dir(env);
    std::fs::create_dir_all(&dir).map_err(|e| io(&e))?;
    let (tmp, mut file) = create_temp(&dir).map_err(|e| io(&e))?;
    let written = file
        .write_all(dumps(&item.json(), false, false).as_bytes())
        .and_then(|()| file.flush())
        .and_then(|()| std::fs::rename(&tmp, item_path(env, &item.session_id)));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.map_err(|e| io(&e))?;
    markers::mark_pending(env, &item.session_id)?;
    Ok(true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const BASE: &str =
        r#"{"session_id": "s", "agent": "a", "origin": "o", "repo": "r", "text": "t"}"#;

    #[test]
    fn an_item_with_only_the_required_keys_reads() {
        let item = parse_item(BASE).unwrap();
        assert_eq!((item.session_id.as_str(), item.text.as_str()), ("s", "t"));
        assert!(item.since.is_none() && item.until.is_none());
    }

    #[test]
    fn since_and_until_read_as_numbers_or_null() {
        let full = r#"{"session_id": "s", "agent": "a", "origin": "o", "repo": "r", "text": "t",
                        "enqueued_at": 5.5, "since": 7, "until": null}"#;
        let item = parse_item(full).unwrap();
        assert_eq!(item.enqueued_at.to_bits(), 5.5_f64.to_bits());
        assert_eq!(
            item.since.map(|s| s.secs.to_bits()),
            Some(7.0_f64.to_bits())
        );
        assert!(item.until.is_none());
    }

    #[test]
    fn a_missing_unknown_or_mistyped_key_is_no_item() {
        for bad in [
            r#"{"session_id": "s", "agent": "a", "origin": "o", "repo": "r"}"#,
            r#"{"session_id": "s", "agent": "a", "origin": "o", "repo": "r", "text": "t", "x": 1}"#,
            r#"{"session_id": "s", "agent": "a", "origin": "o", "repo": "r", "text": 5}"#,
            r#"{"session_id": "s", "agent": "a", "origin": "o", "repo": "r", "text": "t", "since": "1"}"#,
            r#"{"session_id": "s", "agent": "a", "origin": "o", "repo": "r", "text": "t", "until": "1"}"#,
            r#"{"session_id": "s", "agent": "a", "origin": "o", "repo": "r", "text": "t", "enqueued_at": "1"}"#,
            "[1]",
            "not json",
            "",
        ] {
            assert!(parse_item(bad).is_none(), "{bad}");
        }
    }
}
