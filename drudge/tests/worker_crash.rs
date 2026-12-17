//! The worker killed at each of the three places a tick can be killed between taking a session and
//! letting it go, and what the next tick does about it; the tick lock; the entry point itself.
//! Rust only: Python has no lock and cannot be killed on cue. Every run is the real binary on a
//! fake HOME, the model and the sockets replaced by test knobs, so nothing leaves the machine.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_drudge");
const CLOSED: &str = "http://127.0.0.1:9";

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
            // The closed port, so a run that forgets to say where they are never reaches the real
            // door, engine or model.
            .env("BORING_DOOR_URL", CLOSED)
            .env("BORING_EVENT_SINK_URL", format!("{CLOSED}/events"))
            .env("BORING_DISTILL_BASE_URL", format!("{CLOSED}/v1"))
            .env("BORING_LLM_BASE_URL", format!("{CLOSED}/v1"))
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
    // It died holding the lock: the kernel let go of it with the process, and the file it leaves
    // behind holds nothing. The next tick runs at once, with nothing to take over.
    assert!(lock_of(&home).exists());
    let next = home.run("-=ok", None);
    assert_eq!(next.status.code(), Some(0), "{}", text(&next.stderr));
    assert!(home.has("s1.ts") && !home.has("queue/s1.json"));
    assert_eq!(home.statuses(), ["s1:ok"]);
    assert!(
        !text(&next.stderr).contains("lock"),
        "{}",
        text(&next.stderr)
    );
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

/// A holder of the lock that is alive: this test, with the same file open and flocked.
fn hold(home: &Home) -> std::fs::File {
    std::fs::create_dir_all(home.marks()).unwrap();
    let file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(lock_of(home))
        .unwrap();
    file.try_lock().expect("nobody else holds it yet");
    file
}

