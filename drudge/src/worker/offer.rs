//! The offer half of a tick: find the finished sessions in the window and put the oldest of them
//! into the queue (`main`'s scan in `ingest-worker.py`). The scan tops the queue up to one tick's
//! worth and no more, so nothing waits past `PENDING_TTL` for a later tick's drain.

use super::knobs::Knobs;
use super::log::{self, Offer};
use super::mirror::{agent_for_dir, source_dirs};
use super::queue_files::{drain, is_queued};
use crate::hook::collect::{glob_jsonl_one_down, mtime_of, now, session_id_of, size_of};
use crate::hook::queue::{self, QueueItem};
use crate::hook::{Crash, Env, Outcome, collect_claude, markers, repo_table, transcript};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Below this many characters a session has no real content: done, never offered again.
const MIN_TEXT: usize = 500;

/// What the scan did, for the idle event and the tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scan {
    pub offered: usize,
    /// How many sessions passed the window, size and eligibility checks.
    pub eligible: usize,
    /// How many the queue had room for.
    pub room: i64,
}

/// A session found in the window: when it was last written, where, and which folder it was in.
struct Candidate {
    mtime: f64,
    path: PathBuf,
    source_dir: String,
}

/// The file went away between the walk and the look at it: that file alone is left out.
fn vanished(path: &Path, out: &mut Outcome) {
    out.warn(&format!(
        "[ingest-worker] {} vanished while the folder was scanned; skipped",
        path.display()
    ));
}

/// `_eligible` — not done, not dead, not queued, not pending or retrying within its TTL, and not
/// written to in the last `stable_age_seconds`. `None`: the file vanished.
fn eligible(env: &Env, knobs: &Knobs, path: &Path) -> Option<bool> {
    let sid = session_id_of(path);
    let ttl = |s: f64| Some(s);
    if markers::is_done(env, &sid)
        || markers::is_dead(env, &sid)
        || is_queued(env, &sid)
        || markers::is_pending(env, &sid, ttl(knobs.collect.pending_ttl))
        || markers::is_retry(env, &sid, ttl(knobs.collect.retry_ttl))
    {
        return Some(false);
    }
    let stable = knobs.collect.stable_age_seconds;
    if stable > 0.0 {
        let mtime = mtime_of(path).ok()?;
        if mtime > now() - stable {
            return Some(false);
        }
    }
    Some(true)
}

/// The sessions to offer, oldest first.
fn candidates(env: &Env, knobs: &Knobs, dirs: &[String], out: &mut Outcome) -> Vec<Candidate> {
    let cutoff = now() - knobs.collect.window_hours * 3600.0;
    let mut found = Vec::new();
    for d in dirs {
        for path in glob_jsonl_one_down(Path::new(d)) {
            let Ok(mtime) = mtime_of(&path) else {
                vanished(&path, out);
                continue;
            };
            if mtime < cutoff {
                continue;
            }
            let Ok(size) = size_of(&path) else {
                vanished(&path, out);
                continue;
            };
            if !knobs.collect.big_enough(size) {
                continue;
            }
            match eligible(env, knobs, &path) {
                Some(true) => found.push(Candidate {
                    mtime,
                    path,
                    source_dir: d.clone(),
                }),
                Some(false) => {}
                None => vanished(&path, out),
            }
        }
    }
    found.sort_by(|a, b| a.mtime.total_cmp(&b.mtime));
    found
}

/// `_origin_repo` — what the host's hooks left in the repo table, else what git says here (which
/// inside the container cannot see the host's folders and so finds no repo).
async fn origin_repo(env: &Env, cwd: &str, out: &mut Outcome) -> (String, String, &'static str) {
    if let Some((origin, repo)) = repo_table::read_nearest(env, cwd) {
        return (origin, repo, "host");
    }
    let (origin, repo) = repo_table::origin_and_repo(env, cwd, &mut out.stderr).await;
    (origin, repo, "container")
}

/// A session that cannot be read (no permission, a file that is not text, a row of a shape the
/// reader refuses) is that session's failure: a retry marker, a dead letter on the fifth, and the
/// tick goes on with the sessions behind it. Python dies here, before it has drained the queue.
async fn set_aside(
    env: &Env,
    sid: &str,
    agent: &str,
    why: &Crash,
    out: &mut Outcome,
) -> Result<(), Crash> {
    out.warn(&format!("[ingest-worker] {sid}: {why}; marked for retry"));
    let reason = format!("unreadable transcript: {why}");
    super::drain::mark_retry_anyway(env, sid, &reason, out)?;
    let status = if markers::is_dead(env, sid) {
        "dead"
    } else {
        "failed"
    };
    log::queue(
        env,
        status,
        &reason,
        vec![("agent", json!(agent)), ("session_id", json!(sid))],
        out,
    )
    .await;
    Ok(())
}

