//! `drudge hook hermes-card`: what the shell hook does with one hermes `gateway_platform_event`.
//!
//! The hook is waited on until its stdout and stderr pipes are closed everywhere — a press that
//! kept them would hold the call until it ended. The fake Slack here sits on the press's one
//! request for seven seconds, so a hook that returns long before that has handed the press pipes
//! of its own. The same run times the press: the moment `views.open` reaches Slack, which must be
//! inside Slack's three seconds for a trigger_id.
//!
//! "Returns fast" is measured against the same binary's bare start: a payload that is not ours is
//! the floor (exec, read stdin, parse, exit). Under `cargo test` a process start on this machine
//! costs about a second that a direct run does not (the hook's own work is milliseconds), so a
//! fixed one-second ceiling would measure the launcher, not the hook.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const OWNER: &str = "U_HOOK_OWNER";
/// What handing a press off may cost beyond the hook's bare start.
const HAND_OFF: Duration = Duration::from_millis(500);

fn stdin(user: &str, platform: &str, action: &str) -> String {
    // the press judges the card's age by the real clock: the card was posted a minute ago
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 60;
    json!({
        "hook_event_name": "gateway_platform_event",
        "tool_name": null, "tool_input": null, "session_id": "s-1", "cwd": "/", "profile": "default",
        "extra": {"platform": platform, "event_type": "block_action", "payload": {
            "action_id": action, "block_id": "b", "user_id": user, "team_id": "T1",
            "channel_id": "C1", "message_ts": format!("{ts}.000100"), "trigger_id": "trig.1",
            "message_blocks": []}}
    })
    .to_string()
}

/// Run the hook on `input`; the time is until it has exited and its pipes are closed.
fn hook(state: &Path, slack: &str, input: &str) -> (std::process::Output, Duration) {
    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_drudge"))
        .args(["hook", "hermes-card"])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", state)
        .env("BORING_PRESS_STATE_DIR", state)
        .env("BORING_SLACK_API_URL", slack)
        .env("BORING_DOOR_URL", "http://127.0.0.1:9")
        .env("SLACK_BOT_TOKEN", "xoxb-hook-fake-token-0000")
        .env("SECRETARY_OWNER_ID", OWNER)
        .env("BORING_EVENT_LOG", state.join("events.ndjson"))
        .env("BORING_CONFIG", state.join("none.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cannot start the hook");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (out, started.elapsed())
}

/// A Slack that answers every request after `delay`, reporting when the first one arrived.
fn slow_slack(delay: Duration) -> (String, mpsc::Receiver<(Instant, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(![7700, 7710, 11434].contains(&addr.port()));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 65536];
                let n = stream.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let line = head.lines().next().unwrap_or("").to_owned();
                let _ = tx.send((Instant::now(), line));
                std::thread::sleep(delay);
                let body = json!({"ok": true}).to_string();
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            });
        }
    });
    (format!("http://{addr}/slack"), rx)
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("hermes-card-hook-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_card_press_is_handed_off_at_once_and_the_press_opens_the_modal_inside_slacks_three() {
    let state = scratch("press");
    let (slack, rx) = slow_slack(Duration::from_secs(7));
    // the floor: the same binary on a payload that is not ours
    let (_, floor) = hook(&state, &slack, &stdin("U_OTHER", "slack", "card:3:comment"));
    let started = Instant::now();
    let (out, took) = hook(&state, &slack, &stdin(OWNER, "slack", "card:3:comment"));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "a hook prints nothing hermes could read as a decision"
    );
    assert!(
        took < floor + HAND_OFF,
        "the hook held hermes for {took:?} against a bare start of {floor:?}: it must hand the press off and leave"
    );
    assert!(
        took < Duration::from_secs(5),
        "the hook waited for the press ({took:?}, Slack answers after seven seconds)"
    );
    let (arrived, line) = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("views.open never reached Slack");
    let to_views_open = arrived.duration_since(started);
    assert!(
        line.contains("/slack/views.open"),
        "the press's first request was {line}"
    );
    assert!(
        to_views_open < floor + Duration::from_secs(3),
        "views.open reached Slack after {to_views_open:?}, past the trigger_id's three seconds (bare start {floor:?})"
    );
    eprintln!(
        "bare start {floor:?}; hook returned in {took:?}; views.open reached Slack {to_views_open:?} after the hook started"
    );
    // the event file is the press's alone: gone once read, and the directory was private
    std::thread::sleep(Duration::from_millis(500));
    let events = state.join("events");
    assert_eq!(
        std::fs::metadata(&events).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::read_dir(&events).unwrap().count(),
        0,
        "the event file was not removed"
    );
    let _ = std::fs::remove_dir_all(&state);
}

