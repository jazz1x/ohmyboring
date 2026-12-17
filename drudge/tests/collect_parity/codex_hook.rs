//! `drudge hook codex-distill` against `agents/codex/distill-session.py` (C-PORT-S8-3 E2).
//!
//! The scenes cover `test_codex.py`'s hook half (short and large-raw short reads, the success path,
//! the clamp with and without a payload override, the substantive-assistant rule) and then the
//! rest of the hook's branches: the throttle, the retry counter and its dead letter, the queue's
//! dead-session rule, the stdin shapes, repo and origin from git, the events.

use super::{Prog, Scene, aged, check, file, scene};
use serde_json::{Value, json};

pub fn ko(n: usize) -> String {
    "가나다라마바사아자차카타파하"
        .chars()
        .cycle()
        .take(n)
        .collect()
}

pub fn turn(role: &str, text: &str, stamp: &str) -> String {
    let kind = if role == "user" {
        "input_text"
    } else {
        "output_text"
    };
    json!({"type": "response_item", "timestamp": stamp,
           "payload": {"type": "message", "role": role, "content": [{"type": kind, "text": text}]}})
    .to_string()
}

pub fn meta(cwd: &str) -> String {
    json!({"type": "session_meta", "timestamp": "2026-12-01T10:00:00Z", "payload": {"cwd": cwd}})
        .to_string()
}

/// Three turns, long enough to queue (about 2,100 characters).
pub fn long_rows() -> Vec<String> {
    vec![
        turn(
            "user",
            &format!("처음 요청 {}", ko(700)),
            "2026-12-01T10:00:00Z",
        ),
        turn(
            "assistant",
            &format!("처음 답 {}", ko(700)),
            "2026-12-01T10:00:30Z",
        ),
        turn(
            "user",
            &format!("두번째 요청 {}", ko(700)),
            "2026-12-01T10:01:00Z",
        ),
    ]
}

/// Forty turns of about 500 characters each, the head and the tail of which the clamp keeps.
pub fn very_long_rows() -> Vec<String> {
    (0..40)
        .map(|i| {
            turn(
                if i % 2 == 0 { "user" } else { "assistant" },
                &format!("번호 {i} {}", ko(480)),
                "2026-12-01T10:00:00Z",
            )
        })
        .collect()
}

pub fn text_of(rows: &[String]) -> String {
    rows.join("\n") + "\n"
}

/// The hook's stdin: the three things the Codex collector sends, and what a test adds.
pub fn payload(sid: &str, event: &str, extra: &Value) -> String {
    let mut data = json!({"session_id": sid, "hook_event_name": event,
                          "transcript_path": "$HOME/t.jsonl", "cwd": "$CWD"});
    if let Some(more) = extra.as_object() {
        for (k, v) in more {
            data[k] = v.clone();
        }
    }
    data.to_string()
}

fn hook(name: &'static str, rows: &[String]) -> Scene {
    scene(name, Prog::CodexHook)
        .stdin(&payload("s1", "SessionEnd", &json!({})))
        .file(file("t.jsonl", &text_of(rows)))
}

const MARKS: &str = ".cache/boring-distill";

fn marker(suffix: &str, body: &str, ago: f64) -> super::File {
    aged(&format!("{MARKS}/codex-s1.{suffix}"), body, ago)
}

/// `rows` and one more row of `kind` whose payload is `payload`.
#[allow(clippy::needless_pass_by_value)]
fn odd_row(rows: &[String], kind: &str, payload: Value) -> Vec<String> {
    // First: the check that looks for a real answer stops at the first one it finds, so a row
    // after the answer is never looked at.
    let mut out = rows.to_vec();
    out.insert(0, json!({"type": kind, "payload": payload}).to_string());
    out
}

fn one_user_turn(chars: usize) -> Vec<String> {
    // "[user] " is seven characters of the extracted text.
    vec![turn("user", &ko(chars - 7), "2026-12-01T10:00:00Z")]
}

