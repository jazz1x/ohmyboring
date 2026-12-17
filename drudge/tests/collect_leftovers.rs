//! What C-PORT-S8-3 left open, closed in C-PORT-S8-2b B5: a transcript whose last line stops inside a
//! character, and a Codex home that is a broken link. Neither has a Python twin that says the
//! right thing (Python dies on the half character, and reads a broken link as "no Codex"), so these
//! scenes run the Rust program alone and pin what it leaves behind.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use serde_json::json;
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

fn drudge(home: &Path, args: &[&str], stdin: &str) -> Ran {
    let mut child = Command::new(env!("CARGO_BIN_EXE_drudge"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("TZ", "Asia/Seoul")
        // A port nothing listens on: the write door is closed, the event goes to the spool.
        .env("BORING_DOOR_URL", "http://127.0.0.1:9")
        .env("BORING_EVENT_LOG", home.join("events.ndjson"))
        .env("BORING_EVENT_SINK", "spool")
        .env("BORING_CONFIG", home.join("none.json"))
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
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

fn retry_attempts(home: &Path, sid: &str) -> Option<i64> {
    let text =
        std::fs::read_to_string(home.join(format!(".cache/boring-distill/{sid}.retry"))).ok()?;
    text.lines().nth(1)?.parse().ok()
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

/// A claude session still being written: the hook reads what is whole, queues nothing, writes no
/// done marker, and says it will read again. The control: the same file with its last line whole.
#[test]
fn a_claude_session_cut_inside_a_character_is_read_again_and_not_queued() {
    let tmp = home();
    let path = write(tmp.path(), "t.jsonl", &with_torn_tail(&claude_rows(400)));
    let ran = hook(tmp.path(), "distill", &path, "s1");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(
        !queued(tmp.path(), "s1"),
        "queued from a half read: {}",
        ran.stderr
    );
    assert_eq!(retry_attempts(tmp.path(), "s1"), Some(1), "{}", ran.stderr);
    assert!(ran.stderr.contains("read again"), "{}", ran.stderr);

    let whole = write(tmp.path(), "w.jsonl", claude_rows(400).as_bytes());
    let ran = hook(tmp.path(), "distill", &whole, "s2");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(queued(tmp.path(), "s2"), "{}", ran.stderr);
}

/// The lost case: the half read is under 500 characters, so the hook used to call the session too
/// short, write its done marker, and never look at it again.
#[test]
fn a_short_read_of_a_session_still_being_written_is_not_done() {
    let tmp = home();
    let path = write(tmp.path(), "t.jsonl", &with_torn_tail(&claude_rows(100)));
    let ran = hook(tmp.path(), "distill", &path, "s1");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(
        !marks(tmp.path()).contains(&"s1.ts".to_owned()),
        "done after a half read: {:?} {}",
        marks(tmp.path()),
        ran.stderr
    );
    assert_eq!(retry_attempts(tmp.path(), "s1"), Some(1));
}

/// A tail that stays cut is not read again for ever: four deferrals later the next read takes the
/// tail as final, counts the line as unreadable, and goes on as it always did.
#[test]
fn a_tail_that_stays_cut_is_taken_as_final_on_the_fifth_read() {
    let tmp = home();
    let path = write(tmp.path(), "t.jsonl", &with_torn_tail(&claude_rows(400)));
    for _ in 0..4 {
        hook(tmp.path(), "distill", &path, "s1");
    }
    assert_eq!(retry_attempts(tmp.path(), "s1"), Some(4));
    assert!(!queued(tmp.path(), "s1"));
    let ran = hook(tmp.path(), "distill", &path, "s1");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(queued(tmp.path(), "s1"), "{}", ran.stderr);
    assert!(
        ran.stderr.contains("skipped 1 unreadable"),
        "the cut line is counted: {}",
        ran.stderr
    );
}

/// A launcher that asked for no markers (`--now`) gets the deferral and no marker.
#[test]
fn a_run_that_writes_no_markers_defers_without_one() {
    let tmp = home();
    let path = write(tmp.path(), "t.jsonl", &with_torn_tail(&claude_rows(400)));
    let stdin = json!({"transcript_path": path, "cwd": "", "session_id": "s1",
                       "hook_event_name": "SessionEnd"})
    .to_string();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_drudge"));
    cmd.args(["hook", "distill"])
        .env_clear()
        .env("HOME", tmp.path())
        .env("BORING_DOOR_URL", "http://127.0.0.1:9")
        .env("BORING_EVENT_LOG", tmp.path().join("events.ndjson"))
        .env("BORING_EVENT_SINK", "spool")
        .env("BORING_CONFIG", tmp.path().join("none.json"))
        .env("BORING_DISTILL_NO_MARK", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(!queued(tmp.path(), "s1"));
    assert_eq!(marks(tmp.path()), Vec::<String>::new());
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
    assert_eq!(retry_attempts(tmp.path(), "s1"), None);
}

#[test]
fn a_codex_session_cut_inside_a_character_is_read_again_and_not_queued() {
    let tmp = home();
    let mut bytes = codex_rows(100).into_bytes();
    bytes.extend_from_slice(r#"{"type": "response_item", "payload": {"text": "다"#.as_bytes());
    bytes.extend_from_slice(&half_a_character());
    let path = write(tmp.path(), ".codex/sessions/c.jsonl", &bytes);
    let ran = hook(tmp.path(), "codex-distill", &path, "c1");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(
        !marks(tmp.path()).contains(&"codex-c1.ts".to_owned()),
        "{:?}",
        marks(tmp.path())
    );
    assert!(!queued(tmp.path(), "codex-c1"));
    assert_eq!(
        retry_attempts(tmp.path(), "codex-c1"),
        Some(1),
        "{}",
        ran.stderr
    );

    // The control: whole, and long enough, it is queued.
    let whole = write(
        tmp.path(),
        ".codex/sessions/w.jsonl",
        codex_rows(400).as_bytes(),
    );
    let ran = hook(tmp.path(), "codex-distill", &whole, "c2");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(queued(tmp.path(), "codex-c2"), "{}", ran.stderr);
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