/// The cwd a transcript names, as text. A cwd that is not text is a transcript the reader refuses.
fn cwd_of(path: &Path) -> Result<String, Crash> {
    match collect_claude::transcript_cwd(path) {
        Value::String(s) => Ok(s),
        other => Err(Crash(format!(
            "AttributeError: cwd is not text: {}",
            crate::hook::pyfmt::py_repr_value(&other)
        ))),
    }
}

/// What reading one session gives the queue.
struct Prepared {
    text: String,
    source_chars: usize,
    cwd: String,
    until: Option<f64>,
}

/// Extract the session whole (the engine splits long ones into chunks), once. `None`: the session
/// ends inside a character and is read again later.
fn prepare(
    env: &Env,
    knobs: &Knobs,
    sid: &str,
    path: &Path,
    still_written: fn(&Path, f64) -> bool,
    out: &mut Outcome,
) -> Result<Option<Prepared>, Crash> {
    let path_text = path.to_string_lossy();
    let read = transcript::extract(&path_text, &knobs.format, env)?;
    // Asked after the read, so a write that landed during it is seen: this time it is left alone
    // and leaves no trace. A cut that has stayed is final and is counted below as one bad line.
    if still_written(path, knobs.collect.stable_age_seconds) {
        out.warn(&format!(
            "[ingest-worker] {sid}: still being written (ends inside a character); left for a later tick"
        ));
        return Ok(None);
    }
    if read.skipped_lines > 0 {
        out.warn(&format!(
            "[ingest-worker] {sid}: skipped {} unreadable transcript line(s)",
            read.skipped_lines
        ));
    }
    let source_chars = read.text.chars().count();
    let cwd = cwd_of(path)?;
    let until = transcript::last_timestamp(&path_text, None)?;
    Ok(Some(Prepared {
        text: read.text,
        source_chars,
        cwd,
        until,
    }))
}

/// The scan. The caller drains the queue afterwards and writes the idle event.
pub async fn run(env: &Env, knobs: &Knobs, out: &mut Outcome) -> Result<Scan, Crash> {
    scan_with(env, knobs, transcript::still_being_written, out).await
}

/// [`run`] with the question "is this file still being written" handed in, so a scene can have one
/// file say yes and watch the ones behind it still go.
async fn scan_with(
    env: &Env,
    knobs: &Knobs,
    still_written: fn(&Path, f64) -> bool,
    out: &mut Outcome,
) -> Result<Scan, Crash> {
    let dirs = source_dirs(env, &mut out.stderr)?;
    let found = candidates(env, knobs, &dirs, out);
    let queued_now = i64::try_from(drain(env, None, out)?.len()).unwrap_or(i64::MAX);
    let room = (knobs.queue_per_tick - queued_now).max(0);
    let mut scan = Scan {
        offered: 0,
        eligible: found.len(),
        room,
    };
    if !found.is_empty() && !matches!(knobs.format.as_str(), "claude-json" | "codex-jsonl") {
        return Err(Crash(format!(
            "ValueError: unsupported transcript format: {}",
            knobs.format
        )));
    }
    for c in &found {
        if i64::try_from(scan.offered).unwrap_or(i64::MAX) >= room {
            break;
        }
        let sid = session_id_of(&c.path);
        let agent = agent_for_dir(&c.source_dir);
        let prepared = match prepare(env, knobs, &sid, &c.path, still_written, out) {
            Ok(Some(p)) => p,
            Ok(None) => continue,
            Err(why) => {
                set_aside(env, &sid, agent, &why, out).await?;
                continue;
            }
        };
        if prepared.source_chars < MIN_TEXT {
            markers::mark_done(env, &sid, None)?;
            log::offer(
                env,
                Offer::Skipped,
                agent,
                vec![
                    ("session_id", json!(sid)),
                    ("reason", json!("too_short")),
                    ("source_chars", json!(prepared.source_chars)),
                ],
                out,
            )
            .await;
            continue;
        }
        let (origin, repo, repo_source) = origin_repo(env, &prepared.cwd, out).await;
        #[allow(clippy::cast_precision_loss)]
        let enqueued_at = chrono::Utc::now().timestamp_micros() as f64 / 1e6;
        let item = QueueItem {
            session_id: sid.clone(),
            agent: agent.to_owned(),
            origin: origin.clone(),
            repo: repo.clone(),
            text: prepared.text,
            enqueued_at,
            since: None,
            until: prepared.until,
        };
        queue::enqueue(env, &item, out).await?;
        scan.offered += 1;
        log::offer(
            env,
            Offer::Queued,
            agent,
            vec![
                ("session_id", json!(sid)),
                ("origin", json!(origin)),
                ("repo", json!(repo)),
                ("repo_source", json!(repo_source)),
                ("source_chars", json!(prepared.source_chars)),
                (
                    "slice_end",
                    json!(if prepared.until.is_none() {
                        "missing"
                    } else {
                        "transcript"
                    }),
                ),
            ],
            out,
        )
        .await;
    }
    Ok(scan)
}