fn scenes() -> Vec<Scene> {
    let large = json!({"raw_bytes": 30000, "min_raw_bytes_for_retry": 20480});
    let answered = vec![
        turn("user", "고쳐줘", "2026-12-01T10:00:00Z"),
        turn("assistant", &ko(300), "2026-12-01T10:00:30Z"),
    ];
    let extracted = |rows: &[String]| {
        // What the extractor yields for `rows`, counted the way the hook counts it.
        rows.iter()
            .map(|r| {
                let v: Value = serde_json::from_str(r).unwrap();
                let p = &v["payload"];
                format!(
                    "[{}] {}",
                    p["role"].as_str().unwrap(),
                    p["content"][0]["text"].as_str().unwrap()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
            .chars()
            .count()
    };
    let very_long = very_long_rows();
    let source_len = extracted(&very_long);
    vec![
        hook("session_end_long", &long_rows()),
        hook("stop_event_long", &long_rows()).stdin(&payload("s1", "Stop", &json!({}))),
        hook("collector_shaped_payload", &long_rows()).stdin(&payload(
            "s1",
            "SessionEnd",
            &json!({"raw_bytes": 9000, "min_raw_bytes_for_retry": 20480, "distill_clamp": 12000}),
        )),
        hook("throttle_inside", &long_rows())
            .stdin(&payload("s1", "Stop", &json!({})))
            .file(marker("ts", "1.0", 60.0)),
        hook("throttle_outside", &long_rows())
            .stdin(&payload("s1", "Stop", &json!({})))
            .file(marker("ts", "1.0", 3600.0)),
        hook("session_end_ignores_throttle", &long_rows()).file(marker("ts", "1.0", 60.0)),
        hook("throttle_env_one_minute", &long_rows())
            .stdin(&payload("s1", "Stop", &json!({})))
            .env("DISTILL_THROTTLE_MIN", "1")
            .file(marker("ts", "1.0", 90.0)),
        hook("clamp_default_12000", &very_long),
        hook("clamp_env_3000", &very_long).env("CODEX_DISTILL_CLAMP", "3000"),
        hook("clamp_ingest_env_2500", &very_long).env("INGEST_CLAMP", "2500"),
        hook("clamp_codex_env_beats_ingest", &very_long)
            .env("CODEX_DISTILL_CLAMP", "3000")
            .env("INGEST_CLAMP", "2500"),
        hook("clamp_payload_beats_env", &very_long)
            .env("CODEX_DISTILL_CLAMP", "3000")
            .stdin(&payload("s1", "SessionEnd", &json!({"distill_clamp": 5000}))),
        hook("clamp_zero_in_payload_keeps_all", &very_long)
            .stdin(&payload("s1", "SessionEnd", &json!({"distill_clamp": 0}))),
        hook("clamp_negative_in_payload_keeps_all", &very_long)
            .stdin(&payload("s1", "SessionEnd", &json!({"distill_clamp": -5}))),
        hook("clamp_null_in_payload_uses_default", &very_long)
            .stdin(&payload("s1", "SessionEnd", &json!({"distill_clamp": null}))),
        hook("clamp_text_exactly_at_the_limit", &very_long)
            .stdin(&payload("s1", "SessionEnd", &json!({"distill_clamp": source_len}))),
        hook("clamp_text_one_over_the_limit", &very_long)
            .stdin(&payload("s1", "SessionEnd", &json!({"distill_clamp": source_len - 1}))),
        hook("clamp_tiny_limit_600", &very_long)
            .stdin(&payload("s1", "SessionEnd", &json!({"distill_clamp": 600}))),
        hook("clamp_limit_as_text", &very_long)
            .stdin(&payload("s1", "SessionEnd", &json!({"distill_clamp": "4000"}))),
        // A row of a type the hook does not read has a payload of any shape: Python looks at the
        // type first and never touches it (the first Rust port read the payload first and died).
        hook("odd_payload_string_on_unrelated_row", &odd_row(&answered, "world_state", json!("xxx")))
            .stdin(&payload("s1", "SessionEnd", &large)),
        hook("odd_payload_number_on_unrelated_row", &odd_row(&answered, "world_state", json!(7)))
            .stdin(&payload("s1", "SessionEnd", &large)),
        hook("odd_payload_null_on_unrelated_row", &odd_row(&answered, "world_state", Value::Null))
            .stdin(&payload("s1", "SessionEnd", &large)),
        hook("odd_payload_list_on_unrelated_row", &odd_row(&answered, "world_state", json!([1, "a"])))
            .stdin(&payload("s1", "SessionEnd", &large)),
        hook("odd_payload_bool_on_unrelated_row", &odd_row(&answered, "compacted", json!(true)))
            .stdin(&payload("s1", "SessionEnd", &large)),
        hook("odd_payload_string_on_turn_context", &odd_row(&answered, "turn_context", json!("xxx")))
            .stdin(&payload("s1", "SessionEnd", &large)),
        hook("odd_payload_missing_on_unrelated_row", &{
            let mut rows = answered.clone();
            rows.insert(0, json!({"type": "world_state"}).to_string());
            rows
        })
        .stdin(&payload("s1", "SessionEnd", &large)),
        hook("odd_row_without_a_type", &{
            let mut rows = answered.clone();
            rows.insert(0, json!({"payload": "xxx"}).to_string());
            rows
        })
        .stdin(&payload("s1", "SessionEnd", &large)),
        hook("short_marks_done", &one_user_turn(300)),
        hook("short_499_chars", &one_user_turn(499)),
        hook("exactly_500_chars", &one_user_turn(500)),
        hook("short_no_session_makes_no_marker", &one_user_turn(300))
            .stdin(&payload("", "SessionEnd", &json!({}))),
        hook("short_no_mark_env", &one_user_turn(300)).env("BORING_DISTILL_NO_MARK", "1"),
        hook("short_resolution_env_forensic", &one_user_turn(300))
            .env("BORING_DISTILL_RESOLUTION", "forensic"),
        hook("short_resolution_env_invalid", &one_user_turn(300))
            .env("BORING_DISTILL_RESOLUTION", "bogus"),
        hook("large_raw_short_retries", &answered)
            .stdin(&payload("s1", "SessionEnd", &large)),
        hook("retry_second_attempt", &answered)
            .stdin(&payload("s1", "SessionEnd", &large))
            .file(marker("retry", "5.0\n1", 100.0)),
        hook("retry_marker_from_before_counting", &answered)
            .stdin(&payload("s1", "SessionEnd", &large))
            .file(marker("retry", "5.0", 100.0)),
        hook("retry_fifth_attempt_is_dead_letter", &answered)
            .stdin(&payload("s1", "SessionEnd", &large))
            .file(marker("retry", "5.0\n4", 100.0))
            .file(marker("ts", "1.0", 100.0))
            .file(marker("pending", "1.0", 100.0)),
        hook("retry_limit_from_env", &answered)
            .stdin(&payload("s1", "SessionEnd", &large))
            .env("MARKER_RETRY_MAX_ATTEMPTS", "2")
            .file(marker("retry", "5.0\n1", 100.0)),
        hook("retry_limit_env_not_a_number", &answered)
            .stdin(&payload("s1", "SessionEnd", &large))
            .env("MARKER_RETRY_MAX_ATTEMPTS", "many")
            .file(marker("retry", "5.0\n4", 100.0)),
        hook("retry_limit_env_zero_is_one", &answered)
            .stdin(&payload("s1", "SessionEnd", &large))
            .env("MARKER_RETRY_MAX_ATTEMPTS", "0"),
        hook("retry_marker_count_unreadable", &answered)
            .stdin(&payload("s1", "SessionEnd", &large))
            .file(marker("retry", "5.0\nmany", 100.0)),
        hook("retry_no_mark_env", &answered)
            .stdin(&payload("s1", "SessionEnd", &large))
            .env("BORING_DISTILL_NO_MARK", "1"),
        hook("retry_without_a_session", &answered)
            .stdin(&payload("", "SessionEnd", &large)),
        hook(
            "large_raw_import_placeholder_is_done",
            &[
                turn("user", "가져옴", "2026-12-01T10:00:00Z"),
                turn("assistant", "<EXTERNAL SESSION IMPORTED>", "2026-12-01T10:00:30Z"),
            ],
        )
        .stdin(&payload("s1", "SessionEnd", &large)),
        hook(
            "large_raw_acknowledgement_is_done",
            &[
                turn("user", "해줘", "2026-12-01T10:00:00Z"),
                turn("assistant", "알겠습니다", "2026-12-01T10:00:30Z"),
            ],
        )
        .stdin(&payload("s1", "SessionEnd", &large)),
        hook("small_raw_short_is_done", &answered)
            .stdin(&payload("s1", "SessionEnd", &json!({"raw_bytes": 100, "min_raw_bytes_for_retry": 20480}))),
        hook("min_raw_alone_reads_the_file_size", &answered)
            .stdin(&payload("s1", "SessionEnd", &json!({"min_raw_bytes_for_retry": 10}))),
        hook("raw_alone_is_not_a_retry", &answered)
            .stdin(&payload("s1", "SessionEnd", &json!({"raw_bytes": 30000}))),
        hook("raw_and_min_as_text", &answered)
            .stdin(&payload("s1", "SessionEnd", &json!({"raw_bytes": "30000", "min_raw_bytes_for_retry": "20480"}))),
        hook("event_msg_agent_message_is_substantive", &[
            turn("user", "해줘", "2026-12-01T10:00:00Z"),
            json!({"type": "event_msg", "payload": {"type": "agent_message", "last_agent_message": ko(300)}}).to_string(),
        ])
        .stdin(&payload("s1", "SessionEnd", &large)),
        hook("event_msg_message_field_counts", &[
            turn("user", "해줘", "2026-12-01T10:00:00Z"),
            json!({"type": "event_msg", "payload": {"type": "agent_message", "message": ko(300)}}).to_string(),
        ])
        .stdin(&payload("s1", "SessionEnd", &large)),
        hook("assistant_content_as_string", &[
            turn("user", "해줘", "2026-12-01T10:00:00Z"),
            json!({"type": "response_item", "payload": {"role": "assistant", "content": ko(300)}}).to_string(),
        ])
        .stdin(&payload("s1", "SessionEnd", &large)),
        hook("acknowledgements_add_up", &[
            turn("user", "해줘", "2026-12-01T10:00:00Z"),
            turn("assistant", &ko(120), "2026-12-01T10:00:30Z"),
            turn("assistant", &ko(120), "2026-12-01T10:00:31Z"),
        ])
        .stdin(&payload("s1", "SessionEnd", &large)),
        hook("no_session_id_long", &long_rows()).stdin(&payload("", "SessionEnd", &json!({}))),
        hook("session_id_with_odd_characters", &long_rows())
            .stdin(&payload("a/b c", "SessionEnd", &json!({}))),
        hook("session_id_as_number", &long_rows())
            .stdin(&payload("7", "SessionEnd", &json!({})).replace("\"7\"", "7")),
        hook("dead_session_without_tail_is_not_queued", &long_rows())
            .file(marker("dead", "9.0\n5\nboom", 100.0)),
        hook("queued_item_is_replaced", &long_rows()).file(aged(
            &format!("{MARKS}/queue/codex-s1.json"),
            r#"{"session_id": "codex-s1", "agent": "codex", "origin": "personal", "repo": "", "text": "old", "enqueued_at": 1.0, "since": null, "until": null}"#,
            100.0,
        )),
        hook("pending_and_done_markers_are_cleared", &long_rows())
            .file(marker("ts", "1.0", 100.0))
            .file(marker("retry", "5.0\n2", 100.0)),
        hook("company_repo_from_git_remote", &long_rows()).remote("git@github.com:acme/tool.git"),
        hook("personal_repo_from_git_remote", &long_rows()).remote("git@github.com:me/notes.git"),
        hook("cwd_is_empty", &long_rows())
            .stdin(&payload("s1", "SessionEnd", &json!({"cwd": ""}))),
        hook("tool_calls_and_event_messages", &{
            let mut rows = long_rows();
            rows.insert(
                1,
                json!({"type": "response_item", "payload": {"type": "function_call", "name": "exec_command",
                       "arguments": json!({"cmd": "cargo test"}).to_string()}})
                .to_string(),
            );
            rows.push(
                json!({"type": "event_msg", "payload": {"type": "user_message",
                       "text_elements": [{"type": "text", "text": " 한 번 더 "}]}})
                .to_string(),
            );
            rows.push(
                json!({"type": "event_msg", "payload": {"type": "agent_message",
                       "last_agent_message": " 끝 "}})
                .to_string(),
            );
            rows
        }),
        hook("session_meta_row_is_not_text", &{
            let mut rows = vec![meta("/work/repo")];
            rows.extend(long_rows());
            rows
        }),
        hook("rows_without_stamps", &[
            json!({"type": "response_item", "payload": {"role": "user", "content": ko(700)}}).to_string(),
            json!({"type": "response_item", "payload": {"role": "assistant", "content": ko(700)}}).to_string(),
        ]),
        hook("torn_last_line_is_silent", &{
            let mut rows = long_rows();
            rows.push("{\"type\": \"response_item\", \"payl".to_owned());
            rows
        }),
        hook("door_down_events_go_to_the_spool", &long_rows()).dead_door(),
        hook("door_answers_500_for_events", &long_rows())
            .script(json!({"events": {"status": 500}})),
        hook("transcript_missing", &long_rows()).stdin(&payload("s1", "SessionEnd", &json!({"transcript_path": "$HOME/nope.jsonl"}))),
        hook("transcript_path_empty", &long_rows()).stdin(&payload("s1", "SessionEnd", &json!({"transcript_path": ""}))),
        hook("transcript_path_absent", &long_rows()).stdin(r#"{"session_id": "s1"}"#),
        hook("stdin_is_not_json", &long_rows()).stdin("not json"),
        hook("stdin_is_empty", &long_rows()).stdin(""),
        hook("stdin_is_a_list", &long_rows()).stdin("[1, 2]"),
        hook("tool_arg_env_not_a_number_dies_on_import", &long_rows())
            .env("CODEX_TOOL_ARG_CHARS", "wide"),
        hook("clamp_env_not_a_number_dies_on_import", &long_rows())
            .env("CODEX_DISTILL_CLAMP", "wide"),
        hook("throttle_env_not_a_number_dies_on_import", &long_rows())
            .env("DISTILL_THROTTLE_MIN", "soon"),
        hook("boring_json_is_broken_warns_per_load", &long_rows()).boring_json("{not json"),
        hook("boring_json_unknown_note_lang", &long_rows())
            .boring_json(r#"{"note_lang": "xx", "repos": []}"#),
    ]
}

/// A payload that is not an object on a row type the hook does read (`response_item`,
/// `event_msg`): both crash with exit 1. Python leaves no marker and is taken first again on every
/// run, so Rust marks the session for retry so it steps aside (and ends as a dead letter).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_payload_of_the_wrong_kind_on_a_read_row_crashes_and_marks_a_retry() {
    let (engine, door, dead) = super::fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let large = json!({"raw_bytes": 30000, "min_raw_bytes_for_retry": 20480});
    let answered = vec![
        turn("user", "고쳐줘", "2026-12-01T10:00:00Z"),
        turn("assistant", &ko(300), "2026-12-01T10:00:30Z"),
    ];
    for kind in ["response_item", "event_msg"] {
        let scene = hook(
            "wrong_kind_payload",
            &odd_row(&answered, kind, json!("xxx")),
        )
        .stdin(&payload("s1", "SessionEnd", &large));
        let (py, rs) = super::both(&scene, &engine, &door, &dead, work.path()).await;
        assert_eq!((py.code, rs.code), (1, 1), "{kind}: {:?}", rs.stderr);
        assert!(!py.files.contains_key("codex-s1.retry"), "{kind}");
        assert!(
            rs.files.contains_key("codex-s1.retry"),
            "{kind}: {:?}",
            rs.files
        );
        assert!(
            rs.stderr.contains("marked for retry"),
            "{kind}: {:?}",
            rs.stderr
        );
    }
}

/// The one place the hook says more than Python: a row it cannot read is left out and counted on
/// stderr (C-PORT-S8-1 W4), where Python skips it in silence. The queued text is the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreadable_lines_are_counted_in_rust() {
    let (engine, door, dead) = super::fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let mut only_garbage = long_rows();
    only_garbage.insert(1, "{not json".to_owned());
    let (py_one, rs_one) = super::both(
        &hook("garbage_line_python_skips", &only_garbage),
        &engine,
        &door,
        &dead,
        work.path(),
    )
    .await;
    assert_eq!(py_one.code, 0);
    assert!(!py_one.stderr.contains("unreadable"), "{:?}", py_one.stderr);
    assert!(
        rs_one.stderr.contains("skipped 1 unreadable"),
        "{:?}",
        rs_one.stderr
    );
    assert_eq!(
        super::masked_files(&py_one.files),
        super::masked_files(&rs_one.files)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_codex_hook_answers_like_the_python_hook() {
    let all = scenes();
    assert!(all.len() >= 60, "{} scenes", all.len());
    check(all).await;
}
