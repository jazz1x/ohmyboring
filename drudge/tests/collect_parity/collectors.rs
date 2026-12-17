//! `drudge collect codex` and `drudge collect claude` against the two Python collectors
//! (C-PORT-S8-3 E1): the walk (window, stable age, size, rollouts, subagents, markers), the batch,
//! the lock and what it looks like to the other implementation, the write door, the hook run in
//! the same process, the events, the settings and their errors.
//!
//! These cover the nine scenes of `agents/schedulers/test_collectors.py` and the collector half of
//! `agents/codex/test_codex.py`; the table is in the commit message.

use super::codex_hook::{ko, long_rows, meta, turn};
use super::{File, Prog, Scene, aged, check, file, scene, t0};
use serde_json::{Value, json};

const MARKS: &str = ".cache/boring-distill";
const SESSIONS: &str = ".codex/sessions/2026/12/01";

fn codex(name: &'static str) -> Scene {
    // 1 KB is the size floor instead of the real 20 KB so the made-up sessions can be small.
    scene(name, Prog::CodexCollect).env("COLLECT_MIN_KB", "1")
}

fn claude(name: &'static str) -> Scene {
    scene(name, Prog::ClaudeCollect).env("COLLECT_MIN_KB", "1")
}

fn body(rows: &[String]) -> String {
    rows.join("\n") + "\n"
}

/// A Codex session `ago` seconds old: a `session_meta` row, then the rows.
fn session(sid: &str, ago: f64, rows: &[String]) -> File {
    let mut all = vec![meta("$CWD")];
    all.extend_from_slice(rows);
    aged(&format!("{SESSIONS}/{sid}.jsonl"), &body(&all), ago)
}

fn long_session(sid: &str, ago: f64) -> File {
    session(sid, ago, &long_rows())
}

/// A session that is big in bytes and short in words: tool output the reader drops, and one
/// answer of 300 characters, so the hook retries it.
fn padded_session(sid: &str, ago: f64, answer: &str) -> File {
    let mut rows = vec![turn("user", "고쳐줘", "2026-12-01T10:00:00Z")];
    for _ in 0..4 {
        rows.push(
            json!({"type": "response_item",
                   "payload": {"type": "function_call_output", "output": "x".repeat(500)}})
            .to_string(),
        );
    }
    rows.push(turn("assistant", answer, "2026-12-01T10:00:30Z"));
    session(sid, ago, &rows)
}

fn mark(sid: &str, suffix: &str, text: &str, ago: f64) -> File {
    aged(&format!("{MARKS}/{sid}.{suffix}"), text, ago)
}

fn lock(pid: &str, host: &str, owner: &str, started_ago: f64, mtime_ago: f64) -> File {
    aged(
        &format!("{MARKS}/codex-collector.lock"),
        &format!("{pid}\n{host}\n{:?}\n{owner}\n", t0() - started_ago),
        mtime_ago,
    )
}

