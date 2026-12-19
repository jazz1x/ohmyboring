//! `drudge hook distill` against `agents/claude-code/distill-session.py` (C-PORT-S8-1 AC1).
//!
//! Each scene builds the same HOME twice — transcript, ledger, markers, queue — and runs the Python
//! hook and the Rust hook against one fake engine. What must be identical: the exit code, stderr
//! (free-text tails of exceptions and of the HTTP library aside), the requests the engine got, the
//! ledger file afterwards, the event spool, the queue files byte for byte (the enqueue time masked)
//! and the marker files. The one intended difference — an unreadable transcript row — is AC6 and
//! lives in its own test below, not in these scenes.

#![allow(
    clippy::assigning_clones,
    clippy::case_sensitive_file_extension_comparisons,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use super::{Engine, answer, git, mask_clocks, read_jsonl};
use axum::Router;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn ko(n: usize) -> String {
    "가나다라마바사아자차카타파하"
        .chars()
        .cycle()
        .take(n)
        .collect()
}

fn epoch(stamp: &str) -> f64 {
    chrono::DateTime::parse_from_rfc3339(stamp)
        .unwrap()
        .timestamp() as f64
}

fn row(role: &str, text: &str, stamp: &str) -> String {
    json!({"type": role, "timestamp": stamp, "message": {"role": role, "content": text}})
        .to_string()
}

fn row_of(role: &str, text: &str, stamp: &str) -> String {
    row(role, text, stamp)
}

/// Four turns, two minutes apart, long enough to queue on their own and on their tail.
fn long_rows() -> Vec<String> {
    vec![
        row(
            "user",
            &format!("처음 요청 {}", ko(700)),
            "2026-12-01T10:00:00Z",
        ),
        row(
            "assistant",
            &format!("처음 답 {}", ko(700)),
            "2026-12-01T10:00:30Z",
        ),
        row(
            "user",
            &format!("두번째 요청 {}", ko(700)),
            "2026-12-01T10:01:00Z",
        ),
        row(
            "assistant",
            &format!("두번째 답 {}", ko(700)),
            "2026-12-01T10:01:30Z",
        ),
    ]
}

fn one_user_turn(chars: usize) -> Vec<String> {
    // "[user] " is seven characters of the extracted text.
    vec![row("user", &ko(chars - 7), "2026-12-01T10:00:00Z")]
}

#[derive(Clone)]
enum Mtime {
    At(f64),
    Ago(f64),
}

