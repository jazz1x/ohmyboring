//! What C-PORT-S8-3 left open, closed in C-PORT-S8-2b B5: a transcript whose last line stops inside a
//! character, and a Codex home that is a broken link. Neither has a Python twin that says the
//! right thing (Python dies on the half character, and reads a broken link as "no Codex"), so these
//! scenes run the Rust program alone and pin what it leaves behind.
//!
//! A cut last line costs a session nothing: no retry marker, no count, no done marker lost. An end
//! hook has one chance, so it drops the fragment and goes on; a scanner that sees the file written
//! to within the stable age leaves it alone this time and writes nothing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use serde_json::json;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

fn home() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// A door that says it can write, for the collector's first question; anything else on the machine
/// is the closed port. Answers every request with the same small JSON and closes.
fn healthy_door() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = r#"{"status":"ok","db_healthy":true}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

fn drudge(home: &Path, args: &[&str], stdin: &str) -> Ran {
    drudge_at(home, args, stdin, "http://127.0.0.1:9")
}

fn drudge_at(home: &Path, args: &[&str], stdin: &str, door: &str) -> Ran {
    let mut child = Command::new(env!("CARGO_BIN_EXE_drudge"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("TZ", "Asia/Seoul")
        .env("COLLECT_LIMIT", "5")
        // A port nothing listens on, unless a scene hands in a door of its own: the real door,
        // engine and model are never in reach.
        .env("BORING_DOOR_URL", door)
        .env("BORING_EVENT_LOG", home.join("events.ndjson"))
        .env("BORING_EVENT_SINK", "spool")
        .env("BORING_EVENT_SINK_URL", "http://127.0.0.1:9/events")
        .env("BORING_DISTILL_BASE_URL", "http://127.0.0.1:9/v1")
        .env("BORING_LLM_BASE_URL", "http://127.0.0.1:9/v1")
        .env("BORING_CONFIG", home.join("none.json"))
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    Ran {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn marks(home: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(home.join(".cache/boring-distill"))
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn queued(home: &Path, sid: &str) -> bool {
    home.join(format!(".cache/boring-distill/queue/{sid}.json"))
        .exists()
}

fn ko(n: usize) -> String {
    "가나다라마바사아자차카타파하"
        .chars()
        .cycle()
        .take(n)
        .collect()
}

/// A line that ends inside the three bytes of 나: what a write cut off in the middle leaves.
fn half_a_character() -> Vec<u8> {
    let whole = "나".as_bytes();
    whole[..2].to_vec()
}

fn claude_rows(chars: usize) -> String {
    let row = |role: &str, text: &str, at: &str| {
        json!({"type": role, "timestamp": at, "cwd": "",
               "message": {"role": role, "content": text}})
        .to_string()
            + "\n"
    };
    row(
        "user",
        &format!("요청 {}", ko(chars)),
        "2026-12-01T10:00:00Z",
    ) + &row(
        "assistant",
        &format!("답 {}", ko(chars)),
        "2026-12-01T10:00:30Z",
    )
}

fn codex_rows(chars: usize) -> String {
    let row = |role: &str, kind: &str, text: &str, at: &str| {
        json!({"type": "response_item", "timestamp": at,
               "payload": {"type": "message", "role": role,
                           "content": [{"type": kind, "text": text}]}})
        .to_string()
            + "\n"
    };
    row(
        "user",
        "input_text",
        &format!("요청 {}", ko(chars)),
        "2026-12-01T10:00:00Z",
    ) + &row(
        "assistant",
        "output_text",
        &format!("답 {}", ko(chars)),
        "2026-12-01T10:00:30Z",
    )
}

/// `rows`, then a last line that stops inside a character (no line end after it).
fn with_torn_tail(rows: &str) -> Vec<u8> {
    let mut bytes = rows.as_bytes().to_vec();
    bytes.extend_from_slice(
        r#"{"type": "user", "message": {"role": "user", "content": "다"#.as_bytes(),
    );
    bytes.extend_from_slice(&half_a_character());
    bytes
}

fn hook(home: &Path, which: &str, path: &Path, sid: &str) -> Ran {
    let stdin = json!({"transcript_path": path, "cwd": "", "session_id": sid,
                       "hook_event_name": "SessionEnd"})
    .to_string();
    drudge(home, &["hook", which], &stdin)
}

fn write(home: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = home.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    path
}

fn aged(path: &Path, secs: u64) {
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn no_retry_marker(home: &Path, sid: &str) {
    let names = marks(home);
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with(sid) && (n.ends_with(".retry") || n.ends_with(".dead"))),
        "a cut line spent a try: {names:?}"
    );
}

/// An end hook has one chance: it drops the cut fragment, counts it as an unreadable line, queues
/// what is whole, and spends no try. Run five times, it still has none to spend.
#[test]
fn a_claude_end_hook_drops_only_the_cut_fragment_and_costs_no_try() {
    let tmp = home();
    let path = write(tmp.path(), "t.jsonl", &with_torn_tail(&claude_rows(400)));
    for round in 0..5 {
        let ran = hook(tmp.path(), "distill", &path, "s1");
        assert_eq!(ran.code, 0, "round {round}: {}", ran.stderr);
        assert!(queued(tmp.path(), "s1"), "round {round}: {}", ran.stderr);
        assert!(
            ran.stderr.contains("skipped 1 unreadable"),
            "the fragment is counted: {}",
            ran.stderr
        );
        no_retry_marker(tmp.path(), "s1");
    }
}

/// The same for Codex.
#[test]
fn a_codex_end_hook_drops_only_the_cut_fragment_and_costs_no_try() {
    let tmp = home();
    let mut bytes = codex_rows(400).into_bytes();
    bytes.extend_from_slice(r#"{"type": "response_item", "payload": {"text": "다"#.as_bytes());
    bytes.extend_from_slice(&half_a_character());
    let path = write(tmp.path(), ".codex/sessions/c.jsonl", &bytes);
    for round in 0..5 {
        let ran = hook(tmp.path(), "codex-distill", &path, "c1");
        assert_eq!(ran.code, 0, "round {round}: {}", ran.stderr);
        assert!(queued(tmp.path(), "codex-c1"), "{}", ran.stderr);
        assert!(
            ran.stderr.contains("skipped 1 unreadable"),
            "{}",
            ran.stderr
        );
        no_retry_marker(tmp.path(), "codex-c1");
    }
}

/// A cut in the middle of the file is one unreadable line, as before: counted, and the rest is read.
#[test]
fn a_cut_line_in_the_middle_is_still_counted_and_stepped_over() {
    let tmp = home();
    let mut bytes = claude_rows(400).into_bytes();
    bytes.extend_from_slice(
        r#"{"type": "user", "message": {"role": "user", "content": "다"#.as_bytes(),
    );
    bytes.extend_from_slice(&half_a_character());
    bytes.extend_from_slice(b"\n");
    bytes.extend_from_slice(claude_rows(10).as_bytes());
    let path = write(tmp.path(), "t.jsonl", &bytes);
    let ran = hook(tmp.path(), "distill", &path, "s1");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(queued(tmp.path(), "s1"), "{}", ran.stderr);
    assert!(
        ran.stderr.contains("skipped 1 unreadable"),
        "{}",
        ran.stderr
    );
    no_retry_marker(tmp.path(), "s1");
}

/// The Claude collector with a cut last line: written to a moment ago, it is a session still being
/// written and is left alone without a trace; older than the stable age, the cut is final and only
/// the fragment goes. In neither case is a try spent or a done marker touched.
#[test]
fn the_claude_collector_waits_for_a_file_being_written_and_never_spends_a_try() {
    let door = healthy_door();
    let tmp = home();
    let fresh = write(
        tmp.path(),
        ".claude/projects/-a/fresh.jsonl",
        &with_torn_tail(&claude_rows(4000)),
    );
    aged(&fresh, 5);
    let old = write(
        tmp.path(),
        ".claude/projects/-a/old.jsonl",
        &with_torn_tail(&claude_rows(4000)),
    );
    aged(&old, 7200);
    // A session already done keeps its marker whatever the scan finds in the other files.
    let done = write(
        tmp.path(),
        ".cache/boring-distill/finished.ts",
        b"1700000000.0",
    );
    let ran = drudge_at(tmp.path(), &["collect", "claude"], "", &door);
    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert!(
        !queued(tmp.path(), "fresh"),
        "a file being written was queued: {} {}",
        ran.stdout,
        ran.stderr
    );
    assert!(ran.stdout.contains("waiting"), "{}", ran.stdout);
    assert!(queued(tmp.path(), "old"), "{} {}", ran.stdout, ran.stderr);
    assert!(
        ran.stderr.contains("skipped 1 unreadable"),
        "{}",
        ran.stderr
    );
    no_retry_marker(tmp.path(), "fresh");
    no_retry_marker(tmp.path(), "old");
    assert!(done.exists());
    assert!(!marks(tmp.path()).iter().any(|n| n.starts_with("fresh")));
}

/// `~/.codex` is a link to nowhere: Codex is there and cannot be read, which is red under
/// `--strict`; no `~/.codex` at all is a machine without Codex, which stays green.
#[test]
fn a_broken_codex_link_is_red_and_an_absent_codex_is_not_applicable() {
    let tmp = home();
    std::os::unix::fs::symlink(tmp.path().join("gone"), tmp.path().join(".codex")).unwrap();
    let ran = drudge(
        tmp.path(),
        &["collect", "codex", "--status", "--strict"],
        "",
    );
    assert_eq!(ran.code, 1, "{} {}", ran.stdout, ran.stderr);
    assert!(
        !ran.stdout.contains("not_applicable"),
        "a broken link read as no Codex: {}",
        ran.stdout
    );

    let bare = home();
    let ran = drudge(
        bare.path(),
        &["collect", "codex", "--status", "--strict"],
        "",
    );
    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert!(ran.stdout.contains("not_applicable"), "{}", ran.stdout);
}