fn codex_scenes() -> Vec<Scene> {
    let header = |extra: Value| {
        let mut payload = json!({"cwd": "$CWD"});
        for (k, v) in extra.as_object().unwrap() {
            payload[k] = v.clone();
        }
        json!({"type": "session_meta", "payload": payload}).to_string()
    };
    let with_header = |sid: &str, ago: f64, extra: Value| {
        let mut rows = vec![header(extra)];
        rows.extend(long_rows());
        aged(&format!("{SESSIONS}/{sid}.jsonl"), &body(&rows), ago)
    };
    vec![
        codex("codex_one_session").file(long_session("a1", 5000.0)),
        codex("codex_newest_first_limit_one")
            .file(long_session("old", 9000.0))
            .file(long_session("new", 4000.0))
            .file(long_session("mid", 6000.0)),
        codex("codex_limit_two_of_three")
            .env("COLLECT_LIMIT", "2")
            .file(long_session("old", 9000.0))
            .file(long_session("new", 4000.0))
            .file(long_session("mid", 6000.0)),
        codex("codex_limit_larger_than_pending")
            .env("COLLECT_LIMIT", "9")
            .file(long_session("one", 9000.0))
            .file(long_session("two", 4000.0)),
        codex("codex_limit_zero_takes_nothing")
            .env("COLLECT_LIMIT", "0")
            .file(long_session("a1", 5000.0)),
        codex("codex_limit_negative_leaves_the_last")
            .env("COLLECT_LIMIT", "-1")
            .file(long_session("old", 9000.0))
            .file(long_session("new", 4000.0))
            .file(long_session("mid", 6000.0)),
        codex("codex_limit_not_a_number").env("COLLECT_LIMIT", "many"),
        codex("codex_empty_session_dir_has_nothing_to_do")
            .file(file(".codex/sessions/.keep", "")),
        codex("codex_no_session_dir"),
        codex("codex_no_session_dir_with_now").args(&["--now"]),
        codex("codex_session_older_than_the_window")
            .file(long_session("old", 40.0 * 86400.0)),
        codex("codex_window_from_env_hours")
            .env("COLLECT_WINDOW_HOURS", "2")
            .file(long_session("in", 5000.0))
            .file(long_session("out", 9000.0)),
        codex("codex_window_from_env_fraction")
            .env("COLLECT_WINDOW_HOURS", "1.5")
            .file(long_session("in", 5000.0))
            .file(long_session("out", 6000.0)),
        codex("codex_fresh_session_waits_for_the_stable_age")
            .file(long_session("fresh", 60.0))
            .file(long_session("old", 5000.0)),
        codex("codex_stable_age_zero_takes_fresh_ones")
            .env("COLLECT_STABLE_AGE_SECONDS", "0")
            .file(long_session("fresh", 60.0)),
        codex("codex_stable_age_from_boring_json")
            .boring_json(r#"{"collect": {"stable_age_seconds": 60}}"#)
            .file(long_session("fresh", 600.0)),
        codex("codex_small_session_under_the_floor")
            .env("COLLECT_MIN_KB", "20")
            .file(long_session("small", 5000.0)),
        codex("codex_floor_from_boring_json_bytes")
            .env("COLLECT_MIN_KB", "")
            .boring_json(r#"{"collect": {"min_bytes": 100000}}"#)
            .file(long_session("small", 5000.0)),
        codex("codex_done_marker_skips").file(long_session("a1", 5000.0)).file(mark("codex-a1", "ts", "1.0", 100.0)),
        codex("codex_fresh_pending_skips")
            .file(long_session("a1", 5000.0))
            .file(mark("codex-a1", "pending", "1.0", 100.0)),
        codex("codex_stale_pending_is_offered_again")
            .file(long_session("a1", 5000.0))
            .file(mark("codex-a1", "pending", "1.0", 3600.0)),
        codex("codex_pending_ttl_from_env")
            .env("COLLECT_PENDING_TTL", "50")
            .file(long_session("a1", 5000.0))
            .file(mark("codex-a1", "pending", "1.0", 100.0)),
        codex("codex_pending_ttl_from_the_ingest_name")
            .env("INGEST_PENDING_TTL", "50")
            .file(long_session("a1", 5000.0))
            .file(mark("codex-a1", "pending", "1.0", 100.0)),
        codex("codex_fresh_retry_skips")
            .file(long_session("a1", 5000.0))
            .file(mark("codex-a1", "retry", "1.0\n1", 100.0)),
        codex("codex_stale_retry_is_offered_again")
            .file(long_session("a1", 5000.0))
            .file(mark("codex-a1", "retry", "1.0\n1", 3600.0)),
        codex("codex_dead_letter_never_comes_back")
            .file(long_session("a1", 5000.0))
            .file(mark("codex-a1", "dead", "1.0\n5\nboom", 99999.0)),
        codex("codex_marker_of_another_session_is_not_ours")
            .file(long_session("a1", 5000.0))
            .file(mark("a1", "ts", "1.0", 100.0)),
        codex("codex_rollouts_are_included_by_default")
            .file(long_session("rollout-2026-12-01T10-00-00-abc", 5000.0)),
        codex("codex_rollouts_off_by_env")
            .env("CODEX_INCLUDE_ROLLOUTS", "0")
            .file(long_session("rollout-2026-12-01T10-00-00-abc", 5000.0))
            .file(long_session("plain", 6000.0)),
        codex("codex_rollouts_env_empty_is_off")
            .env("CODEX_INCLUDE_ROLLOUTS", "")
            .file(long_session("rollout-x", 5000.0)),
        codex("codex_rollouts_env_yes")
            .env("CODEX_INCLUDE_ROLLOUTS", "YES")
            .file(long_session("rollout-x", 5000.0)),
        codex("codex_subagent_by_thread_source_is_skipped")
            .file(with_header("sub", 4000.0, json!({"thread_source": "subagent"})))
            .file(long_session("main", 6000.0)),
        codex("codex_subagent_by_source_is_skipped")
            .file(with_header("sub", 4000.0, json!({"source": {"subagent": {"name": "guardian"}}})))
            .file(long_session("main", 6000.0)),
        codex("codex_subagent_source_that_is_not_an_object_counts_as_main")
            .file(with_header("main", 4000.0, json!({"source": "cli"}))),
        codex("codex_subagents_included_by_env")
            .env("CODEX_INCLUDE_SUBAGENTS", "1")
            .file(with_header("sub", 4000.0, json!({"thread_source": "subagent"}))),
        codex("codex_subagents_env_brings_rollouts_back")
            .env("CODEX_INCLUDE_SUBAGENTS", "true")
            .env("CODEX_INCLUDE_ROLLOUTS", "0")
            .file(long_session("rollout-x", 4000.0)),
        codex("codex_header_is_not_json_stays_in")
            .file(aged(&format!("{SESSIONS}/bad.jsonl"), &format!("{{not json\n{}", body(&long_rows())), 4000.0)),
        codex("codex_header_line_is_blank_stays_in")
            .file(aged(&format!("{SESSIONS}/blank.jsonl"), &format!("\n{}", body(&long_rows())), 4000.0)),
        codex("codex_header_without_payload")
            .file(aged(&format!("{SESSIONS}/bare.jsonl"), &format!("{{\"type\": \"x\"}}\n{}", body(&long_rows())), 4000.0)),
        codex("codex_hidden_folders_and_other_files_are_not_sessions")
            .file(aged(".codex/sessions/.hidden/h.jsonl", &body(&long_rows()), 4000.0))
            .file(aged(".codex/sessions/2026/.dot.jsonl", &body(&long_rows()), 4100.0))
            .file(aged(".codex/sessions/2026/notes.txt", &body(&long_rows()), 4200.0))
            .file(long_session("shown", 5000.0)),
        codex("codex_sessions_in_every_depth")
            .env("COLLECT_LIMIT", "3")
            .file(aged(".codex/sessions/top.jsonl", &body(&long_rows()), 4000.0))
            .file(aged(".codex/sessions/a/b/c/d/deep.jsonl", &body(&long_rows()), 5000.0))
            .file(long_session("mid", 6000.0)),
        codex("codex_session_id_with_dots_and_dashes")
            .file(long_session("rollout-a.b-c", 5000.0)),
        codex("codex_cwd_company_repo")
            .remote("git@github.com:acme/tool.git")
            .file(long_session("a1", 5000.0)),
        codex("codex_no_session_meta_row_means_no_cwd").file(aged(
            &format!("{SESSIONS}/nometa.jsonl"),
            &body(&long_rows()),
            4000.0,
        )),
        codex("codex_session_meta_after_the_tenth_row_is_not_seen").file({
            let mut rows: Vec<String> = (0..10).map(|_| String::new()).collect();
            rows.push(meta("$CWD"));
            rows.extend(long_rows());
            aged(&format!("{SESSIONS}/late.jsonl"), &body(&rows), 4000.0)
        }),
        codex("codex_session_meta_without_cwd").file({
            let mut rows = vec![json!({"type": "session_meta", "payload": {}}).to_string()];
            rows.extend(long_rows());
            aged(&format!("{SESSIONS}/nocwd.jsonl"), &body(&rows), 4000.0)
        }),
        // --- now ---
        codex("codex_now_takes_the_newest_whatever_the_markers_say")
            .args(&["--now"])
            .file(long_session("old", 9000.0))
            .file(long_session("new", 4000.0))
            .file(mark("codex-new", "ts", "1.0", 100.0)),
        codex("codex_now_ignores_the_stable_age")
            .args(&["--now"])
            .file(long_session("fresh", 60.0)),
        codex("codex_now_leaves_no_marker")
            .args(&["--now"])
            .file(padded_session("p1", 5000.0, &ko(300))),
        codex("codex_now_still_skips_subagents")
            .args(&["--now"])
            .file(with_header("sub", 4000.0, json!({"thread_source": "subagent"}))),
        codex("codex_now_with_nothing_in_the_window").args(&["--now"]).file(long_session("old", 40.0 * 86400.0)),
        // --- the hook's verdict ---
        codex("codex_hook_retry_fails_the_run")
            .file(padded_session("p1", 5000.0, &ko(300))),
        codex("codex_hook_retry_dead_letters_on_the_fifth")
            .file(padded_session("p1", 5000.0, &ko(300)))
            .file(mark("codex-p1", "retry", "1.0\n4", 3600.0)),
        codex("codex_hook_short_session_is_done")
            .file(padded_session("p1", 5000.0, "알겠습니다")),
        codex("codex_batch_with_one_failure")
            .env("COLLECT_LIMIT", "2")
            .file(long_session("good", 4000.0))
            .file(padded_session("bad", 5000.0, &ko(300))),
        codex("codex_clamp_from_env_reaches_the_hook")
            .env("CODEX_DISTILL_CLAMP", "800")
            .file(long_session("a1", 5000.0)),
        codex("codex_clamp_ingest_env_reaches_the_hook")
            .env("INGEST_CLAMP", "900")
            .file(long_session("a1", 5000.0)),
        codex("codex_clamp_zero_keeps_everything")
            .env("CODEX_DISTILL_CLAMP", "0")
            .file(long_session("a1", 5000.0)),
        // --- the lock ---
        codex("codex_lock_held_by_a_live_process")
            .file(long_session("a1", 5000.0))
            .file(lock("$ALIVE_PID", "other-host", "host", 10.0, 10.0)),
        codex("codex_lock_held_by_a_live_container")
            .file(long_session("a1", 5000.0))
            .file(lock("$ALIVE_PID", "other-host", "container", 10.0, 10.0)),
        codex("codex_lock_older_than_the_ttl_is_taken_over")
            .file(long_session("a1", 5000.0))
            .file(lock("$ALIVE_PID", "other-host", "host", 1000.0, 10.0)),
        codex("codex_lock_of_a_dead_process_on_this_side_is_taken_over")
            .file(long_session("a1", 5000.0))
            .file(lock("$DEAD_PID", "other-host", "host", 10.0, 10.0)),
        codex("codex_lock_of_a_dead_process_on_the_other_side_waits_for_the_ttl")
            .file(long_session("a1", 5000.0))
            .file(lock("$DEAD_PID", "other-host", "container", 10.0, 10.0)),
        codex("codex_lock_ttl_from_env")
            .env("CODEX_COLLECTOR_LOCK_TTL", "5")
            .file(long_session("a1", 5000.0))
            .file(lock("$ALIVE_PID", "other-host", "host", 30.0, 30.0)),
        codex("codex_lock_ttl_env_not_a_number").env("CODEX_COLLECTOR_LOCK_TTL", "soon"),
        codex("codex_fresh_lock_file_that_is_garbage_answers_lost_race")
            .file(long_session("a1", 5000.0))
            .file(aged(&format!("{MARKS}/codex-collector.lock"), "garbage", 10.0)),
        codex("codex_fresh_lock_file_that_is_empty_answers_lost_race")
            .file(long_session("a1", 5000.0))
            .file(aged(&format!("{MARKS}/codex-collector.lock"), "", 10.0)),
        codex("codex_lock_with_two_lines_uses_the_file_time_fresh")
            .file(long_session("a1", 5000.0))
            .file(aged(&format!("{MARKS}/codex-collector.lock"), "$ALIVE_PID\nother-host\n", 10.0)),
        codex("codex_lock_with_two_lines_uses_the_file_time_old")
            .file(long_session("a1", 5000.0))
            .file(aged(&format!("{MARKS}/codex-collector.lock"), "$ALIVE_PID\nother-host\n", 1000.0)),
        codex("codex_fresh_lock_with_an_unreadable_start_answers_lost_race")
            .file(long_session("a1", 5000.0))
            .file(aged(&format!("{MARKS}/codex-collector.lock"), "$ALIVE_PID\nh\nsoon\nhost\n", 10.0)),
        codex("codex_lock_without_a_batch_is_never_taken")
            .file(aged(&format!("{MARKS}/codex-collector.lock"), "$ALIVE_PID\nh\n1.0\nhost\n", 10.0)),
        // Another collector took the lock over while this one ran: ours to leave, not to delete.
        codex("codex_lock_taken_over_while_running_is_not_deleted")
            .file(long_session("a1", 5000.0))
            .script(json!({"health": {"steal_lock": true}})),
        // --- the write door ---
        codex("codex_door_says_db_unhealthy")
            .file(long_session("a1", 5000.0))
            .script(json!({"health": {"body": {"status": "ok", "db_healthy": false}}})),
        codex("codex_door_says_degraded")
            .file(long_session("a1", 5000.0))
            .script(json!({"health": {"body": {"status": "degraded", "db_healthy": true}}})),
        codex("codex_door_degraded_without_db_field_still_writes")
            .file(long_session("a1", 5000.0))
            .script(json!({"health": {"body": {"status": "degraded"}}})),
        codex("codex_door_answers_ok_with_db_field")
            .file(long_session("a1", 5000.0))
            .script(json!({"health": {"body": {"status": "ok", "db_healthy": true}}})),
        codex("codex_door_answers_404")
            .file(long_session("a1", 5000.0))
            .script(json!({"health": {"status": 404}})),
        codex("codex_door_answers_not_json")
            .file(long_session("a1", 5000.0))
            .script(json!({"health": {"body": "<html>"}})),
        codex("codex_door_answers_a_list")
            .file(long_session("a1", 5000.0))
            .script(json!({"health": {"body": []}})),
        codex("codex_door_is_down").file(long_session("a1", 5000.0)).dead_door(),
        codex("codex_door_is_down_and_nothing_to_do").dead_door(),
        codex("codex_door_is_down_events_spool_with_a_hook_run")
            .file(long_session("a1", 5000.0))
            .script(json!({"events": {"status": 500}})),
        // --- the settings ---
        codex("codex_boring_json_window_and_ttls")
            .boring_json(r#"{"collect": {"window_hours": 2, "pending_ttl_seconds": 50, "retry_ttl_seconds": 70}}"#)
            .file(long_session("in", 5000.0))
            .file(long_session("out", 9000.0)),
        codex("codex_boring_json_unknown_field_warns")
            .boring_json(r#"{"collect": {"window": 2, "zeta": 1}}"#)
            .file(long_session("a1", 5000.0)),
        codex("codex_boring_json_collect_is_null_means_defaults")
            .boring_json(r#"{"collect": null}"#)
            .file(long_session("a1", 5000.0)),
        codex("codex_boring_json_collect_is_a_list")
            .boring_json(r#"{"collect": [1]}"#),
        codex("codex_boring_json_window_zero")
            .boring_json(r#"{"collect": {"window_hours": 0}}"#),
        codex("codex_boring_json_window_is_a_float")
            .boring_json(r#"{"collect": {"window_hours": 720.0}}"#),
        codex("codex_boring_json_window_is_a_bool")
            .boring_json(r#"{"collect": {"window_hours": true}}"#),
        codex("codex_boring_json_window_is_text")
            .boring_json(r#"{"collect": {"window_hours": "720"}}"#),
        codex("codex_boring_json_min_bytes_negative")
            .boring_json(r#"{"collect": {"min_bytes": -1}}"#),
        codex("codex_boring_json_retry_ttl_zero")
            .boring_json(r#"{"collect": {"retry_ttl_seconds": 0}}"#),
        codex("codex_env_window_not_a_number").env("COLLECT_WINDOW_HOURS", "soon"),
        codex("codex_env_window_zero").env("COLLECT_WINDOW_HOURS", "0"),
        codex("codex_env_window_negative").env("COLLECT_WINDOW_HOURS", "-3"),
        codex("codex_env_stable_age_negative").env("COLLECT_STABLE_AGE_SECONDS", "-1"),
        codex("codex_env_window_blank_is_unset")
            .env("COLLECT_WINDOW_HOURS", "  ")
            .file(long_session("a1", 5000.0)),
        codex("codex_env_wins_over_boring_json")
            .env("COLLECT_WINDOW_HOURS", "1")
            .boring_json(r#"{"collect": {"window_hours": 720}}"#)
            .file(long_session("a1", 5000.0)),
        codex("codex_min_kb_fraction_from_env")
            .env("COLLECT_MIN_KB", "0.5")
            .file(long_session("a1", 5000.0)),
        codex("codex_min_kb_zero_takes_any_size")
            .env("COLLECT_MIN_KB", "0")
            .file(aged(&format!("{SESSIONS}/tiny.jsonl"), "x\n", 5000.0)),
        codex("codex_tool_arg_env_not_a_number").env("CODEX_TOOL_ARG_CHARS", "wide"),
        codex("codex_clamp_env_not_a_number").env("CODEX_DISTILL_CLAMP", "wide"),
        codex("codex_boring_json_broken")
            .boring_json("{nope")
            .file(long_session("a1", 5000.0)),
        codex("codex_boring_json_is_a_list").boring_json("[1]"),
    ]
}

/// A Claude Code session row with the folder it ran in.
fn crow(role: &str, text: &str, stamp: &str, cwd: &str) -> String {
    json!({"type": role, "timestamp": stamp, "cwd": cwd,
           "message": {"role": role, "content": text}})
    .to_string()
}

fn claude_rows(cwd: &str) -> Vec<String> {
    vec![
        crow(
            "user",
            &format!("처음 요청 {}", ko(700)),
            "2026-12-01T10:00:00Z",
            cwd,
        ),
        crow(
            "assistant",
            &format!("처음 답 {}", ko(700)),
            "2026-12-01T10:00:30Z",
            cwd,
        ),
        crow(
            "user",
            &format!("두번째 요청 {}", ko(700)),
            "2026-12-01T10:01:00Z",
            cwd,
        ),
    ]
}

fn csession(dir: &str, sid: &str, ago: f64) -> File {
    aged(
        &format!(".claude/projects/{dir}/{sid}.jsonl"),
        &body(&claude_rows("$CWD")),
        ago,
    )
}

fn claude_scenes() -> Vec<Scene> {
    vec![
        claude("claude_one_session").file(csession("-work-repo", "c1", 5000.0)),
        claude("claude_backfill_is_not_a_session_end")
            .file(csession("-work-repo", "c1", 5000.0)),
        claude("claude_newest_first_limit_one")
            .file(csession("-a", "old", 9000.0))
            .file(csession("-b", "new", 4000.0))
            .file(csession("-c", "mid", 6000.0)),
        claude("claude_limit_two_of_three")
            .env("COLLECT_LIMIT", "2")
            .file(csession("-a", "old", 9000.0))
            .file(csession("-b", "new", 4000.0))
            .file(csession("-c", "mid", 6000.0)),
        claude("claude_limit_zero").env("COLLECT_LIMIT", "0").file(csession("-a", "c1", 5000.0)),
        claude("claude_limit_negative")
            .env("COLLECT_LIMIT", "-1")
            .file(csession("-a", "old", 9000.0))
            .file(csession("-b", "new", 4000.0)),
        claude("claude_limit_not_a_number").env("COLLECT_LIMIT", "many"),
        claude("claude_no_project_dir"),
        claude("claude_fresh_session_is_taken_no_stable_age")
            .file(csession("-a", "fresh", 60.0)),
        claude("claude_older_than_the_window").file(csession("-a", "old", 40.0 * 86400.0)),
        claude("claude_small_session_under_the_floor")
            .env("COLLECT_MIN_KB", "20")
            .file(csession("-a", "small", 5000.0)),
        claude("claude_done_marker_skips")
            .file(csession("-a", "c1", 5000.0))
            .file(mark("c1", "ts", "1.0", 100.0)),
        claude("claude_fresh_pending_skips")
            .file(csession("-a", "c1", 5000.0))
            .file(mark("c1", "pending", "1.0", 100.0)),
        claude("claude_stale_pending_is_offered_again")
            .file(csession("-a", "c1", 5000.0))
            .file(mark("c1", "pending", "1.0", 3600.0)),
        claude("claude_fresh_retry_skips")
            .file(csession("-a", "c1", 5000.0))
            .file(mark("c1", "retry", "1.0\n1", 100.0)),
        claude("claude_stale_retry_is_offered_again")
            .file(csession("-a", "c1", 5000.0))
            .file(mark("c1", "retry", "1.0\n1", 3600.0)),
        claude("claude_dead_letter_is_excluded")
            .file(csession("-a", "c1", 5000.0))
            .file(mark("c1", "dead", "1.0\n5\nboom", 99999.0)),
        claude("claude_codex_marker_is_not_its_marker")
            .file(csession("-a", "c1", 5000.0))
            .file(mark("codex-c1", "ts", "1.0", 100.0)),
        claude("claude_pending_ttl_from_env")
            .env("COLLECT_PENDING_TTL", "50")
            .file(csession("-a", "c1", 5000.0))
            .file(mark("c1", "retry", "1.0\n1", 100.0)),
        claude("claude_hidden_and_deeper_files_are_not_sessions")
            .file(aged(".claude/projects/.hidden/h.jsonl", &body(&claude_rows("$CWD")), 4000.0))
            .file(aged(".claude/projects/-a/.dot.jsonl", &body(&claude_rows("$CWD")), 4100.0))
            .file(aged(".claude/projects/-a/sub/deep.jsonl", &body(&claude_rows("$CWD")), 4200.0))
            .file(aged(".claude/projects/-a/notes.txt", &body(&claude_rows("$CWD")), 4300.0))
            .file(aged(".claude/projects/top.jsonl", &body(&claude_rows("$CWD")), 4400.0))
            .file(csession("-a", "shown", 5000.0)),
        claude("claude_now_takes_the_newest_whatever_the_markers_say")
            .args(&["--now"])
            .file(csession("-a", "old", 9000.0))
            .file(csession("-b", "new", 4000.0))
            .file(mark("new", "ts", "1.0", 3600.0)),
        claude("claude_now_throttled_by_a_recent_done_marker")
            .args(&["--now"])
            .file(csession("-a", "c1", 5000.0))
            .file(mark("c1", "ts", "1.0", 60.0)),
        claude("claude_now_with_nothing").args(&["--now"]),
        claude("claude_cwd_company_repo")
            .remote("git@github.com:acme/tool.git")
            .file(csession("-a", "c1", 5000.0)),
        claude("claude_cwd_taken_from_a_later_row").file({
            let mut rows = vec![json!({"type": "summary", "summary": "x"}).to_string()];
            rows.extend(claude_rows("$CWD"));
            aged(".claude/projects/-a/c1.jsonl", &body(&rows), 5000.0)
        }),
        claude("claude_cwd_after_the_fiftieth_row_is_not_seen").file({
            let mut rows: Vec<String> =
                (0..50).map(|_| json!({"type": "summary"}).to_string()).collect();
            rows.extend(claude_rows("$CWD"));
            aged(".claude/projects/-a/c1.jsonl", &body(&rows), 5000.0)
        }),
        claude("claude_cwd_absent_everywhere").file({
            let rows: Vec<String> = claude_rows("")
                .into_iter()
                .map(|r| {
                    let mut v: Value = serde_json::from_str(&r).unwrap();
                    v.as_object_mut().unwrap().remove("cwd");
                    v.to_string()
                })
                .collect();
            aged(".claude/projects/-a/c1.jsonl", &body(&rows), 5000.0)
        }),
        claude("claude_garbage_rows_before_the_cwd").file({
            let mut rows = vec!["{not json".to_owned()];
            rows.extend(claude_rows("$CWD"));
            aged(".claude/projects/-a/c1.jsonl", &body(&rows), 5000.0)
        }),
        claude("claude_hook_fails_the_run")
            .env("DISTILL_THROTTLE_MIN", "soon")
            .file(csession("-a", "c1", 5000.0)),
        claude("claude_batch_marks_throttled_session_ok")
            .env("COLLECT_LIMIT", "2")
            .file(csession("-a", "c1", 5000.0))
            .file(csession("-b", "c2", 6000.0)),
        claude("claude_door_says_db_unhealthy")
            .file(csession("-a", "c1", 5000.0))
            .script(json!({"health": {"body": {"status": "ok", "db_healthy": false}}})),
        claude("claude_door_says_degraded")
            .file(csession("-a", "c1", 5000.0))
            .script(json!({"health": {"body": {"status": "degraded", "db_healthy": true}}})),
        claude("claude_door_is_down").file(csession("-a", "c1", 5000.0)).dead_door(),
        claude("claude_door_is_down_and_nothing_to_do").dead_door(),
        claude("claude_door_answers_404")
            .file(csession("-a", "c1", 5000.0))
            .script(json!({"health": {"status": 404}})),
        claude("claude_events_fail_with_the_door_up")
            .file(csession("-a", "c1", 5000.0))
            .script(json!({"events": {"status": 500}})),
        claude("claude_agents_name_the_folders")
            .boring_json(r#"{"agents": [
                {"id": "a", "adapter": "session-end", "paths": ["~/alt/projects", "~/alt/projects"]},
                {"id": "b", "adapter": "session-end", "enabled": false, "paths": ["~/off"]},
                {"id": "c", "adapter": "cron", "paths": ["~/cron"]},
                {"id": "d", "paths": ["~/none"]},
                {"id": "e", "adapter": "session-end", "paths": ["~/more", "~"]}
            ]}"#)
            .env("COLLECT_LIMIT", "9")
            .file(aged("alt/projects/-a/in-alt.jsonl", &body(&claude_rows("$CWD")), 4000.0))
            .file(aged("off/-a/in-off.jsonl", &body(&claude_rows("$CWD")), 4100.0))
            .file(aged("cron/-a/in-cron.jsonl", &body(&claude_rows("$CWD")), 4200.0))
            .file(aged("none/-a/in-none.jsonl", &body(&claude_rows("$CWD")), 4300.0))
            .file(aged("more/-a/in-more.jsonl", &body(&claude_rows("$CWD")), 4400.0))
            .file(csession("-a", "default-dir", 4500.0)),
        claude("claude_agents_without_session_end_use_the_default")
            .boring_json(r#"{"agents": [{"id": "c", "adapter": "cron", "paths": ["~/cron"]}]}"#)
            .file(csession("-a", "c1", 5000.0)),
        claude("claude_agents_is_not_a_list").boring_json(r#"{"agents": 5}"#),
        claude("claude_agent_is_not_an_object").boring_json(r#"{"agents": [5]}"#),
        claude("claude_boring_json_collect_settings")
            .boring_json(r#"{"collect": {"window_hours": 2, "min_bytes": 100}}"#)
            .file(csession("-a", "in", 5000.0))
            .file(csession("-b", "out", 9000.0)),
        claude("claude_boring_json_collect_is_a_list").boring_json(r#"{"collect": [1]}"#),
        claude("claude_boring_json_unknown_field_warns")
            .boring_json(r#"{"collect": {"nope": 1}}"#)
            .file(csession("-a", "c1", 5000.0)),
        claude("claude_env_window_not_a_number").env("COLLECT_WINDOW_HOURS", "soon"),
        claude("claude_boring_json_broken").boring_json("{nope").file(csession("-a", "c1", 5000.0)),
        claude("claude_tool_arg_env_is_not_read").env("CODEX_TOOL_ARG_CHARS", "wide").file(csession("-a", "c1", 5000.0)),
    ]
}

/// A status scene has a session folder (an empty one unless it brings sessions): a folder that is
/// not there is a case of its own, where Rust says "not measured" and Python says nothing.
fn status(name: &'static str) -> Scene {
    codex(name)
        .args(&["--status"])
        .file(file(".codex/sessions/.keep", ""))
}

fn strict(name: &'static str) -> Scene {
    codex(name)
        .args(&["--status", "--strict"])
        .file(file(".codex/sessions/.keep", ""))
}

/// The hermes cron file with the codex worker in it (and one that is not).
#[allow(clippy::needless_pass_by_value)]
fn jobs(job: Value) -> File {
    let mut worker = json!({"name": "codex-memory-ingest-worker"});
    for (k, v) in job.as_object().unwrap() {
        worker[k] = v.clone();
    }
    file(
        ".hermes/cron/jobs.json",
        &json!({"jobs": [{"name": "other", "enabled": true}, worker]}).to_string(),
    )
}

fn healthy_job() -> Value {
    json!({"enabled": true, "state": "scheduled", "last_status": "ok",
           "next_run_at": "2099-01-01T00:00:00+09:00", "script": "codex.py"})
}

fn note(name: &str, text: &str, ago: f64) -> File {
    aged(&format!("vault/wiki/{name}"), text, ago)
}

fn front(sid: &str) -> String {
    format!("---\nid: x\nomb_session_id: {sid}\n---\nbody\n")
}

/// A session of exactly `size` bytes: a header the walk can read, then padding.
fn sized_session(sid: &str, ago: f64, size: usize) -> File {
    let head = "{\"type\": \"session_meta\", \"payload\": {}}\n";
    let pad = "x".repeat(size - head.len() - 1) + "\n";
    aged(
        &format!("{SESSIONS}/{sid}.jsonl"),
        &format!("{head}{pad}"),
        ago,
    )
}

fn status_scenes() -> Vec<Scene> {
    let marks = |scene: Scene| {
        scene
            .file(mark("codex-d1", "ts", "1.0", 400.0))
            .file(mark("codex-d2", "ts", "1.0", 200.0))
            .file(mark("codex-rollout-r1", "ts", "1.0", 100.0))
            .file(mark("codex-p1", "pending", "1.0", 100.0))
            .file(mark("codex-r1", "retry", "1.0\n1", 300.0))
            .file(mark("codex-x1", "dead", "1.0\n5\nboom", 500.0))
            .file(mark("codex-x2", "dead-letter", "1.0", 600.0))
            .file(mark("plain", "ts", "1.0", 50.0))
    };
    vec![
        status("status_nothing_at_all").file(file(".codex/sessions/.keep", "")),
        status("status_with_now_still_runs_the_collector")
            .args(&["--status", "--now"])
            .file(long_session("a1", 5000.0)),
        status("status_one_session_queued").file(long_session("a1", 5000.0)),
        status("status_next_is_the_newest")
            .file(long_session("old", 9000.0))
            .file(long_session("new", 4000.0))
            .file(long_session("mid", 6000.0)),
        status("status_size_tie_rounds_to_even").file(sized_session("tie", 5000.0, 1280)),
        status("status_size_just_over_the_tie").file(sized_session("tie", 5000.0, 1281)),
        status("status_size_three_quarters").file(sized_session("tie", 5000.0, 1792)),
        status("status_size_exact_kb").file(sized_session("tie", 5000.0, 2048)),
        status("status_every_skip_counted")
            .env("CODEX_INCLUDE_ROLLOUTS", "0")
            .env("COLLECT_MIN_KB", "1")
            .file(long_session("queued", 5000.0))
            .file(long_session("old", 40.0 * 86400.0))
            .file(long_session("fresh", 60.0))
            .file(aged(&format!("{SESSIONS}/small.jsonl"), "x\n", 5000.0))
            .file(long_session("rollout-r", 5000.0))
            .file(mark("codex-marked", "ts", "1.0", 100.0))
            .file(long_session("marked", 5000.0))
            .file(session(
                "sub",
                5000.0,
                &[json!({"type": "session_meta", "payload": {"thread_source": "subagent"}})
                    .to_string()],
            )),
        status("status_config_line_from_env")
            .env("COLLECT_WINDOW_HOURS", "1.5")
            .env("COLLECT_MIN_KB", "0.5")
            .env("COLLECT_LIMIT", "7")
            .env("CODEX_DISTILL_CLAMP", "900")
            .env("COLLECT_STABLE_AGE_SECONDS", "12.5")
            .env("CODEX_INCLUDE_SUBAGENTS", "yes")
            .file(file(".codex/sessions/.keep", "")),
        status("status_config_line_from_boring_json")
            .boring_json(r#"{"collect": {"window_hours": 48, "min_bytes": 4096, "stable_age_seconds": 0}}"#)
            .env("COLLECT_MIN_KB", "")
            .file(file(".codex/sessions/.keep", "")),
        marks(status("status_markers_of_every_kind")).file(file(".codex/sessions/.keep", "")),
        marks(strict("status_strict_stuck_markers")).host_loaded().file(file(".codex/sessions/.keep", "")),
        strict("status_strict_stale_pending_only")
            .host_loaded()
            .file(mark("codex-p1", "pending", "1.0", 3600.0)),
        strict("status_strict_stale_retry_only")
            .host_loaded()
            .file(mark("codex-r1", "retry", "1.0\n1", 3600.0)),
        strict("status_strict_fresh_pending_and_retry")
            .host_loaded()
            .file(mark("codex-p1", "pending", "1.0", 100.0))
            .file(mark("codex-r1", "retry", "1.0\n1", 100.0)),
        strict("status_strict_retry_ttl_is_its_own")
            .host_loaded()
            .env("COLLECT_RETRY_TTL", "5000")
            .env("COLLECT_PENDING_TTL", "50")
            .file(mark("codex-r1", "retry", "1.0\n1", 300.0))
            .file(mark("codex-p1", "pending", "1.0", 300.0)),
        strict("status_strict_only_a_dead_letter")
            .host_loaded()
            .file(mark("codex-x1", "dead", "1.0\n5\nboom", 99999.0)),
        strict("status_strict_only_a_dead_letter_dash")
            .host_loaded()
            .file(mark("codex-x1", "dead-letter", "1.0", 99999.0)),
        strict("status_strict_ready").host_loaded().file(long_session("a1", 5000.0)),
        status("status_not_strict_never_fails").file(long_session("a1", 5000.0)),
        strict("status_strict_no_scheduler").file(long_session("a1", 5000.0)),
        // --- the host worker ---
        status("status_host_plist_without_the_job")
            .file(file("Library/LaunchAgents/com.ohmyboring.codex-ingest.plist", "<plist/>")),
        status("status_host_job_without_the_plist").env("STUB_LAUNCHCTL_RC", "0"),
        status("status_host_loaded").host_loaded(),
        // --- the hermes worker ---
        status("status_hermes_file_without_the_job")
            .host_loaded()
            .file(file(".hermes/cron/jobs.json", r#"{"jobs": [{"name": "other"}]}"#)),
        status("status_hermes_file_without_jobs_key")
            .host_loaded()
            .file(file(".hermes/cron/jobs.json", "{}")),
        status("status_hermes_healthy_alone").file(jobs(healthy_job())),
        strict("status_strict_hermes_alone_is_not_canonical").file(jobs(healthy_job())),
        strict("status_strict_both_schedulers").host_loaded().file(jobs(healthy_job())),
        strict("status_strict_hermes_off_host_on")
            .host_loaded()
            .file(jobs(json!({"enabled": false, "state": "paused"}))),
        strict("status_strict_enabled_key_missing_counts_as_on")
            .host_loaded()
            .file(jobs(json!({"last_status": "ok"}))),
        strict("status_strict_enabled_null_counts_as_off")
            .host_loaded()
            .file(jobs(json!({"enabled": null}))),
        strict("status_strict_enabled_zero_counts_as_off")
            .host_loaded()
            .file(jobs(json!({"enabled": 0}))),
        strict("status_strict_enabled_text_counts_as_on")
            .host_loaded()
            .file(jobs(json!({"enabled": "no", "last_status": "ok", "next_run_at": "2099-01-01T00:00:00Z"}))),
        status("status_hermes_last_status_failed")
            .file(jobs(json!({"enabled": true, "last_status": "error", "next_run_at": "2099-01-01T00:00:00+09:00"}))),
        status("status_hermes_last_status_success_upper")
            .file(jobs(json!({"enabled": true, "last_status": "SUCCESS", "next_run_at": "2099-01-01T00:00:00+09:00"}))),
        status("status_hermes_last_status_missing")
            .file(jobs(json!({"enabled": true, "next_run_at": "2099-01-01T00:00:00+09:00"}))),
        status("status_hermes_last_status_a_number")
            .file(jobs(json!({"enabled": true, "last_status": 5, "next_run_at": "2099-01-01T00:00:00+09:00"}))),
        status("status_hermes_last_error_set")
            .file(jobs(json!({"enabled": true, "last_status": "ok", "last_error": "boom: bad", "next_run_at": "2099-01-01T00:00:00+09:00"}))),
        status("status_hermes_last_error_a_list")
            .file(jobs(json!({"enabled": true, "last_status": "ok", "last_error": ["a", 1], "next_run_at": "2099-01-01T00:00:00+09:00"}))),
        status("status_hermes_next_run_missing")
            .file(jobs(json!({"enabled": true, "last_status": "ok"}))),
        status("status_hermes_next_run_invalid")
            .file(jobs(json!({"enabled": true, "last_status": "ok", "next_run_at": "soon"}))),
        status("status_hermes_next_run_in_the_past")
            .file(jobs(json!({"enabled": true, "last_status": "ok", "next_run_at": "2001-01-01T00:00:00+09:00"}))),
        status("status_hermes_next_run_z_suffix_future")
            .file(jobs(json!({"enabled": true, "last_status": "ok", "next_run_at": "2099-06-01T00:00:00Z"}))),
        status("status_hermes_next_run_z_suffix_past")
            .file(jobs(json!({"enabled": true, "last_status": "ok", "next_run_at": "2001-06-01T00:00:00Z"}))),
        status("status_hermes_next_run_without_offset_future")
            .file(jobs(json!({"enabled": true, "last_status": "ok", "next_run_at": "2099-06-01T00:00:00"}))),
        status("status_hermes_next_run_without_offset_past")
            .file(jobs(json!({"enabled": true, "last_status": "ok", "next_run_at": "2001-06-01 00:00:00"}))),
        status("status_hermes_next_run_date_only_past")
            .file(jobs(json!({"enabled": true, "last_status": "ok", "next_run_at": "2001-06-01"}))),
        status("status_hermes_next_run_with_fraction")
            .file(jobs(json!({"enabled": true, "last_status": "ok", "next_run_at": "2099-06-01T00:00:00.123456+09:00"}))),
        status("status_hermes_next_run_a_number")
            .file(jobs(json!({"enabled": true, "last_status": "ok", "next_run_at": 5}))),
        status("status_hermes_values_print_as_python_does")
            .file(jobs(json!({"enabled": true, "state": 7, "last_status": "ok", "last_run_at": "2026-12-01T09:00:00+09:00", "last_error": "", "script": ["a"], "next_run_at": "2099-01-01T00:00:00+09:00"}))),
        status("status_hermes_second_job_of_the_name_is_ignored").file(file(
            ".hermes/cron/jobs.json",
            &json!({"jobs": [
                {"name": "codex-memory-ingest-worker", "enabled": false, "state": "first"},
                {"name": "codex-memory-ingest-worker", "enabled": true, "state": "second"}
            ]})
            .to_string(),
        )),
        status("status_hermes_jobs_file_is_not_json")
            .host_loaded()
            .file(file(".hermes/cron/jobs.json", "{nope")),
        status("status_hermes_jobs_file_is_empty")
            .host_loaded()
            .file(file(".hermes/cron/jobs.json", "")),
        status("status_hermes_jobs_file_is_a_list")
            .host_loaded()
            .file(file(".hermes/cron/jobs.json", "[1]")),
        status("status_hermes_jobs_is_not_a_list")
            .host_loaded()
            .file(file(".hermes/cron/jobs.json", r#"{"jobs": 5}"#)),
        status("status_hermes_a_job_is_not_an_object")
            .host_loaded()
            .file(file(".hermes/cron/jobs.json", r#"{"jobs": [5]}"#)),
        status("status_hermes_job_name_is_not_text")
            .host_loaded()
            .file(file(".hermes/cron/jobs.json", r#"{"jobs": [{"name": 5}]}"#)),
        // --- the newest note ---
        status("status_note_none_when_no_wiki_dir").host_loaded(),
        status("status_note_wiki_dir_without_codex_notes")
            .host_loaded()
            .file(note("wiki-1.md", &front("claude-abc"), 100.0)),
        status("status_note_newest_codex_wins")
            .host_loaded()
            .file(note("wiki-1.md", &front("codex-old"), 900.0))
            .file(note("wiki-2.md", &front("codex-new"), 100.0))
            .file(note("wiki-3.md", &front("claude-newer"), 10.0))
            .file(note("wiki-4.md", &front("codex-mid"), 500.0)),
        status("status_note_rollout_session_counts")
            .host_loaded()
            .file(note("wiki-1.md", &front("codex-rollout-2026-12-01T10-00-00-abc"), 100.0)),
        status("status_note_id_in_quotes")
            .host_loaded()
            .file(note("wiki-1.md", "---\nomb_session_id: \"codex-q1\"\n---\n", 100.0))
            .file(note("wiki-2.md", "---\nomb_session_id: 'codex-q2'\n---\n", 200.0)),
        status("status_note_bom_and_crlf")
            .host_loaded()
            .file(note("wiki-1.md", "\u{feff}---\r\nid: x\r\nomb_session_id: codex-bom\r\n---\r\nbody\r\n", 100.0)),
        status("status_note_lone_cr_line_ends")
            .host_loaded()
            .file(note("wiki-1.md", "---\romb_session_id: codex-cr\r---\rbody", 100.0)),
        status("status_note_fence_with_trailing_spaces")
            .host_loaded()
            .file(note("wiki-1.md", "---  \nomb_session_id: codex-sp  \n--- \nbody", 100.0)),
        status("status_note_without_the_closing_fence")
            .host_loaded()
            .file(note("wiki-1.md", "---\nomb_session_id: codex-open\nbody", 100.0)),
        status("status_note_id_only_in_the_body")
            .host_loaded()
            .file(note("wiki-1.md", "---\nid: x\n---\nomb_session_id: codex-body\n", 100.0)),
        status("status_note_without_frontmatter")
            .host_loaded()
            .file(note("wiki-1.md", "omb_session_id: codex-bare\n", 100.0)),
        status("status_note_empty_file")
            .host_loaded()
            .file(note("wiki-1.md", "", 100.0)),
        status("status_note_id_empty")
            .host_loaded()
            .file(note("wiki-1.md", "---\nomb_session_id:\n---\n", 100.0)),
        status("status_note_id_with_a_colon")
            .host_loaded()
            .file(note("wiki-1.md", "---\nomb_session_id: codex-a:b\n---\n", 100.0)),
        status("status_note_first_key_wins")
            .host_loaded()
            .file(note("wiki-1.md", "---\nomb_session_id: codex-one\nomb_session_id: codex-two\n---\n", 100.0)),
        status("status_note_indented_key_is_not_the_key")
            .host_loaded()
            .file(note("wiki-1.md", "---\n  omb_session_id: codex-ind\n---\n", 100.0)),
        status("status_note_not_a_wiki_file")
            .host_loaded()
            .file(note("other.md", &front("codex-x"), 100.0))
            .file(note("wiki-1.txt", &front("codex-y"), 100.0))
            .file(note(".wiki-hidden.md", &front("codex-z"), 100.0)),
        status("status_note_vault_dir_from_boring_home")
            .host_loaded()
            .env("BORING_VAULT_DIR", "")
            .env("BORING_HOME", "$HOME/bh")
            .file(aged("bh/vault/wiki/wiki-1.md", &front("codex-bh"), 100.0)),
        status("status_note_vault_dir_with_a_trailing_slash")
            .host_loaded()
            .env("BORING_VAULT_DIR", "$HOME/vault/")
            .file(note("wiki-1.md", &front("codex-sl"), 100.0)),
        status("status_note_with_a_replacement_character")
            .host_loaded()
            .file(aged(
                "vault/wiki/wiki-1.md",
                "---\nomb_session_id: codex-\u{fffd}\n---\n",
                100.0,
            )),
        // --- the event ---
        strict("status_event_failed_when_strict_and_not_ready").file(long_session("a1", 5000.0)),
        status("status_event_sink_down")
            .host_loaded()
            .file(long_session("a1", 5000.0))
            .script(json!({"events": {"status": 500}})),
        status("status_event_door_down")
            .host_loaded()
            .file(long_session("a1", 5000.0))
            .dead_door(),
        // --- settings errors ---
        status("status_settings_error").env("COLLECT_WINDOW_HOURS", "soon"),
        status("status_boring_json_broken").boring_json("{nope"),
        strict("status_strict_settings_error").env("COLLECT_LIMIT", "many"),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_codex_status_answers_like_the_python_one() {
    let all = status_scenes();
    assert!(all.len() >= 85, "{} scenes", all.len());
    check(all).await;
}

/// `--strict` without `--status` is a usage error in both: exit 2, nothing on stdout, nothing
/// queued. The usage text is argparse's and clap's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn strict_without_status_is_a_usage_error() {
    let (engine, door, dead) = super::fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let scene = codex("strict_alone")
        .args(&["--strict"])
        .file(long_session("a1", 5000.0));
    let (py, rs) = super::both(&scene, &engine, &door, &dead, work.path()).await;
    assert_eq!(
        (py.code, rs.code),
        (2, 2),
        "{:?} {:?}",
        py.stderr,
        rs.stderr
    );
    assert_eq!(py.stdout, rs.stdout);
    assert_eq!(py.requests, rs.requests);
    assert_eq!(
        super::masked_files(&py.files),
        super::masked_files(&rs.files)
    );
    assert!(rs.stderr.contains("--status"), "{:?}", rs.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_codex_collector_answers_like_the_python_one() {
    let all = codex_scenes();
    assert!(all.len() >= 90, "{} scenes", all.len());
    check(all).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_claude_collector_answers_like_the_python_one() {
    let all = claude_scenes();
    assert!(all.len() >= 40, "{} scenes", all.len());
    check(all).await;
}

// ---------------------------------------------------------------------------------------------
// Where Rust is deliberately not Python. Each of these is a fault of the Python collector that the
// owner's standing rule (「버그까지 고친 옳은 답」) says to correct, not copy. Python's side is run
// too, so the table in the commit message is measured and not remembered.
// ---------------------------------------------------------------------------------------------

async fn pair(scene: Scene) -> (super::Out, super::Out) {
    let (engine, door, dead) = super::fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    super::both(&scene, &engine, &door, &dead, work.path()).await
}

fn queued(out: &super::Out, sid: &str) -> bool {
    out.files.contains_key(&format!("queue/{sid}.json"))
}

fn session_bytes(sid: &str, ago: f64, tail: &[u8]) -> File {
    let mut bytes = body(
        &session(sid, ago, &long_rows())
            .body
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
    )
    .into_bytes();
    bytes.extend_from_slice(tail);
    aged(&format!("{SESSIONS}/{sid}.jsonl"), "", ago).raw(&bytes)
}

/// A lock file that does not read as a lock, older than the TTL. Python never expires it: it reads
/// it as "no lock", fails to create its own and answers "lost race" for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreadable_lock_older_than_the_ttl_expires() {
    for (name, text) in [
        ("garbage", "garbage"),
        ("empty", ""),
        ("start_unreadable", "$ALIVE_PID\nh\nsoon\nhost\n"),
    ] {
        let scene = codex("unreadable_old_lock")
            .file(long_session("a1", 5000.0))
            .file(aged(&format!("{MARKS}/codex-collector.lock"), text, 5000.0));
        let (py, rs) = pair(scene).await;
        assert!(
            !queued(&py, "codex-a1"),
            "{name}: python queued {:?}",
            py.stdout
        );
        assert!(
            py.stdout.contains("lost race") || py.stderr.contains("lost race"),
            "{name}: {:?}",
            py.stdout
        );
        assert_eq!(rs.code, 0, "{name}: {:?}", rs.stderr);
        assert!(
            queued(&rs, "codex-a1"),
            "{name}: {:?} {:?}",
            rs.stdout,
            rs.stderr
        );
        assert!(
            rs.stderr.contains("reclaiming stale collector lock"),
            "{name}: {:?}",
            rs.stderr
        );
        assert!(
            !rs.files.contains_key("codex-collector.lock"),
            "{name}: lock left behind"
        );
    }
}

/// The lock file is made whole before it exists: the collector asks the host name (a process that
/// can be killed, or slow) while there is still no file at the lock path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lock_is_not_a_file_while_the_host_name_is_asked() {
    let scene = codex("lock_gap").file(long_session("a1", 5000.0)).env(
        "STUB_UNAME_LOCK",
        "$HOME/.cache/boring-distill/codex-collector.lock",
    );
    let (_, rs) = pair(scene).await;
    assert_eq!(rs.code, 0, "{:?}", rs.stderr);
    assert_eq!(
        rs.files
            .get("codex-collector.lock.seen")
            .and_then(Value::as_str),
        Some("absent\n"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
    // And the other implementation can still read what was written: the same four lines.
    assert!(
        rs.locks.iter().flatten().all(|l| l.lines().count() == 4),
        "{:?}",
        rs.locks
    );
}

/// A session some other collector finished between this one's walk and its lock is not queued
/// twice (the stub `uname` leaves its done marker at the moment the lock is being taken).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_finished_while_waiting_for_the_lock_is_not_queued_again() {
    let racing = codex("race_marked").file(long_session("a1", 5000.0)).env(
        "STUB_UNAME_TOUCH",
        "$HOME/.cache/boring-distill/codex-a1.ts",
    );
    let (_, rs) = pair(racing).await;
    assert_eq!(rs.code, 0, "{:?}", rs.stderr);
    assert!(
        !queued(&rs, "codex-a1"),
        "queued twice: {:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
    assert!(rs.stdout.contains("nothing to do"), "{:?}", rs.stdout);
    // The control: nobody finished it, so it is queued.
    let (_, rs) = pair(codex("race_control").file(long_session("a1", 5000.0))).await;
    assert!(
        queued(&rs, "codex-a1"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
}

/// No `kill` to ask whether a lock's holder lives: the holder counts as alive until the TTL. Python
/// asks the kernel and cannot be in this position.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_kill_command_a_live_looking_lock_waits_for_the_ttl() {
    let scene = codex("no_kill")
        .env("PATH", "/nonexistent")
        .file(long_session("a1", 5000.0))
        .file(lock("$DEAD_PID", "other-host", "host", 10.0, 10.0));
    let (_, rs) = pair(scene).await;
    assert_eq!(rs.code, 0, "{:?}", rs.stderr);
    assert!(!queued(&rs, "codex-a1"));
    assert!(
        rs.stdout.contains("locked by") || rs.stderr.contains("locked by"),
        "{:?} {:?}",
        rs.stdout,
        rs.stderr
    );
    assert!(
        rs.files.contains_key("codex-collector.lock"),
        "the other holder's lock was deleted"
    );
}

/// `kill -0` that fails with words it does not know is not an answer: the holder counts as alive.
/// Only "No such process" is a holder that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill_that_says_something_odd_is_not_a_dead_holder() {
    let held = |name: &'static str, message: &str| {
        codex(name)
            .env("STUB_KILL_MSG", message)
            .file(long_session("a1", 5000.0))
            .file(lock("$DEAD_PID", "other-host", "host", 10.0, 10.0))
    };
    let (_, rs) = pair(held("kill_odd", "kill: something went wrong")).await;
    assert_eq!(rs.code, 0, "{:?}", rs.stderr);
    assert!(
        !queued(&rs, "codex-a1"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
    assert!(
        rs.stdout.contains("locked by") || rs.stderr.contains("locked by"),
        "{:?}",
        rs.stdout
    );
    // The control: the same words a real `kill` uses for a process that is gone take the lock over.
    let (_, rs) = pair(held("kill_gone", "kill: 1: No such process")).await;
    assert!(queued(&rs, "codex-a1"), "{:?} {:?}", rs.stdout, rs.stderr);
}

/// What a hook that dies (a panic in it) does to a collector run: that session fails with a retry
/// mark, the sessions behind it are still collected, the run ends 1. A panic is a bug, but a bug in
/// one session must not stop the other sessions or be read as a success.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hook_that_panics_fails_its_session_and_not_the_batch() {
    let scene = codex("codex_panic")
        .env("COLLECT_LIMIT", "2")
        .env("DRUDGE_TEST_PANIC_HOOK", "boom")
        .file(long_session("boom", 4000.0))
        .file(long_session("good", 6000.0));
    let (_, rs) = pair(scene).await;
    assert_eq!(rs.code, 1, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(
        rs.stdout.contains("fail  boom") && rs.stdout.contains("ok  good"),
        "{:?}",
        rs.stdout
    );
    assert!(
        rs.files.contains_key("codex-boom.retry"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
    assert!(queued(&rs, "codex-good"));
    let scene = claude("claude_panic")
        .env("COLLECT_LIMIT", "2")
        .env("DRUDGE_TEST_PANIC_HOOK", "boom")
        .file(csession("-a", "boom", 4000.0))
        .file(csession("-b", "good", 6000.0));
    let (_, rs) = pair(scene).await;
    assert_eq!(rs.code, 1, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(
        rs.stdout.contains("fail  -a") && rs.stdout.contains("ok  -b"),
        "{:?}",
        rs.stdout
    );
    assert!(
        rs.files.contains_key("boom.retry"),
        "a panicked claude hook leaves no retry marker: {:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
    assert!(queued(&rs, "good"));
}

/// A session that goes wrong outside its hook (the file is gone between the walk and the run) is
/// marked for retry like one that goes wrong inside it, and the batch goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_that_vanishes_before_its_run_is_marked_and_the_batch_goes_on() {
    let scene = codex("vanishes")
        .env("COLLECT_LIMIT", "2")
        .env("STUB_UNAME_REMOVE", &format!("$HOME/{SESSIONS}/gone.jsonl"))
        .file(long_session("gone", 4000.0))
        .file(long_session("good", 6000.0));
    let (_, rs) = pair(scene).await;
    assert_eq!(rs.code, 1, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(
        rs.files.contains_key("codex-gone.retry"),
        "{:?} {:?}",
        rs.files.keys().collect::<Vec<_>>(),
        rs.stderr
    );
    assert!(queued(&rs, "codex-good"), "{:?}", rs.stdout);
}

/// Each session's line is said when it happens: a run that is cut off after the first session
/// has told what it finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cut_off_run_has_already_said_what_it_finished() {
    let scene = codex("cut_off")
        .env("COLLECT_LIMIT", "2")
        .env("DRUDGE_TEST_EXIT_AFTER_FIRST", "1")
        .file(long_session("first", 4000.0))
        .file(long_session("second", 6000.0));
    let (_, rs) = pair(scene).await;
    assert_eq!(rs.code, 9, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(rs.stdout.contains("ok  first"), "{:?}", rs.stdout);
    assert!(!rs.stdout.contains("second"), "{:?}", rs.stdout);
}

/// A session that cannot be read is a dead letter on the fifth try and not before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_fourth_unreadable_try_is_still_a_retry() {
    let unreadable = || {
        aged(
            &format!("{SESSIONS}/bad.jsonl"),
            &body(&long_rows()),
            4000.0,
        )
        .mode(0o000)
    };
    let scene =
        codex("fourth_try")
            .file(unreadable())
            .file(mark("codex-bad", "retry", "1.0\n3", 3600.0));
    let (_, rs) = pair(scene).await;
    assert!(
        rs.files["codex-bad.retry"]
            .as_str()
            .unwrap()
            .ends_with("\n4"),
        "{:?}",
        rs.files
    );
    assert!(
        !rs.files.contains_key("codex-bad.dead"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
}

/// A session that cannot be read steps aside (a retry marker with its reason) and the sessions
/// behind it are still collected. Python exits 1 with no marker and takes the same session first
/// on every run after, so it never gets past it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_that_cannot_be_read_steps_aside() {
    let cases: Vec<(&str, File)> = vec![
        (
            "no_permission",
            aged(
                &format!("{SESSIONS}/bad.jsonl"),
                &body(&long_rows()),
                4000.0,
            )
            .mode(0o000),
        ),
        (
            "null_first_row",
            aged(
                &format!("{SESSIONS}/bad.jsonl"),
                &format!("null\n{}", body(&long_rows())),
                4000.0,
            ),
        ),
    ];
    for (name, bad) in cases {
        let scene = codex("unreadable")
            .env("COLLECT_LIMIT", "2")
            .file(bad)
            .file(long_session("good", 6000.0));
        let (py, rs) = pair(scene).await;
        let retry = |o: &super::Out| o.files.keys().any(|k| k == "codex-bad.retry");
        assert!(
            !retry(&py),
            "{name}: python marked it {:?}",
            py.files.keys().collect::<Vec<_>>()
        );
        assert_eq!(rs.code, 1, "{name}: {:?} {:?}", rs.stdout, rs.stderr);
        assert!(
            retry(&rs),
            "{name}: no marker {:?} {:?}",
            rs.files.keys().collect::<Vec<_>>(),
            rs.stderr
        );
        assert!(
            queued(&rs, "codex-good"),
            "{name}: the next session was not collected {:?}",
            rs.stdout
        );
        let marker = rs.files["codex-bad.retry"].as_str().unwrap();
        // The marker holds the clock and the attempt count; the reason is in what is said.
        assert!(marker.ends_with("\n1"), "{name}: {marker:?}");
        assert!(
            rs.stderr.contains("crashed:") && rs.stderr.contains("marked for retry"),
            "{name}: {:?}",
            rs.stderr
        );
        assert!(
            rs.stdout.contains("fail  bad") && rs.stdout.contains("ok  good"),
            "{name}: {:?}",
            rs.stdout
        );
    }
}

/// One character cut in two in the middle of a transcript is one unreadable line, skipped and
/// counted like any other; Python's text mode loses the whole session over it, and a dead letter is
/// the end of it. Only a file that cannot be read at all is a failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cut_character_costs_one_line_not_the_session() {
    let scene = codex("cut_character").file(session_bytes("cut", 4000.0, &[0xEA, 0xB0, b'\n']));
    let (py, rs) = pair(scene).await;
    assert_eq!(py.code, 1, "{:?}", py.stderr);
    assert_eq!(rs.code, 0, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(
        queued(&rs, "codex-cut"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
    assert!(
        rs.stderr.contains("skipped 1 unreadable"),
        "{:?}",
        rs.stderr
    );
    assert!(!rs.files.contains_key("codex-cut.retry") && !rs.files.contains_key("codex-cut.dead"));
}

/// The same cut at the very end, with no line end after it, is a write that has not finished (C-PORT-S8-2b
/// B5): the session is not queued and not done, it is retried, and the batch goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_character_cut_at_the_very_end_is_read_again() {
    let scene = codex("cut_character_end").file(session_bytes("cut", 4000.0, &[0xEA, 0xB0]));
    let (py, rs) = pair(scene).await;
    assert_eq!(py.code, 1, "{:?}", py.stderr);
    assert_eq!(rs.code, 0, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(
        !queued(&rs, "codex-cut") && !rs.files.contains_key("codex-cut.ts"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
    assert!(
        rs.files["codex-cut.retry"]
            .as_str()
            .unwrap()
            .ends_with("\n1"),
        "{:?}",
        rs.files
    );
    assert!(rs.stderr.contains("read again later"), "{:?}", rs.stderr);
}

/// The same for a Claude session: no permission is a retry mark and the next session goes on;
/// Python exits 1 with no marker and is stuck on it for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claude_session_that_cannot_be_read_steps_aside() {
    let scene = claude("claude_unreadable")
        .env("COLLECT_LIMIT", "2")
        .file(csession("-a", "bad", 4000.0).mode(0o000))
        .file(csession("-b", "good", 6000.0));
    let (py, rs) = pair(scene).await;
    assert!(
        !py.files.contains_key("bad.retry"),
        "{:?}",
        py.files.keys().collect::<Vec<_>>()
    );
    assert_eq!(rs.code, 1, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(
        rs.files.contains_key("bad.retry"),
        "{:?} {:?}",
        rs.files.keys().collect::<Vec<_>>(),
        rs.stderr
    );
    assert!(
        queued(&rs, "good"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
    assert!(
        rs.stdout.contains("fail  -a") && rs.stdout.contains("ok  -b"),
        "{:?}",
        rs.stdout
    );
    // The fifth try is a dead letter.
    let fifth = claude("claude_unreadable_fifth")
        .file(csession("-a", "bad", 4000.0).mode(0o000))
        .file(mark("bad", "retry", "1.0\n4", 3600.0));
    let (_, rs) = pair(fifth).await;
    assert!(
        rs.files.contains_key("bad.dead"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
}

/// A first row whose payload is `null` (the hook itself reads that as an empty payload): Python's
/// walk dies on it with the whole run, Rust's walk goes on and the session is collected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_null_payload_in_the_header_does_not_stop_the_walk() {
    let scene = codex("null_payload")
        .env("COLLECT_LIMIT", "2")
        .file(aged(
            &format!("{SESSIONS}/odd.jsonl"),
            &format!(
                "{}\n{}",
                json!({"type": "session_meta", "payload": null}),
                body(&long_rows())
            ),
            4000.0,
        ))
        .file(long_session("good", 6000.0));
    let (py, rs) = pair(scene).await;
    assert_eq!(py.code, 1, "{:?}", py.stderr);
    assert!(!queued(&py, "codex-good"));
    assert_eq!(rs.code, 0, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(
        queued(&rs, "codex-odd") && queued(&rs, "codex-good"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
}

/// After the fifth failed attempt the unreadable session is a dead letter, which `--strict` says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreadable_session_ends_as_a_dead_letter_that_strict_reports() {
    let scene = codex("unreadable_fifth")
        .file(
            aged(
                &format!("{SESSIONS}/bad.jsonl"),
                &body(&long_rows()),
                4000.0,
            )
            .mode(0o000),
        )
        .file(mark("codex-bad", "retry", "1.0\n4", 3600.0));
    let (_, rs) = pair(scene).await;
    assert_eq!(rs.code, 1, "{:?}", rs.stderr);
    assert!(
        rs.files.contains_key("codex-bad.dead"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
    assert!(!rs.files.contains_key("codex-bad.retry"));
    let strict_scene = strict("unreadable_dead").host_loaded().file(mark(
        "codex-bad",
        "dead",
        "1.0\n5\nunreadable transcript: UnicodeDecodeError",
        100.0,
    ));
    let (_, rs) = pair(strict_scene).await;
    assert_eq!(rs.code, 1, "{:?}", rs.stdout);
    assert!(rs.stdout.contains("dead_letter=1"), "{:?}", rs.stdout);
}

/// A session folder that is not there (or not a folder) is not "no sessions": `--strict` is red
/// and names it. The plain collector keeps its exit code and says why. Python says nothing of it
/// to `--strict` and exits 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_folder_that_cannot_be_walked_is_not_measured() {
    // The violation: Codex is there (`~/.codex`) and its session folder is not. `strict()` brings
    // a folder; these scenes have none.
    let bare = |name: &'static str| {
        codex(name)
            .args(&["--status", "--strict"])
            .host_loaded()
            .file(file(".codex/config.toml", ""))
    };
    // Not applicable: no `~/.codex` at all is a machine without Codex, green with an info line.
    let (_, rs) = pair(
        codex("no_codex_at_all")
            .args(&["--status", "--strict"])
            .host_loaded(),
    )
    .await;
    assert_eq!(rs.code, 0, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(rs.stdout.contains("not_applicable"), "{:?}", rs.stdout);
    assert!(!rs.stdout.contains("readiness_issue"), "{:?}", rs.stdout);
    // And without any scheduler loaded: still nothing to judge on a machine without Codex.
    let (_, rs) = pair(codex("no_codex_no_worker").args(&["--status", "--strict"])).await;
    assert_eq!(rs.code, 0, "{:?} {:?}", rs.stdout, rs.stderr);
    // The sessions folder itself with no permission: red, and it says it cannot be read.
    let (_, rs) = pair(
        bare("top_folder_no_permission")
            .file(file(".codex/sessions/.keep", ""))
            .dir_mode(".codex/sessions", 0o000),
    )
    .await;
    assert_eq!(rs.code, 1, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(rs.stdout.contains("cannot be read"), "{:?}", rs.stdout);
    // An unreadable folder under the sessions folder hides its sessions: red, naming it.
    let hidden = |name: &'static str| {
        strict(name)
            .host_loaded()
            .file(long_session("a1", 5000.0))
            .file(aged(
                ".codex/sessions/2025/old.jsonl",
                &body(&long_rows()),
                9000.0,
            ))
            .dir_mode(".codex/sessions/2025", 0o000)
    };
    let (_, rs) = pair(hidden("hidden_subfolder")).await;
    assert_eq!(rs.code, 1, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(
        rs.stdout.contains("not measured") && rs.stdout.contains("sessions/2025"),
        "{:?}",
        rs.stdout
    );
    // The plain collector goes on with what it can read and says what it could not.
    let (_, rs) = pair(
        codex("hidden_subfolder_collect")
            .file(long_session("a1", 5000.0))
            .file(aged(
                ".codex/sessions/2025/old.jsonl",
                &body(&long_rows()),
                9000.0,
            ))
            .dir_mode(".codex/sessions/2025", 0o000),
    )
    .await;
    assert_eq!(rs.code, 0, "{:?}", rs.stderr);
    assert!(
        queued(&rs, "codex-a1"),
        "{:?}",
        rs.files.keys().collect::<Vec<_>>()
    );
    assert!(
        rs.stderr.contains("sessions/2025") && rs.stderr.contains("cannot be read"),
        "{:?}",
        rs.stderr
    );
    let (py, rs) = pair(bare("no_folder_strict")).await;
    assert_eq!(py.code, 0, "{:?}", py.stdout);
    assert_eq!(rs.code, 1, "{:?} {:?}", rs.stdout, rs.stderr);
    assert!(rs.stdout.contains("readiness_issue"), "{:?}", rs.stdout);
    assert!(
        rs.stdout.contains(".codex/sessions") || rs.stdout.contains("<HOME>/.codex/sessions"),
        "{:?}",
        rs.stdout
    );
    assert!(rs.stdout.contains("not found"), "{:?}", rs.stdout);
    // Not a folder.
    let (_, rs) = pair(bare("file_not_folder").file(file(".codex/sessions", "x"))).await;
    assert_eq!(rs.code, 1, "{:?}", rs.stdout);
    assert!(rs.stdout.contains("is not a directory"), "{:?}", rs.stdout);
    // The plain status still answers 0 without strict.
    let (_, rs) = pair(
        codex("no_folder_plain_status")
            .args(&["--status"])
            .file(file(".codex/config.toml", "")),
    )
    .await;
    assert_eq!(rs.code, 0, "{:?}", rs.stdout);
    assert!(rs.stdout.contains("readiness_issue"), "{:?}", rs.stdout);
    // The plain collector keeps its exit code and says which folder.
    let (py, rs) = pair(codex("no_folder_collect")).await;
    assert_eq!((py.code, rs.code), (0, 0));
    assert!(
        rs.stderr.contains("source dir not found") && rs.stderr.contains(".codex/sessions"),
        "{:?}",
        rs.stderr
    );
    // The control: a folder is there and everything else is in order, so strict is green.
    let (py, rs) = pair(
        strict("folder_control")
            .host_loaded()
            .file(long_session("a1", 5000.0)),
    )
    .await;
    assert_eq!(
        (py.code, rs.code),
        (0, 0),
        "{:?} {:?}",
        py.stdout,
        rs.stdout
    );
    assert!(!rs.stdout.contains("readiness_issue"), "{:?}", rs.stdout);
}
