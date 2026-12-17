//! The worker killed at each of the three places a tick can be killed between taking a session and
//! letting it go, and what the next tick does about it; the tick lock; the entry point itself.
//! Rust only: Python has no lock and cannot be killed on cue. Every run is the real binary on a
//! fake HOME, the model and the sockets replaced by test knobs, so nothing leaves the machine.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_drudge");

struct Home {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        Self { _dir: dir, path }
    }

    fn marks(&self) -> PathBuf {
        self.path.join(".cache/boring-distill")
    }

    fn queue(&self, sid: &str, at: f64) {
        let dir = self.marks().join("queue");
        std::fs::create_dir_all(&dir).unwrap();
        let item = json!({"session_id": sid, "agent": "claude-code", "origin": "personal",
            "repo": "r", "text": "x", "enqueued_at": at, "since": null, "until": null});
        std::fs::write(dir.join(format!("{sid}.json")), item.to_string()).unwrap();
    }

    fn has(&self, rel: &str) -> bool {
        self.marks().join(rel).exists()
    }

    fn events(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path.join("events.ndjson"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn statuses(&self) -> Vec<String> {
        self.events()
            .iter()
            .filter(|e| e["event"] == "ingest_queue")
            .map(|e| {
                format!(
                    "{}:{}",
                    e["session_id"].as_str().unwrap_or("-"),
                    e["status"].as_str().unwrap()
                )
            })
            .collect()
    }

    /// `drudge distill worker --drain-only`, with the model saying `script` and `kill` the place to die.
    fn run(&self, script: &str, kill: Option<&str>) -> Output {
        match kill {
            Some(point) => self.run_with(script, &[("DRUDGE_TEST_KILL", point)]),
            None => self.run_with(script, &[]),
        }
    }

    fn run_with(&self, script: &str, extra: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.args(["distill", "worker", "--drain-only"])
            .env_clear()
            .env("HOME", &self.path)
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("BORING_EVENT_SINK", "spool")
            .env("BORING_EVENT_LOG", self.path.join("events.ndjson"))
            .env("DRUDGE_TEST_BUDGET", "within")
            .env("DRUDGE_TEST_REACHABLE", "yes")
            .stdin(Stdio::null());
        if !script.is_empty() {
            cmd.env("DRUDGE_TEST_DISTILL", script);
        }
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn lock_of(home: &Home) -> PathBuf {
    home.marks().join("ingest-worker.lock")
}

/// Killed before the model was asked: nothing was spent and nothing changed, so the next tick
/// simply does it.
#[test]
fn killed_before_distilling_the_next_tick_does_it() {
    let home = Home::new();
    home.queue("s1", 1.0);
    let killed = home.run("-=ok", Some("before_distill"));
    assert_eq!(killed.status.code(), Some(137), "{}", text(&killed.stderr));
    assert!(home.has("queue/s1.json") && !home.has("s1.ts") && !home.has("s1.retry"));
    assert_eq!(home.statuses().len(), 0, "{:?}", home.statuses());
    // It died holding the lock; its pid is gone, so the next tick takes it over at once.
    assert!(lock_of(&home).exists());
    let next = home.run("-=ok", None);
    assert_eq!(next.status.code(), Some(0), "{}", text(&next.stderr));
    assert!(home.has("s1.ts") && !home.has("queue/s1.json"));
    assert_eq!(home.statuses(), ["s1:ok"]);
    assert!(
        text(&next.stderr).contains("taking over a stale tick lock"),
        "{}",
        text(&next.stderr)
    );
    assert!(!lock_of(&home).exists());
}

/// Killed after the note was saved and before the done marker: nothing says it is finished, so the
/// next tick distills it again. What the second try writes the door decides; the worker cannot know.
#[test]
fn killed_after_saving_before_the_marker_the_session_is_tried_again() {
    let home = Home::new();
    home.queue("s1", 1.0);
    let killed = home.run("-=ok", Some("after_distill"));
    assert_eq!(killed.status.code(), Some(137));
    assert!(home.has("queue/s1.json") && !home.has("s1.ts"));
    let next = home.run("-=ok", None);
    assert_eq!(next.status.code(), Some(0), "{}", text(&next.stderr));
    assert!(home.has("s1.ts") && !home.has("queue/s1.json"));
    assert_eq!(home.statuses(), ["s1:ok"]);
}

/// Killed after the marker and before the file is deleted: the next tick sees it is done, only
/// removes the file, and does not pay the model again.
#[test]
fn killed_after_the_marker_before_the_delete_nothing_is_paid_twice() {
    let home = Home::new();
    home.queue("s1", 1.0);
    let killed = home.run("-=ok", Some("after_marker"));
    assert_eq!(killed.status.code(), Some(137));
    assert!(home.has("s1.ts") && home.has("queue/s1.json"));
    // A script that would fail the session if it were asked: it must not be.
    let next = home.run("s1=failed:the model was asked again", None);
    assert_eq!(next.status.code(), Some(0), "{}", text(&next.stderr));
    assert!(!home.has("queue/s1.json") && !home.has("s1.retry"));
    assert_eq!(home.statuses(), ["s1:skipped"]);
}

/// A second worker that cannot take the lock says so once, writes one deferred event, exits 0, and
/// leaves the queue and the markers as they are.
#[test]
fn a_second_worker_does_nothing_and_says_so() {
    let home = Home::new();
    home.queue("s1", 1.0);
    std::fs::create_dir_all(home.marks()).unwrap();
    // A holder that is alive: this very test process, on the same side.
    std::fs::write(
        lock_of(&home),
        format!("{}\nsomewhere\nhost\n", std::process::id()),
    )
    .unwrap();
    let out = home.run("-=ok", None);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        stderr
            .lines()
            .filter(|l| l.contains("another tick holds the lock"))
            .count(),
        1,
        "{stderr}"
    );
    assert!(home.has("queue/s1.json") && !home.has("s1.ts"));
    let events = home.events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["event"], "ingest_queue");
    assert_eq!(events[0]["status"], "deferred");
    assert!(
        events[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("tick lock: another tick holds the lock")
    );
    assert!(
        lock_of(&home).exists(),
        "the holder's lock is not ours to remove"
    );
}

/// With no script the worker calls the real engine entry (`distill_session`): a one-word transcript
/// has nothing to distill, so it is skipped before any model call and the session is done.
#[test]
fn the_real_engine_entry_is_the_one_the_worker_calls() {
    let home = Home::new();
    home.queue("s1", 1.0);
    let out = home.run("", None);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(home.has("s1.ts") && !home.has("queue/s1.json"));
    assert!(
        text(&out.stderr).contains("SKIP before model"),
        "{}",
        text(&out.stderr)
    );
    let resolutions: Vec<Value> = home
        .events()
        .into_iter()
        .filter(|e| e["event"] == "distill_resolution")
        .collect();
    assert_eq!(resolutions.len(), 1, "{resolutions:?}");
    assert_eq!(resolutions[0]["session_id"], "s1");
}

/// A queue file that changed while its session was distilled is not deleted: the new tail waits.
#[test]
fn a_file_that_changed_while_it_was_distilled_stays() {
    let home = Home::new();
    home.queue("s1", 1.0);
    home.queue("s2", 2.0);
    // A hook queues s1 again (a later turn) between the worker's read and its delete.
    let out = home.run_with("-=ok", &[("DRUDGE_TEST_REQUEUE", "s1")]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        home.has("s1.ts"),
        "the session was distilled up to what was read"
    );
    let kept: Value =
        serde_json::from_slice(&std::fs::read(home.marks().join("queue/s1.json")).unwrap())
            .unwrap();
    assert_eq!(
        kept["enqueued_at"],
        json!(1000.0),
        "the new tail is still there: {kept}"
    );
    assert!(
        !home.has("queue/s2.json"),
        "an untouched file goes as before"
    );
}