#[test]
fn what_is_not_the_owners_card_press_starts_nothing_and_asks_nobody() {
    let cases: [(&str, String); 4] = [
        ("someone else", stdin("U_OTHER", "slack", "card:1:do")),
        ("another platform", stdin(OWNER, "telegram", "card:1:do")),
        (
            "a button that is not a card's",
            stdin(OWNER, "slack", "other:1:do"),
        ),
        ("not JSON", "this is not json".to_owned()),
    ];
    for (name, input) in cases {
        let state = scratch("skip");
        let (slack, rx) = slow_slack(Duration::ZERO);
        let (out, _) = hook(&state, &slack, &input);
        assert_eq!(out.status.code(), Some(0), "{name}");
        assert!(
            !state.join("events").exists(),
            "{name}: an event file was written for a press that is not ours"
        );
        assert!(
            rx.recv_timeout(Duration::from_millis(700)).is_err(),
            "{name}: a request reached Slack"
        );
        let _ = std::fs::remove_dir_all(&state);
    }
}

/// The `card_press_failed` lines a hook left in the scratch spool (the door is not listening).
fn failures(state: &Path) -> Vec<String> {
    std::fs::read_to_string(state.join("events.ndjson"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("card_press_failed"))
        .map(str::to_owned)
        .collect()
}

/// The plugin registers nothing without `SECRETARY_OWNER_ID`: no press is trustworthy without an
/// owner check. The hook says so on stderr, hands nothing off, leaves one 사건, and exits 1 so
/// hermes logs a WARNING.
#[test]
fn without_an_owner_id_no_press_is_handed_off() {
    let state = scratch("noowner");
    let (slack, rx) = slow_slack(Duration::ZERO);
    let mut child = Command::new(env!("CARGO_BIN_EXE_drudge"))
        .args(["hook", "hermes-card"])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &state)
        .env("BORING_PRESS_STATE_DIR", &state)
        .env("BORING_EVENT_LOG", state.join("events.ndjson"))
        .env("BORING_DOOR_URL", "http://127.0.0.1:9")
        .env("BORING_SLACK_API_URL", &slack)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin(OWNER, "slack", "card:1:do").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("SECRETARY_OWNER_ID"));
    assert!(!state.join("events").exists());
    assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
    let lines = failures(&state);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("hook_owner_unset"), "{}", lines[0]);
    assert!(lines[0].contains("\"idx\": 1"), "{}", lines[0]);
    let _ = std::fs::remove_dir_all(&state);
}

/// A hook that cannot write the event file or start the press is a failure, not a quiet exit:
/// exit 1, one line on stderr, one 사건 naming the stage.
#[test]
fn a_hook_that_cannot_hand_off_exits_one_and_leaves_an_event() {
    for (stage, blocker) in [("hook_write", "events"), ("hook_spawn", "press.log")] {
        let state = scratch(stage);
        std::fs::create_dir_all(&state).unwrap();
        if blocker == "events" {
            // a file where the events folder should be
            std::fs::write(state.join("events"), "in the way").unwrap();
        } else {
            // a folder where the log file should be
            std::fs::create_dir_all(state.join("press.log")).unwrap();
        }
        let (slack, rx) = slow_slack(Duration::ZERO);
        let (out, _) = hook(&state, &slack, &stdin(OWNER, "slack", "card:1:do"));
        assert_eq!(out.status.code(), Some(1), "{stage}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("[boring-card hook] cannot"),
            "{stage}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let lines = failures(&state);
        assert_eq!(lines.len(), 1, "{stage}: {lines:?}");
        assert!(lines[0].contains(stage), "{}", lines[0]);
        assert!(
            rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "{stage}: a press ran"
        );
        if stage == "hook_spawn" {
            let left = std::fs::read_dir(state.join("events")).map_or(0, Iterator::count);
            assert_eq!(left, 0, "{stage}: the event file was left behind");
        }
        let _ = std::fs::remove_dir_all(&state);
    }
}

#[test]
fn another_modals_submission_is_not_ours() {
    let state = scratch("view");
    let (slack, rx) = slow_slack(Duration::ZERO);
    let other = json!({"extra": {"platform": "slack", "event_type": "view_submission", "payload": {
        "callback_id": "someone-elses-modal", "user_id": OWNER}}})
    .to_string();
    let (out, _) = hook(&state, &slack, &other);
    assert_eq!(out.status.code(), Some(0));
    assert!(!state.join("events").exists());
    assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
    let _ = std::fs::remove_dir_all(&state);
}