#[derive(Clone, Default)]
enum Cwd {
    #[default]
    Plain,
    Remote(&'static str),
    Worktree,
    Empty,
}

#[derive(Clone)]
struct Scene {
    name: &'static str,
    event: &'static str,
    sid: &'static str,
    rows: Option<Vec<String>>,
    cwd: Cwd,
    ledger: Vec<String>,
    ledger_raw: Option<String>,
    markers: Vec<(&'static str, Mtime, Option<&'static str>)>,
    queue_seed: Option<String>,
    keep_seed_link: bool,
    env: Vec<(&'static str, &'static str)>,
    script: Value,
    dead_door: bool,
    stdin: Option<String>,
    boring_json: Option<&'static str>,
}

fn scene(name: &'static str) -> Scene {
    Scene {
        name,
        event: "SessionEnd",
        sid: "s-main",
        rows: Some(long_rows()),
        cwd: Cwd::Plain,
        ledger: Vec::new(),
        ledger_raw: None,
        markers: Vec::new(),
        queue_seed: None,
        keep_seed_link: false,
        env: Vec::new(),
        script: json!({}),
        dead_door: false,
        stdin: None,
        boring_json: None,
    }
}

impl Scene {
    fn event(mut self, e: &'static str) -> Self {
        self.event = e;
        self
    }
    fn sid(mut self, s: &'static str) -> Self {
        self.sid = s;
        self
    }
    fn rows(mut self, r: Vec<String>) -> Self {
        self.rows = Some(r);
        self
    }
    fn no_transcript(mut self) -> Self {
        self.rows = None;
        self
    }
    fn cwd(mut self, c: Cwd) -> Self {
        self.cwd = c;
        self
    }
    fn ledger(mut self, l: Vec<String>) -> Self {
        self.ledger = l;
        self
    }
    fn ledger_raw(mut self, text: &str) -> Self {
        self.ledger_raw = Some(text.to_owned());
        self
    }
    fn marker(mut self, suffix: &'static str, at: Mtime) -> Self {
        self.markers.push((suffix, at, None));
        self
    }
    fn marker_body(mut self, suffix: &'static str, at: Mtime, body: &'static str) -> Self {
        self.markers.push((suffix, at, Some(body)));
        self
    }
    fn queue(mut self, seed: &str) -> Self {
        self.queue_seed = Some(seed.to_owned());
        self
    }
    fn env(mut self, k: &'static str, v: &'static str) -> Self {
        self.env.push((k, v));
        self
    }
    fn script(mut self, s: Value) -> Self {
        self.script = s;
        self
    }
    fn dead_door(mut self) -> Self {
        self.dead_door = true;
        self
    }
    fn stdin(mut self, s: &str) -> Self {
        self.stdin = Some(s.to_owned());
        self
    }
    fn boring_json(mut self, s: &'static str) -> Self {
        self.boring_json = Some(s);
        self
    }
}

const PHRASE: &str = "alpha beta gamma delta epsilon zeta eta theta";

fn hit(src: &str) -> Value {
    json!({"src": src, "path": format!("/vault/wiki/{src}"), "phrases": [PHRASE]})
}

/// A ledger row for session `sid` handing over `src`, `ts` seconds since the epoch.
fn ledger_row(sid: &str, ts: f64, srcs: &[&str]) -> String {
    json!({"session_id": sid, "ts": ts, "prompt_words": ["how", "do", "i"],
           "hits": srcs.iter().map(|s| hit(s)).collect::<Vec<_>>(),
           "controls": [hit("wiki-9999.md")]})
    .to_string()
}

fn using_rows(text: &str) -> Vec<String> {
    let mut rows = long_rows();
    rows.push(row("assistant", text, "2026-12-01T10:02:00Z"));
    rows
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn scenes() -> Vec<Scene> {
    let t0 = epoch("2026-12-01T10:00:45Z");
    let used = using_rows(&format!("per wiki-1603 we reuse {PHRASE} here"));
    let fresh = || ledger_row("s-main", now() - 100.0, &["wiki-1603.md"]);
    vec![
        scene("session_end_long"),
        scene("precompact_long").event("PreCompact"),
        scene("backfill_event").event("Backfill"),
        scene("throttle_inside").event("PreCompact").marker("ts", Mtime::Ago(60.0)),
        scene("throttle_outside").event("PreCompact").marker("ts", Mtime::Ago(3600.0)),
        scene("session_end_ignores_throttle").marker("ts", Mtime::Ago(60.0)),
        scene("throttle_env_one_minute")
            .event("PreCompact")
            .env("DISTILL_THROTTLE_MIN", "1")
            .marker("ts", Mtime::Ago(90.0)),
        scene("skip_env_session_end").env("BORING_DISTILL_SKIP", "1").ledger(vec![fresh()]).rows(used.clone()),
        scene("skip_env_precompact").event("PreCompact").env("BORING_DISTILL_SKIP", "1"),
        scene("skip_env_other_value_is_not_skip").env("BORING_DISTILL_SKIP", "true"),
        scene("no_mark_too_short").rows(one_user_turn(300)).env("BORING_DISTILL_NO_MARK", "1"),
        scene("too_short_marks_done").rows(one_user_turn(300)),
        scene("too_short_499_korean").rows(one_user_turn(499)),
        scene("exactly_500_korean").rows(one_user_turn(500)),
        scene("automated_run").rows(vec![
            row("user", "Review this change for security vulnerabilities in the diff", "2026-12-01T10:00:00Z"),
            row("assistant", &ko(700), "2026-12-01T10:00:30Z"),
        ]),
        scene("automated_phrase_mid_session").rows({
            let mut r = long_rows();
            r.push(row("user", "please review this change for security vulnerabilities", "2026-12-01T10:03:00Z"));
            r
        }),
        scene("tail_after_done_marker")
            .event("PreCompact")
            .marker("ts", Mtime::At(t0 + 0.123_456_789)),
        scene("done_marker_newer_than_every_row")
            .event("PreCompact")
            .marker("ts", Mtime::At(epoch("2026-12-02T00:00:00Z"))),
        scene("dead_with_a_new_user_turn").marker_body("dead", Mtime::At(t0), "1\n5\nboom"),
        scene("dead_with_assistant_only_tail").marker_body(
            "dead",
            Mtime::At(epoch("2026-12-01T10:01:10Z")),
            "1\n5\nboom",
        ),
        scene("dead_with_no_tail").marker_body("dead", Mtime::At(epoch("2026-12-02T00:00:00Z")), "1\n5\nboom"),
        scene("queued_item_carries_its_since")
            .event("PreCompact")
            .queue(&format!(
                r#"{{"session_id": "s-main", "agent": "claude-code", "origin": "personal", "repo": "", "text": "x", "enqueued_at": 1.5, "since": {t0}, "until": null}}"#
            ))
            .marker("ts", Mtime::At(epoch("2026-12-01T10:01:15Z"))),
        scene("queued_item_without_since_wins_over_the_marker")
            .event("PreCompact")
            .queue(r#"{"session_id": "s-main", "agent": "claude-code", "origin": "personal", "repo": "", "text": "x", "enqueued_at": 1.5, "since": null, "until": null}"#)
            .marker("ts", Mtime::At(t0)),
        scene("queue_file_is_garbage").event("PreCompact").queue("not json").marker("ts", Mtime::At(t0)),
        scene("queue_file_has_an_unknown_key")
            .event("PreCompact")
            .queue(r#"{"session_id": "s-main", "agent": "a", "origin": "o", "repo": "r", "text": "t", "extra": 1}"#)
            .marker("ts", Mtime::At(t0)),
        scene("queue_file_is_a_list").event("PreCompact").queue("[1]").marker("ts", Mtime::At(t0)),
        scene("engine_dead_with_a_use").dead_door().rows(used.clone()).ledger(vec![fresh()]),
        scene("consumption_5xx")
            .rows(used.clone())
            .ledger(vec![fresh()])
            .script(json!({"consumption": {"status": 500}})),
        scene("consumption_4xx")
            .rows(used.clone())
            .ledger(vec![fresh()])
            .script(json!({"consumption": {"status": 400}})),
        scene("events_5xx_spools")
            .rows(used.clone())
            .ledger(vec![fresh()])
            .script(json!({"events": {"status": 500}})),
        scene("no_transcript_file").no_transcript(),
        scene("stdin_not_json").stdin("not json"),
        scene("stdin_empty").stdin(""),
        scene("stdin_is_a_list").stdin("[1, 2]"),
        scene("stdin_without_transcript_path").stdin(r#"{"session_id": "s-main", "hook_event_name": "SessionEnd"}"#),
        scene("empty_session_id").sid(""),
        scene("odd_session_id_chars").sid("a/b c:é"),
        scene("git_remote_repo").cwd(Cwd::Remote("git@github.com:acme/tool.git")),
        scene("git_remote_other_org").cwd(Cwd::Remote("https://example.com/other/proj")),
        scene("git_worktree_without_remote").cwd(Cwd::Worktree),
        scene("plain_cwd_is_no_repo"),
        scene("empty_cwd").cwd(Cwd::Empty),
        scene("scored_used").rows(used.clone()).ledger(vec![fresh()]),
        scene("scored_used_precompact_does_not_score").event("PreCompact").rows(used.clone()).ledger(vec![fresh()]),
        scene("scored_used_spool_sink").rows(used.clone()).ledger(vec![fresh()]).env("BORING_EVENT_SINK", "spool"),
        scene("scored_unused").ledger(vec![fresh()]),
        scene("scored_contested_and_supersedes")
            .rows(using_rows(
                "wiki-1700 instead of wiki-1603. Also wiki-1603 is outdated for this.",
            ))
            .ledger(vec![ledger_row("s-main", now() - 100.0, &["wiki-1603.md", "wiki-1700.md"])]),
        scene("scored_recorded_sentence_is_not_use")
            .rows(using_rows(&format!("I saved wiki-1603 to the vault with {PHRASE}")))
            .ledger(vec![fresh()]),
        scene("scored_short_session_still_scored")
            .rows({
                let mut r = vec![row("user", "hi", "2026-12-01T10:00:00Z")];
                r.push(row("assistant", &format!("per wiki-1603 {PHRASE}"), "2026-12-01T10:00:30Z"));
                r
            })
            .ledger(vec![fresh()]),
        scene("ledger_keeps_other_sessions_and_prunes_aged")
            .ledger(vec![
                ledger_row("s-main", now() - 100.0, &["wiki-1603.md"]),
                ledger_row("s-other", now() - 100.0, &["wiki-1700.md"]),
                ledger_row("s-aged", now() - 20.0 * 86400.0, &["wiki-1800.md"]),
                "not json at all".to_owned(),
                json!({"ts": 1.0}).to_string(),
                ledger_row("s-aged-but-resumed", now() - 20.0 * 86400.0, &["wiki-1900.md"]),
                ledger_row("s-aged-but-resumed", now() - 1.0 * 86400.0, &["wiki-1900.md"]),
            ]),
        scene("ledger_garbage_lines_are_skipped")
            .rows(used.clone())
            .ledger(vec!["{oops".to_owned(), String::new(), "   ".to_owned(), fresh()]),
        scene("ledger_missing_still_says_session_end"),
        scene("resolution_env_invalid").rows(one_user_turn(300)).env("BORING_DISTILL_RESOLUTION", "  Bogus "),
        scene("resolution_env_valid_with_case").rows(one_user_turn(300)).env("BORING_DISTILL_RESOLUTION", " FORENSIC "),
        scene("throttle_env_not_a_number").env("DISTILL_THROTTLE_MIN", "abc"),
        scene("tool_arg_chars_env_not_a_number").env("CLAUDE_TOOL_ARG_CHARS", "x"),
        scene("boring_json_broken").boring_json("{not json").rows(one_user_turn(300)),
        scene("boring_json_note_lang_unknown").boring_json(r#"{"note_lang": "fr"}"#).rows(one_user_turn(300)),
        scene("markers_cleared_when_marked_done")
            .rows(one_user_turn(300))
            .marker_body("pending", Mtime::At(1.0), "p")
            .marker_body("retry", Mtime::At(1.0), "1.0\n2")
            .marker_body("dead", Mtime::At(1.0), "1.0\n5\nx"),
        scene("extraction_shapes").rows(vec![
            row("user", &format!("<command-name>/x</command-name> <command-args>do it {}</command-args>", ko(300)), "2026-12-01T10:00:00Z"),
            json!({"type":"user","isMeta":true,"timestamp":"2026-12-01T10:00:01Z","message":{"role":"user","content":"meta"}}).to_string(),
            json!({"type":"user","isCompactSummary":true,"timestamp":"2026-12-01T10:00:02Z","message":{"role":"user","content":"summary"}}).to_string(),
            row("user", "<system-reminder>x</system-reminder>", "2026-12-01T10:00:03Z"),
            row("user", "<task-notification>x</task-notification>", "2026-12-01T10:00:04Z"),
            json!({"type":"assistant","timestamp":"2026-12-01T10:00:05Z","message":{"role":"assistant","content":[
                {"type":"text","text":" first "},{"type":"text","text":"second"},{"type":"text"},
                {"type":"tool_use","name":"Bash","input":{"command":"ls -la","description":"list"}},
                {"type":"tool_use","name":"Edit","input":{"file_path":"/a/b.rs","old_string":"x"}},
                {"type":"tool_use","name":"Write","input":{"file_path":""}},
                {"type":"tool_use","name":"Read","input":{"file_path":"/a/c.rs"}},
                {"type":"tool_use","name":"TodoWrite","input":{"todos":[{"status":"pending","content":"a"},"x",{"content":"b"}]}},
                {"type":"image"}, "stray", 5
            ]}}).to_string(),
            "{broken line".to_owned(),
            String::new(),
            json!({"type":"system","message":{"role":"user","content":"role wins over type"},"timestamp":"2026-12-01T10:00:06Z"}).to_string(),
            row("assistant", &ko(300), "2026-12-01T10:00:07Z"),
        ]),
        scene("tool_argument_is_cut_at_200_characters_not_bytes").rows(vec![
            row("user", &ko(100), "2026-12-01T10:00:00Z"),
            json!({"type":"assistant","timestamp":"2026-12-01T10:00:05Z","message":{"role":"assistant","content":[
                {"type":"text","text":ko(300)},
                {"type":"tool_use","name":"Bash","input":{"command":ko(250)}},
                {"type":"tool_use","name":"Edit","input":{"file_path":format!("  {}  ", ko(150))}}
            ]}}).to_string(),
        ]),
        scene("rows_without_timestamps_with_a_done_marker")
            .event("PreCompact")
            .rows(vec![
                json!({"type":"user","message":{"role":"user","content":ko(600)}}).to_string(),
                json!({"type":"assistant","timestamp":"not a time","message":{"role":"assistant","content":ko(600)}}).to_string(),
            ])
            .marker("ts", Mtime::At(t0)),
        scene("iso_stamp_shapes").event("PreCompact").marker("ts", Mtime::At(t0)).rows(vec![
            row("user", &ko(300), "2026-12-01 10:00:00+00:00"),
            row("assistant", &ko(300), "2026-12-01T19:01:00+09:00"),
            row("user", &ko(300), "2026-12-01T10:02:00.5Z"),
            row("assistant", &ko(300), "20261201T100300Z"),
            row("user", &ko(300), "2026-12-01T10:04:00"),
        ]),
    ]
}

const PHRASE2: &str = "iota kappa lambda mu nu xi omicron pi";

fn two_hit_row(sid: &str, ts: f64) -> String {
    json!({"session_id": sid, "ts": ts, "prompt_words": ["how", "do", "i"],
           "hits": [hit("wiki-1603.md"),
                    {"src": "wiki-1700.md", "path": "/vault/wiki/wiki-1700.md", "phrases": [PHRASE2]}],
           "controls": [hit("wiki-9999.md")]})
    .to_string()
}

/// A ledger row whose prompt carried `words` and whose one hit is `wiki-1603.md` (phrase `PHRASE`).
fn prompted_row(words: &[&str]) -> String {
    json!({"session_id": "s-main", "ts": now() - 100.0, "prompt_words": words,
           "hits": [hit("wiki-1603.md")], "controls": []})
    .to_string()
}

/// Scoring inputs (the assistant's closing words against a fresh two-hit ledger row) and ledger
/// shapes for the prune, each as a SessionEnd of the same session.
fn scoring_scenes() -> Vec<Scene> {
    let row = || two_hit_row("s-main", now() - 100.0);
    let said =
        |name: &'static str, text: String| scene(name).rows(using_rows(&text)).ledger(vec![row()]);
    let long_reason = format!(
        "wiki-1700 instead of wiki-1603 because {}",
        "x ".repeat(300)
    );
    let many_sources = (0..60)
        .map(|i| format!("wiki-{}", 2000 + i))
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = vec![
        said("score_phrase_verbatim", format!("we do {PHRASE} now")),
        said("score_phrase_upper_case", format!("we do {} now", PHRASE.to_uppercase())),
        said("score_phrase_with_punctuation", format!("{}, then more", PHRASE.replace(' ', ", "))),
        said("score_phrase_across_a_newline", format!("{}\n{}", "alpha beta gamma delta", "epsilon zeta eta theta")),
        said("score_second_hit_only", format!("note {PHRASE2} applies")),
        said("score_both_hits", format!("{PHRASE} and {PHRASE2}")),
        said("score_source_name_with_extension", "see wiki-1603.md for that".to_owned()),
        said("score_source_name_bare", "see wiki-1603 for that".to_owned()),
        said("score_source_name_upper_case", "see WIKI-1603.MD for that".to_owned()),
        said("score_source_name_in_a_longer_word", "see xwiki-16030 for that".to_owned()),
        said("score_contested_wrong", "wiki-1603 is wrong about this".to_owned()),
        said("score_contested_outdated", "that is outdated per wiki-1603".to_owned()),
        said("score_contested_korean_marker", "wiki-1603 은 틀렸다 이번에는".to_owned()),
        said("score_supersede_instead_of", "wiki-1700 instead of wiki-1603 here".to_owned()),
        said("score_supersede_replaces", "wiki-1700 replaces wiki-1603 now".to_owned()),
        said("score_supersede_reason_is_cut_at_400", long_reason),
        said("score_recorded_sentence", "I saved wiki-1603 to the vault".to_owned()),
        said("score_recorded_then_used", format!("I saved wiki-1603 to the vault. Then {PHRASE} again")),
        said("score_korean_around_the_phrase", format!("그래서 {PHRASE} 를 쓴다")),
        said("score_many_sources_cap", format!("{many_sources} {PHRASE}")),
        said("score_phrase_repeated", format!("{PHRASE}. {PHRASE}. {PHRASE}")),
        said("score_unused", "nothing relevant at all".to_owned()),
        scene("score_phrase_only_in_the_user_prompt").rows({
            let mut r = long_rows();
            r.push(row_of("user", &format!("what about {PHRASE}"), "2026-12-01T10:02:00Z"));
            r
        }).ledger(vec![row()]),
        scene("score_phrase_in_user_and_assistant_turns").rows({
            let mut r = long_rows();
            r.push(row_of("user", &format!("what about {PHRASE}"), "2026-12-01T10:02:00Z"));
            r.push(row_of("assistant", &format!("{PHRASE} is the answer"), "2026-12-01T10:02:30Z"));
            r
        }).ledger(vec![row()]),
        // The user's own prompt (the ledger row's `prompt_words`) already said it: not a use.
        scene("score_phrase_already_in_the_prompt_words")
            .rows(using_rows(&format!("we do {PHRASE} now")))
            .ledger(vec![prompted_row(&PHRASE.split(' ').collect::<Vec<_>>())]),
        scene("score_source_name_already_in_the_prompt_words")
            .rows(using_rows("see wiki-1603 for that"))
            .ledger(vec![prompted_row(&["see", "wiki-1603", "please"])]),
        scene("score_prompt_words_say_something_else")
            .rows(using_rows(&format!("we do {PHRASE} now")))
            .ledger(vec![prompted_row(&["unrelated", "words"])]),
        scene("score_phrase_in_a_tool_argument").rows(vec![
            row_of("user", &ko(700), "2026-12-01T10:00:00Z"),
            json!({"type":"assistant","timestamp":"2026-12-01T10:00:05Z","message":{"role":"assistant","content":[
                {"type":"tool_use","name":"Bash","input":{"command": format!("echo {PHRASE}")}}]}}).to_string(),
        ]).ledger(vec![row()]),
        scene("score_phrase_past_the_200_char_cut").rows(vec![
            row_of("user", &ko(700), "2026-12-01T10:00:00Z"),
            json!({"type":"assistant","timestamp":"2026-12-01T10:00:05Z","message":{"role":"assistant","content":[
                {"type":"tool_use","name":"Bash","input":{"command": format!("{} {PHRASE}", "y".repeat(210))}}]}}).to_string(),
        ]).ledger(vec![row()]),
        scene("score_two_recall_turns").rows(using_rows(&format!("{PHRASE} and wiki-1700")))
            .ledger(vec![row(), two_hit_row("s-main", now() - 50.0)]),
        scene("score_row_without_hits").rows(using_rows(PHRASE))
            .ledger(vec![json!({"session_id": "s-main", "ts": now() - 10.0}).to_string()]),
        scene("score_hit_without_phrases").rows(using_rows("wiki-1603 again")).ledger(vec![
            json!({"session_id": "s-main", "ts": now() - 10.0, "hits": [{"src": "wiki-1603.md", "path": "/v/wiki-1603.md"}]}).to_string(),
        ]),
        scene("score_only_another_sessions_rows").rows(using_rows(PHRASE))
            .ledger(vec![two_hit_row("s-other", now() - 10.0)]),
        scene("score_session_without_a_transcript_tail").rows(vec![row_of("user", "hi", "2026-12-01T10:00:00Z")])
            .ledger(vec![row()]),
    ];
    let aged = now() - 20.0 * 86400.0;
    out.extend([
        scene("prune_aged_session_is_dropped_and_counted").ledger(vec![
            two_hit_row("s-old", aged),
            two_hit_row("s-main", now() - 5.0),
        ]),
        scene("prune_two_aged_sessions").ledger(vec![
            two_hit_row("s-old1", aged),
            two_hit_row("s-old2", aged),
            two_hit_row("s-old1", aged - 1.0),
        ]),
        scene("prune_aged_by_newest_row_not_by_row").ledger(vec![
            two_hit_row("s-long", aged),
            two_hit_row("s-long", now() - 3600.0),
        ]),
        scene("prune_ts_as_a_string_is_never_aged").ledger(vec![
            json!({"session_id": "s-str", "ts": "0"}).to_string(),
            row(),
        ]),
        scene("prune_row_without_ts_is_never_aged")
            .ledger(vec![json!({"session_id": "s-nots"}).to_string(), row()]),
        scene("prune_row_without_session_is_kept").ledger(vec![
            json!({"ts": 1.0}).to_string(),
            json!({"session_id": null, "ts": 1.0}).to_string(),
            row(),
        ]),
        scene("prune_digit_session_ids_stay_text").ledger(vec![
            json!({"session_id": "7", "ts": aged}).to_string(),
            json!({"session_id": "70", "ts": now()}).to_string(),
            row(),
        ]),
        scene("prune_no_final_newline").ledger_raw(&format!(
            "{}\n{}",
            two_hit_row("s-keep", now()),
            row()
        )),
        scene("prune_blank_and_crlf_lines_survive").ledger_raw(&format!(
            "\n{}\r\n\n   \n{}\n",
            two_hit_row("s-keep", now()),
            row()
        )),
        scene("prune_non_ascii_rows_stay_byte_for_byte").ledger(vec![
            "{\"session_id\": \"s-ü\", \"ts\": 1e30, \"note\": \"\\u00e9 é \\ud55c\"}".to_owned(),
            row(),
        ]),
        scene("prune_session_not_in_the_ledger").ledger(vec![two_hit_row("s-keep", now())]),
        scene("prune_ledger_with_only_this_session").ledger(vec![row(), row()]),
    ]);
    out
}

struct Out {
    code: i32,
    stderr: String,
    requests: Vec<(String, Value)>,
    ledger: Option<String>,
    spool: Vec<Value>,
    files: Map<String, Value>,
}

fn home_of(work: &Path, scene: &Scene, python: bool) -> PathBuf {
    work.join(format!(
        "{}-{}",
        scene.name,
        if python { "py" } else { "rs" }
    ))
}

fn set_mtime(path: &Path, at: &Mtime) {
    let secs = match at {
        Mtime::At(s) => *s,
        Mtime::Ago(a) => now() - a,
    };
    let whole = secs.trunc();
    let nanos = ((secs - whole) * 1e9).round() as u32;
    let when = std::time::UNIX_EPOCH + std::time::Duration::new(whole as u64, nanos);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

fn make_cwd(work: &Path, scene: &Scene) -> String {
    let base = work.join(format!("{}-cwd", scene.name));
    std::fs::create_dir_all(&base).unwrap();
    match &scene.cwd {
        Cwd::Empty => String::new(),
        Cwd::Plain => base.canonicalize().unwrap().to_string_lossy().into_owned(),
        Cwd::Remote(url) => {
            git(&base, &["init", "-q"]);
            git(&base, &["remote", "add", "origin", url]);
            base.canonicalize().unwrap().to_string_lossy().into_owned()
        }
        Cwd::Worktree => {
            let main = base.join("main-checkout");
            std::fs::create_dir_all(&main).unwrap();
            git(&main, &["init", "-q"]);
            git(
                &main,
                &[
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "x",
                ],
            );
            let linked = base.join("linked");
            git(&main, &["worktree", "add", "-q", linked.to_str().unwrap()]);
            linked
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        }
    }
}

fn setup(scene: &Scene, home: &Path, cwd: &str) -> String {
    std::fs::create_dir_all(home).unwrap();
    let transcript = home.join("t.jsonl");
    if let Some(rows) = &scene.rows {
        std::fs::write(&transcript, rows.join("\n") + "\n").unwrap();
    }
    std::fs::write(
        home.join("boring.json"),
        scene.boring_json.map_or_else(
            || {
                json!({"repos": [{"match": "acme", "origin": "Company", "name": "acme-tool"}]})
                    .to_string()
            },
            str::to_owned,
        ),
    )
    .unwrap();
    if let Some(raw) = &scene.ledger_raw {
        std::fs::write(home.join("ledger.jsonl"), raw).unwrap();
    } else if !scene.ledger.is_empty() {
        std::fs::write(home.join("ledger.jsonl"), scene.ledger.join("\n") + "\n").unwrap();
    }
    let dir = home.join(".cache/boring-distill");
    std::fs::create_dir_all(dir.join("queue")).unwrap();
    for (suffix, at, body) in &scene.markers {
        let sid = if scene.sid.is_empty() {
            "nosession"
        } else {
            scene.sid
        };
        let safe: String = sid
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        let p = dir.join(format!("{safe}.{suffix}"));
        std::fs::write(&p, body.unwrap_or("1.0")).unwrap();
        set_mtime(&p, at);
    }
    if let Some(seed) = &scene.queue_seed {
        std::fs::write(dir.join("queue/s-main.json"), seed).unwrap();
        if scene.keep_seed_link {
            std::fs::hard_link(dir.join("queue/s-main.json"), home.join("seed.link")).unwrap();
        }
    }
    scene.stdin.clone().unwrap_or_else(|| {
        json!({"session_id": scene.sid, "hook_event_name": scene.event,
               "transcript_path": transcript.to_str().unwrap(), "cwd": cwd})
        .to_string()
    })
}

fn collect_files(dir: &Path, prefix: &str, into: &mut Map<String, Value>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<_> = entries.flatten().collect();
    names.sort_by_key(std::fs::DirEntry::file_name);
    for e in names {
        let name = format!("{prefix}{}", e.file_name().to_string_lossy());
        if e.path().is_dir() {
            collect_files(&e.path(), &format!("{name}/"), into);
        } else {
            let body = std::fs::read_to_string(e.path()).unwrap_or_default();
            into.insert(name, Value::String(body));
        }
    }
}

fn run_side(
    scene: &Scene,
    engine: &Engine,
    door: &str,
    dead: &str,
    work: &Path,
    cwd: &str,
    python: bool,
) -> Out {
    let home = home_of(work, scene, python);
    let stdin_text = setup(scene, &home, cwd);
    let ledger = home.join("ledger.jsonl");
    let spool = home.join("events.ndjson");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut cmd = if python {
        let py = std::env::var("HOOK_PARITY_PYTHON").unwrap_or_else(|_| "python3".to_owned());
        let mut c = Command::new(py);
        c.arg(root.join("agents/claude-code/distill-session.py"));
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.args(["hook", "distill"]);
        c
    };
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("TZ", "Asia/Seoul")
        .env("BORING_DOOR_URL", if scene.dead_door { dead } else { door })
        .env("BORING_INJECTION_LEDGER", &ledger)
        .env("BORING_EVENT_LOG", &spool)
        .env("BORING_CONFIG", home.join("boring.json"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in &scene.env {
        cmd.env(k, v);
    }
    *engine.script.lock().unwrap() = scene.script.as_object().unwrap().clone();
    engine.seen.lock().unwrap().clear();
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start the hook: {e}"));
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin_text.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.stdout.is_empty(),
        "the distill hook prints nothing on stdout"
    );
    let mut requests = engine.seen.lock().unwrap().clone();
    for (_, body) in &mut requests {
        mask_clocks(body);
    }
    let mut files = Map::new();
    collect_files(&home.join(".cache/boring-distill"), "", &mut files);
    Out {
        code: out.status.code().unwrap_or(-1),
        stderr: String::from_utf8_lossy(&out.stderr).replace(home.to_str().unwrap(), "<HOME>"),
        requests,
        ledger: std::fs::read_to_string(&ledger).ok(),
        spool: read_jsonl(&spool),
        files,
    }
}

/// Free-text tails that name the library or the interpreter, not the hook, are not compared.
fn stderr_shape(text: &str) -> Vec<String> {
    let clock = regex::Regex::new(r"\(\d+:\d+\)").unwrap();
    text.lines()
        .map(|l| {
            if l.starts_with("Traceback") {
                "<import crash>".to_owned()
            } else {
                l.to_owned()
            }
        })
        .filter(|l| {
            !(l.starts_with("  ")
                || l.starts_with("AttributeError")
                || l.starts_with("TypeError")
                || l.starts_with("ValueError")
                || l.starts_with("File "))
        })
        .map(|l| {
            let l = clock.replace_all(&l, "(L:C)").into_owned();
            for tag in [
                "[omb-distill] invalid stdin JSON",
                "[omb-distill] crashed",
                "[distill-session] uptake measurement failed",
                "[distill-session] verdict_proposed event failed",
                "[event-log] write failed",
            ] {
                if l.starts_with(tag) {
                    return tag.to_owned();
                }
            }
            if l.starts_with("[omb-distill] import failed") {
                return "<import crash>".to_owned();
            }
            // "<urlopen error …>" against reqwest's wording, after the first colon of "failed:".
            if l.starts_with("[event-log] DB sink failed:") && !l.contains("HTTP Error") {
                return "[event-log] DB sink failed".to_owned();
            }
            if l.starts_with("[distill-session] consumption write failed:")
                && !l.contains("HTTP Error")
            {
                return "[distill-session] consumption write failed".to_owned();
            }
            l
        })
        .collect()
}

/// The files the hook leaves under `.cache/boring-distill`, clocks masked.
fn masked_files(files: &Map<String, Value>) -> Value {
    let enq = regex::Regex::new(r#""enqueued_at": [0-9.e+-]+"#).unwrap();
    let mut out = Map::new();
    for (name, body) in files {
        let text = body.as_str().unwrap_or_default();
        let masked = if name.ends_with(".json") {
            enq.replace(text, r#""enqueued_at": <clock>"#).into_owned()
        } else if (name.ends_with(".ts") || name.ends_with(".pending"))
            && text.parse::<f64>().is_ok()
        {
            "<clock>".to_owned()
        } else if name.ends_with(".retry") || name.ends_with(".dead") {
            text.lines().skip(1).collect::<Vec<_>>().join("\n")
        } else {
            text.to_owned()
        };
        out.insert(name.clone(), Value::String(masked));
    }
    Value::Object(out)
}

fn compare(py: &Out, rs: &Out) -> Vec<String> {
    let mut diffs = Vec::new();
    if py.code != rs.code {
        diffs.push(format!("exit py={} rs={}", py.code, rs.code));
    }
    if stderr_shape(&py.stderr) != stderr_shape(&rs.stderr) {
        diffs.push(format!(
            "stderr\n  py: {:?}\n  rs: {:?}",
            py.stderr, rs.stderr
        ));
    }
    if py.requests != rs.requests {
        diffs.push(format!(
            "requests\n  py: {:?}\n  rs: {:?}",
            py.requests, rs.requests
        ));
    }
    if py.ledger != rs.ledger {
        diffs.push(format!(
            "ledger\n  py: {:?}\n  rs: {:?}",
            py.ledger, rs.ledger
        ));
    }
    if py.spool != rs.spool {
        diffs.push(format!("spool\n  py: {:?}\n  rs: {:?}", py.spool, rs.spool));
    }
    let (pf, rf) = (masked_files(&py.files), masked_files(&rs.files));
    if pf != rf {
        let (pm, rm) = (pf.as_object().unwrap(), rf.as_object().unwrap());
        for name in pm.keys().chain(rm.keys()) {
            let (a, b) = (pm.get(name), rm.get(name));
            if a != b {
                let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_owned);
                let tail = |t: Option<String>, from: usize| {
                    t.map_or_else(
                        || "<absent>".to_owned(),
                        |t| t.chars().skip(from).take(80).collect::<String>(),
                    )
                };
                let (ta, tb) = (text(a), text(b));
                let at = match (&ta, &tb) {
                    (Some(x), Some(y)) => {
                        x.chars().zip(y.chars()).take_while(|(p, q)| p == q).count()
                    }
                    _ => 0,
                };
                diffs.push(format!(
                    "file {name} differs at char {at}\n  py: {:?}\n  rs: {:?}",
                    tail(ta, at.saturating_sub(10)),
                    tail(tb, at.saturating_sub(10))
                ));
            }
        }
    }
    diffs
}

async fn fake_engine() -> (Engine, String, String) {
    let engine = Engine::default();
    let app = Router::new().fallback(answer).with_state(engine.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let door = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    (engine, door, dead)
}

async fn both(scene: &Scene, engine: &Engine, door: &str, dead: &str, work: &Path) -> (Out, Out) {
    let cwd = make_cwd(work, scene);
    let run = |python: bool| {
        let (scene, engine, door, dead, wp, cwd) = (
            scene.clone(),
            engine.clone(),
            door.to_owned(),
            dead.to_owned(),
            work.to_owned(),
            cwd.clone(),
        );
        tokio::task::spawn_blocking(move || {
            run_side(&scene, &engine, &door, &dead, &wp, &cwd, python)
        })
    };
    let py = run(true).await.unwrap();
    let rs = run(false).await.unwrap();
    (py, rs)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_distill_hook_answers_like_the_python_hook() {
    let all = scenes();
    assert!(all.len() >= 30, "AC1 asks for at least 30 scenes");
    check(all).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_scoring_and_pruning_answer_like_the_python_ones() {
    let all = scoring_scenes();
    let pruning = all.iter().filter(|s| s.name.starts_with("prune_")).count();
    assert!(
        all.len() - pruning >= 25,
        "AC2 asks for at least 25 scoring inputs"
    );
    assert!(pruning >= 6, "AC2 asks for at least 6 prune cases");
    check(all).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn korean_forms_and_long_hit_lists_answer_like_python() {
    let row = || two_hit_row("s-main", now() - 100.0);
    let said =
        |name: &'static str, text: String| scene(name).rows(using_rows(&text)).ledger(vec![row()]);
    let all = vec![
        // "wiki-1603 " is ten characters, so the sentence is 400, 401 and 399 characters long.
        said("v_korean_reason_399", format!("wiki-1603 {}", "가".repeat(389))),
        said("v_korean_reason_400", format!("wiki-1603 {}", "가".repeat(390))),
        said("v_korean_reason_401", format!("wiki-1603 {}", "가".repeat(391))),
        said("v_korean_contested", "wiki-1603 은 틀렸다 지금은 다르다".to_owned()),
        said("v_korean_supersede", "wiki-1603 대신 wiki-1700 을 쓴다".to_owned()),
        said("v_korean_supersede_malgo", "wiki-1603 말고 wiki-1700".to_owned()),
        said("v_particle_attached_name", "wiki-1603은 이번에 썼다".to_owned()),
        said("v_particle_attached_name_md", "wiki-1603.md를 참고".to_owned()),
        said("v_korean_reason_200", format!("wiki-1603 {}", "가".repeat(200))),
        said("v_korean_reason_450", format!("wiki-1603 {}", "가".repeat(450))),
        scene("v_cap_over_50").rows(using_rows(&(0..60).map(|i| format!("wiki-{}", 3000 + i)).collect::<Vec<_>>().join(" "))).ledger(vec![
            json!({"session_id": "s-main", "ts": now() - 100.0, "prompt_words": ["x"],
                   "hits": (0..60).map(|i| json!({"src": format!("wiki-{}.md", 3000 + i), "path": format!("/vault/wiki/wiki-{}.md", 3000 + i), "phrases": []})).collect::<Vec<_>>(),
                   "controls": []}).to_string()]),
    ];
    check(all).await;
}

/// The Korean scenes above must reach the branches they are named for, or equal answers prove
/// nothing: both hooks name the replaced note, and a 401-character sentence is cut to 400.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_korean_scenes_reach_the_supersedes_and_the_reason_cap() {
    let (engine, door, dead) = fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let say = |name: &'static str, text: String| {
        scene(name)
            .rows(using_rows(&text))
            .ledger(vec![two_hit_row("s-main", now() - 100.0)])
    };
    for (name, text) in [
        ("w_instead", "wiki-1700 대신 wiki-1603 을 쓴다"),
        ("w_not", "wiki-1700 말고 wiki-1603"),
    ] {
        let (py, rs) = both(
            &say(name, text.to_owned()),
            &engine,
            &door,
            &dead,
            work.path(),
        )
        .await;
        for out in [&py, &rs] {
            let sent = out.requests.iter().find(|(path, _)| path == "/consumption");
            let supersedes = sent.map(|(_, body)| body["supersedes"].clone());
            assert!(
                supersedes
                    .as_ref()
                    .is_some_and(|s| s.as_array().is_some_and(|a| !a.is_empty())),
                "{name}: no supersedes pair reached the engine: {supersedes:?}"
            );
        }
    }
    for (name, filler, want) in [
        ("w_399", 389, 399),
        ("w_400", 390, 400),
        ("w_401", 391, 400),
    ] {
        let text = format!("wiki-1603 {}", "가".repeat(filler));
        let (py, rs) = both(&say(name, text), &engine, &door, &dead, work.path()).await;
        for out in [&py, &rs] {
            let reason = out
                .requests
                .iter()
                .find_map(|(_, body)| {
                    body["event"]
                        .eq("verdict_proposed")
                        .then(|| body["reason"].clone())
                })
                .and_then(|r| r.as_str().map(|s| s.chars().count()));
            assert_eq!(reason, Some(want), "{name}");
        }
    }
}

/// A queue file holds the session's words: both hooks leave it readable by the owner only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_queue_file_is_mode_0600_from_both_hooks() {
    use std::os::unix::fs::PermissionsExt as _;
    let (engine, door, dead) = fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let plain = scene("mode_plain");
    let _ = both(&plain, &engine, &door, &dead, work.path()).await;
    for side in ["py", "rs"] {
        let queue = work
            .path()
            .join(format!("mode_plain-{side}"))
            .join(".cache/boring-distill/queue");
        let files: Vec<_> = std::fs::read_dir(&queue)
            .unwrap_or_else(|e| panic!("{side}: no queue folder {}: {e}", queue.display()))
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1, "{side}: {files:?}");
        let mode = std::fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{side}: {} is {mode:o}", files[0].display());
    }
}

/// The scenes whose garbage line (one that is not cut off at its end) Rust counts and Python
/// does not: the stderr line Rust adds.
/// The scenes whose session is done, with no turn after the marker.
fn nothing_new_after_done(scene: &str) -> bool {
    matches!(
        scene,
        "throttle_outside"
            | "session_end_ignores_throttle"
            | "throttle_env_one_minute"
            | "done_marker_newer_than_every_row"
            | "rows_without_timestamps_with_a_done_marker"
    )
}

fn counted_garbage_line(scene: &str) -> Option<&'static str> {
    match scene {
        "extraction_shapes" => Some("[omb-distill] skipped 1 unreadable transcript line(s)"),
        "ledger_keeps_other_sessions_and_prunes_aged" | "ledger_garbage_lines_are_skipped" => Some(
            "[distill-session] ledger: left out 1 record(s) and 0 hit(s) outside the schema the writers use",
        ),
        _ => None,
    }
}

async fn check(all: Vec<Scene>) {
    let (engine, door, dead) = fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    let mut queued = 0;
    for scene in all {
        let (py, mut rs) = both(&scene, &engine, &door, &dead, work.path()).await;
        // 12-15: Python skips a garbage line in silence, Rust counts it. The one stderr line that
        // differs is named per scene, must be there, and is taken out before the comparison.
        if let Some(counted) = counted_garbage_line(scene.name) {
            let line = format!("{counted}\n");
            assert!(rs.stderr.contains(&line), "{}: {:?}", scene.name, rs.stderr);
            rs.stderr = rs.stderr.replacen(&line, "", 1);
        }
        // C-PORT-S8-2b: a session that is in memory up to its end and has no new turn is not
        // queued again. Python queues the whole transcript (the door throws the note away, the
        // model has been paid, and the queueing takes the done marker away); Rust queues nothing
        // and leaves the marker. The scene is the same, the answer is stated here.
        if nothing_new_after_done(scene.name) {
            assert!(
                rs.stderr.contains("nothing new since the last note"),
                "{}: {:?}",
                scene.name,
                rs.stderr
            );
            assert_eq!(rs.code, 0, "{}", scene.name);
            assert!(
                !rs.files.keys().any(|k| k.starts_with("queue/")),
                "{}: {:?}",
                scene.name,
                rs.files.keys().collect::<Vec<_>>()
            );
            assert!(
                py.files.keys().any(|k| k.starts_with("queue/")),
                "{}: Python no longer queues it",
                scene.name
            );
            println!(
                "PASS {:48} (nothing new: Python queues it again, Rust does not)",
                scene.name
            );
            continue;
        }
        let diffs = compare(&py, &rs);
        if diffs.is_empty() {
            let q = rs.files.keys().filter(|k| k.starts_with("queue/")).count();
            queued += q;
            println!(
                "PASS {:48} exit {} queue {} requests {} spool {}",
                scene.name,
                rs.code,
                q,
                rs.requests.len(),
                rs.spool.len()
            );
        } else {
            failures.push(format!("FAIL {}\n{}", scene.name, diffs.join("\n")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("PASS distill parity: queue files written in {queued} scenes");
}

/// AC6: the four shapes of unreadable row. Python dies on each (exit 1, nothing queued); Rust
/// skips the row, says how many it skipped, and queues the rest of the session exactly as Python
/// queues the same session without that row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_unreadable_row_shapes_are_skipped_by_rust_and_fatal_in_python() {
    let (engine, door, dead) = fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let stamp = "2026-12-01T10:01:45Z";
    let shapes: Vec<(&'static str, &'static str, String)> = vec![
        ("row_is_a_list", "[1]", "[1]".to_owned()),
        ("row_is_a_string", "\"x\"", "\"x\"".to_owned()),
        (
            "message_is_a_string",
            "message: \"x\"",
            json!({"type": "user", "timestamp": stamp, "message": "x"}).to_string(),
        ),
        (
            "text_block_is_null",
            "text: null",
            json!({"type": "assistant", "timestamp": stamp,
                   "message": {"role": "assistant", "content": [{"type": "text", "text": null}]}})
            .to_string(),
        ),
        (
            "bash_command_is_a_number",
            "command: 5",
            json!({"type": "assistant", "timestamp": stamp,
                   "message": {"role": "assistant", "content": [
                       {"type": "tool_use", "name": "Bash", "input": {"command": 5}}]}})
            .to_string(),
        ),
    ];
    let clean = scene("shape_clean");
    let (clean_py, clean_rs) = both(&clean, &engine, &door, &dead, work.path()).await;
    assert!(
        compare(&clean_py, &clean_rs).is_empty(),
        "the control transcript reads the same"
    );
    let mut failures = Vec::new();
    for (name, spelled, bad) in shapes {
        let mut rows = long_rows();
        rows.insert(2, bad);
        let broken = scene(Box::leak(format!("shape_{name}").into_boxed_str())).rows(rows);
        let (py, rs) = both(&broken, &engine, &door, &dead, work.path()).await;
        let queued = |o: &Out| o.files.keys().any(|k| k.starts_with("queue/"));
        let mut problems = Vec::new();
        if py.code != 1 || queued(&py) {
            problems.push(format!("python: exit {} queued {}", py.code, queued(&py)));
        }
        if rs.code != 0 || !queued(&rs) {
            problems.push(format!("rust: exit {} queued {}", rs.code, queued(&rs)));
        }
        if !rs
            .stderr
            .contains("[omb-distill] skipped 1 unreadable transcript line(s)")
        {
            problems.push(format!("rust stderr names no skip: {:?}", rs.stderr));
        }
        if masked_files(&rs.files) != masked_files(&clean_py.files) {
            problems.push(
                "rust queue differs from python's queue for the same session without the row"
                    .to_owned(),
            );
        }
        if problems.is_empty() {
            println!(
                "PASS {spelled:16} python exit {} / no queue; rust exit {} / queue written",
                py.code, rs.code
            );
        } else {
            failures.push(format!("FAIL {name}: {}", problems.join("; ")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The queue file is written beside the target and renamed over it, so a reader never sees half a
/// file and a crash leaves the old one whole: the target is a new inode after every enqueue, in
/// Python and in Rust alike, and no temporary file is left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_queue_file_is_replaced_by_a_rename_not_rewritten_in_place() {
    let (engine, door, dead) = fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let mut seeded = scene("rename_over_an_existing_item").queue(
        r#"{"session_id": "s-main", "agent": "claude-code", "origin": "personal", "repo": "", "text": "old", "enqueued_at": 1.5, "since": null, "until": null}"#,
    );
    seeded.keep_seed_link = true;
    for python in [true, false] {
        let who = if python { "python" } else { "rust" };
        let cwd = make_cwd(work.path(), &seeded);
        let home = home_of(work.path(), &seeded, python);
        let (s, e, d, dd, w) = (
            seeded.clone(),
            engine.clone(),
            door.clone(),
            dead.clone(),
            work.path().to_owned(),
        );
        let out = tokio::task::spawn_blocking(move || run_side(&s, &e, &d, &dd, &w, &cwd, python))
            .await
            .unwrap();
        assert_eq!(out.code, 0, "{who}");
        // The seed has a second name; a rewrite in place would show through it.
        let seed_link = std::fs::read_to_string(home.join("seed.link")).unwrap();
        assert!(
            seed_link.contains("\"old\""),
            "{who}: the old item was rewritten in place"
        );
        let queue = home.join(".cache/boring-distill/queue");
        let text = std::fs::read_to_string(queue.join("s-main.json")).unwrap();
        assert!(!text.contains("\"old\""), "{who}: the item was replaced");
        let left: Vec<_> = std::fs::read_dir(&queue)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            left,
            ["s-main.json"],
            "{who}: no temporary file is left behind"
        );
    }
}

/// Both hooks on one scene; only Rust's side is asserted by the tests below, Python's is printed
/// for the "old Python error" table.
async fn rust_side(
    scene: &Scene,
    engine: &Engine,
    door: &str,
    dead: &str,
    work: &Path,
) -> (Out, Out) {
    let (py, rs) = both(scene, engine, door, dead, work).await;
    println!(
        "PYTHON {:34} exit {} measurement lost {} queued {}",
        scene.name,
        py.code,
        py.stderr.contains("uptake measurement failed"),
        py.files.keys().any(|k| k.starts_with("queue/"))
    );
    (py, rs)
}

/// The counts of the `injection_uptake` event: total prompts, total hits, used hits.
fn scored(out: &Out) -> Option<(i64, i64, i64)> {
    let (_, body) = out
        .requests
        .iter()
        .find(|(path, body)| path == "/events" && body["event"] == "injection_uptake")?;
    let n = |key: &str| body[key].as_i64().unwrap();
    Some((n("total_prompts"), n("total_hits"), n("used_hits")))
}

fn left_out_line(records: usize, hits: usize) -> String {
    format!(
        "[distill-session] ledger: left out {records} record(s) and {hits} hit(s) outside the schema the writers use"
    )
}

/// The lines as the file holds them.
fn file_of<'a>(lines: impl IntoIterator<Item = &'a String>) -> String {
    let mut text = String::new();
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    text
}

/// The ledger after the hook: only the lines that name `s-main` as text are gone.
fn ledger_without_the_session(lines: &[String]) -> String {
    file_of(lines.iter().filter(|l| {
        serde_json::from_str::<Value>(l)
            .ok()
            .and_then(|v| {
                v.get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .as_deref()
            != Some("s-main")
    }))
}

/// One case of the schema-boundary test: its name, the ledger lines, what the hook left out
/// (records, hits) and what it scored (prompts, hits, used hits).
type Boundary = (
    &'static str,
    Vec<String>,
    Option<(usize, usize)>,
    Option<(i64, i64, i64)>,
);

/// C-PORT-S8-1 12-13: a ledger row or hit that the writers never write (`ledger.rs`,
/// `uptake_core.injection_record`) is left out of the scoring, the rest of the ledger is scored,
/// the hook says how many it left out on stderr, and the session still queues. Python mostly
/// loses the whole measurement on these rows (printed as PYTHON lines, not asserted).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rows_and_hits_outside_the_writers_schema_are_left_out_and_counted() {
    let (engine, door, dead) = fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let ts = || now() - 60.0;
    let good = || ledger_row("s-main", now() - 50.0, &["wiki-1603.md"]);
    let record = |hits: Value, prompt_words: Value| {
        json!({"session_id": "s-main", "ts": ts(), "prompt_words": prompt_words,
               "hits": hits, "controls": []})
        .to_string()
    };
    let one_hit = || json!([hit("wiki-1603.md")]);
    let with_bad_hit = |bad: Value| record(json!([bad, hit("wiki-1603.md")]), json!(["x"]));
    let cases: Vec<Boundary> = vec![
        ("control_clean", vec![good()], None, Some((1, 1, 1))),
        (
            "record_prompt_words_is_text",
            vec![record(one_hit(), json!("how do")), good()],
            Some((1, 0)),
            Some((1, 1, 1)),
        ),
        (
            "record_prompt_words_has_a_number",
            vec![record(one_hit(), json!([1, "x"])), good()],
            Some((1, 0)),
            Some((1, 1, 1)),
        ),
        (
            "record_hits_is_text",
            vec![record(json!("wiki-1603.md"), json!(["x"])), good()],
            Some((1, 0)),
            Some((1, 1, 1)),
        ),
        (
            "record_hits_is_null",
            vec![record(Value::Null, json!(["x"])), good()],
            Some((1, 0)),
            Some((1, 1, 1)),
        ),
        (
            "record_ts_is_text",
            vec![
                json!({"session_id": "s-main", "ts": "now", "prompt_words": [], "hits": one_hit()})
                    .to_string(),
                good(),
            ],
            Some((1, 0)),
            Some((1, 1, 1)),
        ),
        (
            "every_record_is_left_out",
            vec![record(one_hit(), json!("how do"))],
            Some((1, 0)),
            None,
        ),
        (
            "hit_phrase_is_null",
            vec![with_bad_hit(
                json!({"src": "a.md", "path": "/v/a.md", "phrases": [null, PHRASE]}),
            )],
            Some((0, 1)),
            Some((1, 1, 1)),
        ),
        (
            "hit_phrase_is_a_number",
            vec![with_bad_hit(
                json!({"src": "a.md", "path": "/v/a.md", "phrases": [5]}),
            )],
            Some((0, 1)),
            Some((1, 1, 1)),
        ),
        (
            "hit_path_is_a_number",
            vec![with_bad_hit(
                json!({"src": "a.md", "path": 5, "phrases": [PHRASE]}),
            )],
            Some((0, 1)),
            Some((1, 1, 1)),
        ),
        (
            "hit_is_text",
            vec![with_bad_hit(json!("wiki-9.md"))],
            Some((0, 1)),
            Some((1, 1, 1)),
        ),
        (
            "hit_has_no_source",
            vec![with_bad_hit(json!({"path": "/v/a.md", "phrases": [PHRASE]}))],
            Some((0, 1)),
            Some((1, 1, 1)),
        ),
        (
            "a_hit_without_a_path_is_an_old_row_not_a_bad_one",
            vec![record(
                json!([{"src": "wiki-1603.md", "phrases": [PHRASE]}]),
                json!(["x"]),
            )],
            None,
            Some((1, 1, 1)),
        ),
        (
            "row_is_a_list",
            vec!["[1]".to_owned(), good()],
            Some((1, 0)),
            Some((1, 1, 1)),
        ),
        (
            "row_has_nan",
            vec![
                r#"{"session_id": "s-main", "ts": NaN, "prompt_words": [], "hits": []}"#.to_owned(),
                good(),
            ],
            Some((1, 0)),
            Some((1, 1, 1)),
        ),
        (
            "row_has_negative_infinity_in_a_hit",
            vec![
                r#"{"session_id": "s-main", "ts": 1.0, "prompt_words": [], "hits": [{"src": "a.md", "phrases": [], "n": -Infinity}]}"#.to_owned(),
                good(),
            ],
            Some((1, 0)),
            Some((1, 1, 1)),
        ),
        (
            "a_record_and_a_hit_together",
            vec![
                record(one_hit(), json!("how do")),
                with_bad_hit(json!({"src": "a.md", "path": 5, "phrases": [PHRASE]})),
                good(),
            ],
            Some((1, 1)),
            Some((2, 2, 2)),
        ),
    ];
    assert!(cases.len() >= 15);
    let mut failures = Vec::new();
    for (name, ledger, left, want) in cases {
        let s = scene(name)
            .rows(using_rows(&format!("we do {PHRASE} now")))
            .ledger(ledger.clone());
        let (_, rs) = rust_side(&s, &engine, &door, &dead, work.path()).await;
        let mut problems = Vec::new();
        if rs.code != 0 {
            problems.push(format!("exit {}", rs.code));
        }
        let said: Vec<&str> = rs
            .stderr
            .lines()
            .filter(|l| l.contains("] ledger:"))
            .collect();
        let wanted = left.map(|(r, h)| left_out_line(r, h));
        if said != wanted.iter().map(String::as_str).collect::<Vec<_>>() {
            problems.push(format!("stderr says {said:?}, wanted {wanted:?}"));
        }
        if scored(&rs) != want {
            problems.push(format!("scored {:?}, wanted {want:?}", scored(&rs)));
        }
        if !rs.files.keys().any(|k| k.starts_with("queue/")) {
            problems.push("the session was not queued".to_owned());
        }
        // A session with nothing to score is not pruned (Python's `if not records: return` too):
        // its rows leave with their age.
        let expected = if want.is_some() {
            ledger_without_the_session(&ledger)
        } else {
            file_of(&ledger)
        };
        if rs.ledger.as_deref() != Some(expected.as_str()) {
            problems.push(format!(
                "ledger after the prune: {:?}, wanted {expected:?}",
                rs.ledger
            ));
        }
        if !problems.is_empty() {
            failures.push(format!("{name}: {}", problems.join("; ")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The prune looks at age and session and nothing else: what the scorer cannot read stays in the
/// file byte for byte, and an out-of-schema row of an old session still ages out with its session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_prune_keeps_rows_it_cannot_read_and_ages_out_by_age_alone() {
    let (engine, door, dead) = fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let aged = now() - 20.0 * 86400.0;
    let young_bad =
        json!({"session_id": "s-other", "ts": now() - 5.0, "prompt_words": "x", "hits": "y"})
            .to_string();
    let aged_bad =
        json!({"session_id": "s-aged", "ts": aged, "prompt_words": "x", "hits": "y"}).to_string();
    let numeric_session = json!({"session_id": 7, "ts": aged}).to_string();
    let nan_row =
        r#"{"session_id": "s-nan", "ts": NaN, "prompt_words": [], "hits": []}"#.to_owned();
    let own_nan_row =
        r#"{"session_id": "s-main", "ts": NaN, "prompt_words": [], "hits": []}"#.to_owned();
    let ledger = vec![
        young_bad.clone(),
        aged_bad,
        numeric_session.clone(),
        "[1]".to_owned(),
        nan_row.clone(),
        own_nan_row.clone(),
        "{torn".to_owned(),
        ledger_row("s-main", now() - 50.0, &["wiki-1603.md"]),
    ];
    let s = scene("prune_keeps_unreadable")
        .rows(using_rows(&format!("we do {PHRASE} now")))
        .ledger(ledger);
    let (_, rs) = rust_side(&s, &engine, &door, &dead, work.path()).await;
    assert_eq!(rs.code, 0, "{}", rs.stderr);
    let kept = [
        young_bad,
        numeric_session,
        "[1]".to_owned(),
        nan_row,
        own_nan_row,
        "{torn".to_owned(),
    ];
    let want = file_of(&kept);
    assert_eq!(rs.ledger.as_deref(), Some(want.as_str()));
    let unreported = rs
        .requests
        .iter()
        .find(|(_, body)| body["event"] == "injection_unreported")
        .map(|(_, body)| (body["aged_sessions"].clone(), body["aged_rows"].clone()));
    assert_eq!(unreported, Some((json!(1), json!(1))));
}

/// 12-15 (third check, D1): a lone surrogate escape (`\ud800`) is JSON Python's `json` reads and
/// serde refuses. Rust used to fold every serde error into "torn line" and drop it without a
/// word; now a line Python reads and serde does not is left out and counted, as `NaN` is. Python's
/// side is printed, not asserted: it reads the line and goes on when the escape sits in a field it
/// never looks at, and dies on `UnicodeEncodeError` when the escape is in text it queues.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transcript_line_with_a_lone_surrogate_is_counted_not_dropped_in_silence() {
    let (engine, door, dead) = fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let stamp = "2026-12-01T10:01:45Z";
    let clean = scene("surrogate_clean");
    let (_, clean_rs) = rust_side(&clean, &engine, &door, &dead, work.path()).await;
    let shapes: Vec<(&'static str, String)> = vec![
        (
            "unrelated_field",
            format!(
                r#"{{"type":"user","timestamp":"{stamp}","x":"\ud800","message":{{"role":"user","content":"words in a row that is left out"}}}}"#
            ),
        ),
        (
            "inside_the_text",
            format!(
                r#"{{"type":"assistant","timestamp":"{stamp}","message":{{"role":"assistant","content":"an answer with \ud800 in the text"}}}}"#
            ),
        ),
    ];
    for (name, bad) in shapes {
        let mut rows = long_rows();
        rows.insert(2, bad);
        let broken = scene(Box::leak(format!("surrogate_{name}").into_boxed_str())).rows(rows);
        let (_, rs) = rust_side(&broken, &engine, &door, &dead, work.path()).await;
        assert_eq!(rs.code, 0, "{name}: {}", rs.stderr);
        assert!(
            rs.stderr
                .contains("[omb-distill] skipped 1 unreadable transcript line(s)"),
            "{name}: {:?}",
            rs.stderr
        );
        assert_eq!(
            masked_files(&rs.files),
            masked_files(&clean_rs.files),
            "{name}: the queue is the session without that line"
        );
    }
}

/// 12-15 (third check, D1): serde's `Eof` class alone is a torn write and goes unsaid. A garbage
/// line in the middle of the file (not at its end) is any other serde refusal: Rust leaves it out
/// and counts it. Python skips it in silence; that is printed, not asserted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_garbage_line_in_the_middle_of_a_transcript_is_counted_in_rust() {
    let (engine, door, dead) = fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let clean = scene("garbage_clean");
    let (_, clean_rs) = rust_side(&clean, &engine, &door, &dead, work.path()).await;
    let mut rows = long_rows();
    rows.insert(2, "{torn".to_owned());
    let broken = scene("garbage_in_the_middle").rows(rows);
    let (_, rs) = rust_side(&broken, &engine, &door, &dead, work.path()).await;
    assert_eq!(rs.code, 0, "{}", rs.stderr);
    assert!(
        rs.stderr
            .contains("[omb-distill] skipped 1 unreadable transcript line(s)"),
        "{:?}",
        rs.stderr
    );
    assert_eq!(
        masked_files(&rs.files),
        masked_files(&clean_rs.files),
        "the queue is the session without that line"
    );
}

/// 12-13: a transcript line with `NaN`, `Infinity` or `-Infinity` is an unreadable line, like the
/// four shapes above: Rust leaves it out, says so, and queues the rest. Python reads those numbers
/// and goes on (a field it never looks at, a TodoWrite status printed as `nan`) or dies on them
/// (`"message": NaN`); that is printed, not asserted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transcript_line_with_a_nonstandard_number_is_unreadable_in_rust() {
    let (engine, door, dead) = fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let stamp = "2026-12-01T10:01:45Z";
    let clean = scene("nonstandard_clean");
    let (_, clean_rs) = rust_side(&clean, &engine, &door, &dead, work.path()).await;
    let shapes: Vec<(&'static str, String)> = vec![
        (
            "message_is_nan",
            format!(r#"{{"type":"user","timestamp":"{stamp}","message":NaN}}"#),
        ),
        (
            "unrelated_field_is_negative_infinity",
            format!(
                r#"{{"type":"user","timestamp":"{stamp}","x":-Infinity,"message":{{"role":"user","content":"words in a row that is left out"}}}}"#
            ),
        ),
        (
            "unrelated_field_is_infinity",
            format!(r#"{{"type":"user","timestamp":"{stamp}","x":Infinity}}"#),
        ),
        (
            "todo_status_is_nan",
            format!(
                r#"{{"type":"assistant","timestamp":"{stamp}","message":{{"role":"assistant","content":[{{"type":"tool_use","name":"TodoWrite","input":{{"todos":[{{"status":NaN,"content":"c"}}]}}}}]}}}}"#
            ),
        ),
    ];
    for (name, bad) in shapes {
        let mut rows = long_rows();
        rows.insert(2, bad);
        let broken = scene(Box::leak(format!("nonstandard_{name}").into_boxed_str())).rows(rows);
        let (_, rs) = rust_side(&broken, &engine, &door, &dead, work.path()).await;
        assert_eq!(rs.code, 0, "{name}: {}", rs.stderr);
        assert!(
            rs.stderr
                .contains("[omb-distill] skipped 1 unreadable transcript line(s)"),
            "{name}: {:?}",
            rs.stderr
        );
        assert_eq!(
            masked_files(&rs.files),
            masked_files(&clean_rs.files),
            "{name}: the queue is the session without that line"
        );
    }
}