/// The idle event: nothing was offered, either because nothing was eligible or because the queue
/// had no room this tick, and it says which with real numbers.
pub async fn log_idle(env: &Env, scan: Scan, out: &mut Outcome) {
    if scan.offered == 0 {
        log::offer(
            env,
            Offer::Ok,
            "claude-code",
            vec![
                ("offered", json!(0)),
                ("eligible", json!(scan.eligible)),
                ("room", json!(scan.room)),
            ],
            out,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn knobs(home: &Path) -> Knobs {
        let env = Env::from_pairs(&[("HOME", home.to_str().unwrap())]);
        let mut k = Knobs::load(&env, &mut String::new()).unwrap();
        k.collect.stable_age_seconds = 100.0;
        k
    }

    fn cut_transcript(home: &Path, age_secs: u64) -> std::path::PathBuf {
        let path = home.join("t.jsonl");
        let mut bytes = br#"{"type":"user","timestamp":"2026-12-01T10:00:00Z","message":{"role":"user","content":"hello"}}"#.to_vec();
        bytes.push(b'\n');
        bytes.extend_from_slice(br#"{"a":""#);
        bytes.extend_from_slice(&"나".as_bytes()[..2]);
        std::fs::write(&path, bytes).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(when)
            .unwrap();
        path
    }

    /// One file that is still being written is left for a later tick and the scan goes on: the
    /// session behind it is queued in this one.
    #[tokio::test]
    async fn one_file_being_written_does_not_stop_the_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let env = Env::from_pairs(&[("HOME", home.to_str().unwrap())]);
        let k = knobs(home);
        let dir = home.join(".claude/projects/-a");
        std::fs::create_dir_all(&dir).unwrap();
        let row = |role: &str| {
            serde_json::json!({"type": role, "timestamp": "2026-12-01T10:00:00Z", "cwd": "",
                "message": {"role": role, "content": format!("{role} {}", "word ".repeat(4000))}})
            .to_string()
                + "\n"
        };
        for (name, age) in [("first", 9000), ("second", 8000)] {
            let path = dir.join(format!("{name}.jsonl"));
            std::fs::write(&path, row("user") + &row("assistant")).unwrap();
            let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        let mut out = Outcome::default();
        let scan = scan_with(&env, &k, |p, _| p.ends_with("first.jsonl"), &mut out)
            .await
            .unwrap();
        assert_eq!(scan.offered, 1, "{}", out.stderr);
        let queue = home.join(".cache/boring-distill/queue");
        assert!(queue.join("second.json").exists() && !queue.join("first.json").exists());
    }

    /// A cut last line in a file written to a moment ago is a write still in flight: skipped this
    /// time with one line and no trace. Once the file has been quiet for the stable age the cut is
    /// final: only the fragment is dropped and counted, and the session is read.
    #[test]
    fn a_cut_last_line_waits_while_it_is_fresh_and_costs_one_line_when_it_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let env = Env::from_pairs(&[("HOME", home.to_str().unwrap())]);
        let k = knobs(home);

        let fresh = cut_transcript(home, 5);
        let mut out = Outcome::default();
        let real = transcript::still_being_written;
        assert!(
            prepare(&env, &k, "s", &fresh, real, &mut out)
                .unwrap()
                .is_none()
        );
        assert!(out.stderr.contains("still being written"), "{}", out.stderr);
        assert!(!home.join(".cache").exists(), "no trace: nothing written");

        let old = cut_transcript(home, 7200);
        let mut out = Outcome::default();
        let prepared = prepare(&env, &k, "s", &old, real, &mut out)
            .unwrap()
            .unwrap();
        assert!(prepared.text.contains("hello"));
        assert!(
            out.stderr.contains("skipped 1 unreadable transcript line"),
            "{}",
            out.stderr
        );
    }
}