/// A worker that cannot take the lock says so once, writes one deferred event, exits 0, and leaves
/// the queue, the markers and the holder's lock as they are. Several starters at once, and a lock
/// file that is hours old, change nothing: the holder is alive, so it is theirs for as long as it
/// lives, and nobody deletes it.
#[test]
fn starters_that_find_a_live_holder_do_nothing_and_say_so() {
    let home = Home::new();
    home.queue("s1", 1.0);
    let holder = hold(&home);
    let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    holder.set_modified(two_hours_ago).unwrap();
    let runs: Vec<_> = (0..4)
        .map(|_| {
            let path = home.path.clone();
            std::thread::spawn(move || {
                Command::new(BIN)
                    .args(["distill", "worker", "--drain-only"])
                    .env_clear()
                    .env("HOME", &path)
                    .env("PATH", std::env::var("PATH").unwrap_or_default())
                    .env("BORING_EVENT_SINK", "spool")
                    .env("BORING_EVENT_LOG", path.join("events.ndjson"))
                    .env("DRUDGE_TEST_BUDGET", "within")
                    .env("DRUDGE_TEST_REACHABLE", "yes")
                    .env("DRUDGE_TEST_DISTILL", "-=ok")
                    .stdin(Stdio::null())
                    .output()
                    .unwrap()
            })
        })
        .collect();
    for run in runs {
        let out = run.join().unwrap();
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
    }
    assert!(home.has("queue/s1.json") && !home.has("s1.ts"));
    let events = home.events();
    assert_eq!(events.len(), 4, "one deferred event each: {events:?}");
    for e in &events {
        assert_eq!(e["event"], "ingest_queue");
        assert_eq!(e["status"], "deferred");
        assert!(
            e["reason"]
                .as_str()
                .unwrap()
                .starts_with("tick lock: another tick holds the lock")
        );
    }
    assert!(
        lock_of(&home).exists(),
        "the holder's lock is not ours to remove"
    );
    // Still the holder's: a new handle on the file is refused.
    let other = std::fs::File::options()
        .append(true)
        .open(lock_of(&home))
        .unwrap();
    assert!(matches!(
        other.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(holder);
}

/// A lock that cannot be made at all is not "held": the worker says it cannot lock, does not run,
/// and exits 1, so a broken lock is never read as a quiet one.
#[test]
fn a_lock_that_cannot_be_made_stops_the_worker_loudly() {
    let home = Home::new();
    home.queue("s1", 1.0);
    std::fs::create_dir_all(lock_of(&home)).unwrap();
    let out = home.run("-=ok", None);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("cannot open the tick lock"), "{stderr}");
    assert!(home.has("queue/s1.json") && !home.has("s1.ts"));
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

/// A transcript long enough for the end hook to queue it.
fn transcript(home: &Home) -> PathBuf {
    let row = |role: &str, at: &str| {
        let words = "가나다라마바사아자차카타파하".repeat(30);
        json!({"type": role, "timestamp": at, "cwd": "",
               "message": {"role": role, "content": format!("{role} {words}")}})
        .to_string()
            + "\n"
    };
    let path = home.path.join("t.jsonl");
    std::fs::write(
        &path,
        row("user", "2026-12-01T10:00:00Z") + &row("assistant", "2026-12-01T10:00:30Z"),
    )
    .unwrap();
    path
}

/// A session queued again while the worker is distilling it (a later turn; the real end hook is the
/// one that queues) is not lost: this tick leaves the new file, the next one distills it instead of
/// calling it done because a marker exists, and the one after finds nothing to do.
#[test]
fn a_session_queued_again_during_its_own_distill_is_distilled_in_the_next_tick() {
    let home = Home::new();
    home.queue("s1", 1.0);
    home.queue("s2", 2.0);
    let t = transcript(&home);
    let rule = format!("s1={}", t.display());
    let first = home.run_with("-=ok", &[("DRUDGE_TEST_REQUEUE", &rule)]);
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    assert!(
        home.has("s1.ts"),
        "the session was distilled up to what was read"
    );
    let kept: Value =
        serde_json::from_slice(&std::fs::read(home.marks().join("queue/s1.json")).unwrap())
            .unwrap();
    assert!(
        kept["enqueued_at"].as_f64().unwrap() > 1_000_000.0,
        "the new tail is still there, written by the hook: {kept}"
    );
    assert!(
        !home.has("queue/s2.json"),
        "an untouched file goes as before"
    );
    assert_eq!(home.statuses(), ["s1:ok", "s2:ok"]);

    let second = home.run("-=ok", None);
    assert_eq!(second.status.code(), Some(0), "{}", text(&second.stderr));
    assert_eq!(
        home.statuses(),
        ["s1:ok", "s2:ok", "s1:ok"],
        "the later turn was distilled, not called done: {}",
        text(&second.stderr)
    );
    assert!(!home.has("queue/s1.json"));

    let third = home.run("-=ok", None);
    assert_eq!(third.status.code(), Some(0), "{}", text(&third.stderr));
    assert_eq!(home.statuses().len(), 3, "{:?}", home.statuses());
}

/// A distill that panics is that session's failed try, as Python's `except Exception` makes it:
/// it is counted, the session stays queued, and the sessions behind it are still distilled.
#[test]
fn a_panic_in_one_distill_is_a_failed_try_and_the_others_go_on() {
    let home = Home::new();
    home.queue("s1", 1.0);
    home.queue("s2", 2.0);
    let out = home.run("s1=panic;s2=ok", None);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(home.statuses(), ["s1:failed", "s2:ok"]);
    assert!(home.has("s1.retry") && home.has("queue/s1.json"));
    assert!(home.has("s2.ts") && !home.has("queue/s2.json"));
}

/// A retry marker that is not UTF-8 does not end the tick: the count starts again, the session
/// stays queued, and the ones behind it go on.
#[test]
fn a_retry_marker_that_is_not_text_does_not_end_the_tick() {
    let home = Home::new();
    home.queue("s1", 1.0);
    home.queue("s2", 2.0);
    std::fs::write(home.marks().join("s1.retry"), [0xFF, 0xFE, b'\n', b'3']).unwrap();
    let out = home.run("s1=failed:no model;s2=ok", None);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(home.statuses(), ["s1:failed", "s2:ok"]);
    assert!(home.has("queue/s1.json") && home.has("s2.ts"));
    // The failure was counted, from one: the broken file is a marker again.
    let counted = std::fs::read_to_string(home.marks().join("s1.retry")).unwrap();
    assert!(counted.ends_with("\n1"), "{counted:?}");
}

/// A done marker an hour older than the item does not make the item done: only a time at or before
/// the marker's does. The later turn is distilled.
#[test]
fn an_item_queued_an_hour_after_the_done_marker_is_not_done() {
    let home = Home::new();
    home.queue("s1", 1_700_003_600.0);
    std::fs::write(home.marks().join("s1.ts"), "x").unwrap();
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    std::fs::File::options()
        .write(true)
        .open(home.marks().join("s1.ts"))
        .unwrap()
        .set_modified(at)
        .unwrap();
    let out = home.run("-=ok", None);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(home.statuses(), ["s1:ok"]);
}

/// A try that is put off (the model is not ready, the day is closed) is not a failed try: no
/// retry marker, the file stays, the done marker is not touched.
#[test]
fn a_deferred_try_leaves_no_retry_marker() {
    let home = Home::new();
    home.queue("s1", 1.0);
    let out = home.run("s1=deferred:later", None);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(home.statuses(), ["s1:deferred"]);
    assert!(home.has("queue/s1.json") && !home.has("s1.retry") && !home.has("s1.dead"));
}

/// A session that goes dead on this try, while the end hook has queued it again, keeps the new
/// file: only the item that was read is deleted.
#[test]
fn a_session_that_goes_dead_keeps_a_file_that_changed_meanwhile() {
    let home = Home::new();
    home.queue("s1", 1.0);
    std::fs::write(home.marks().join("s1.retry"), "1.0\n4").unwrap();
    let t = transcript(&home);
    let rule = format!("s1={}", t.display());
    let out = home.run_with("s1=failed:no model", &[("DRUDGE_TEST_REQUEUE", &rule)]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(home.statuses(), ["s1:dead"]);
    assert!(home.has("s1.dead"));
    let kept: Value =
        serde_json::from_slice(&std::fs::read(home.marks().join("queue/s1.json")).unwrap())
            .unwrap();
    assert!(
        kept["enqueued_at"].as_f64().unwrap() > 1_000_000.0,
        "{kept}"
    );
}

/// An item with no `enqueued_at` is set aside as `.bad` at once, and a second one of the same name
/// does not overwrite the first; the room of the tick goes to the sessions behind them.
#[test]
fn an_item_without_a_time_goes_aside_and_never_over_an_earlier_one() {
    let home = Home::new();
    home.queue("s1", 1.0);
    let dir = home.marks().join("queue");
    let no_time = json!({"session_id": "bad", "agent": "claude-code", "origin": "personal",
        "repo": "r", "text": "x"})
    .to_string();
    std::fs::write(dir.join("bad.json"), &no_time).unwrap();
    std::fs::write(dir.join("bad.json.bad"), "an earlier one").unwrap();
    let out = home.run("-=ok", None);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(!home.has("queue/bad.json"));
    assert_eq!(
        std::fs::read_to_string(dir.join("bad.json.bad")).unwrap(),
        "an earlier one"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("bad.json.bad.1")).unwrap(),
        no_time
    );
    assert_eq!(home.statuses(), ["s1:ok"]);
}
