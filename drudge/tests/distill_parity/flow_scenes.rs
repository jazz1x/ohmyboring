//! The whole run — the real worker's `_attempt` (graph, nodes, door call, events, budget gate) on one
//! side, `distill::run::distill_session` on the other — against the same three fakes: the model,
//! the door (`POST /mcp`) and the engine's `/events` (a POST per row, a GET for the day's rows).
//!
//! Each scene compares what the model was asked (path and body), what the door was asked (the
//! request's bytes), what the event sink was sent and what the spool holds (clocks masked), the
//! budget read's query, and how the try ended. The one scene family where Rust is meant to differ (the
//! budget leak) is `leak_scenes`, stating the difference it expects. A note body is judged exactly
//! as Python judges it, on every path: the `heads-*` groups run the verifier's 47 title-only forms
//! and its other samples through the single draft, the repair and the chunks.

use super::{
    Answer, Command, Fake, Seen, Stdio, fixtures, message, ok, python, python_ready, raw, root,
    status,
};
use drudge::distill::budget;
use drudge::distill::run::{DistillResult, Session, distill_session};
use drudge::hook::{Env, Outcome};
use serde_json::{Value, json};
use std::path::Path;

const EVIDENCE: &str = "PR #159 had 8 CI checks passing and eval-gate took 2m10s.";
const TEXT: &str = "[user] PR #159 CI 확인해줘\n[assistant] 8 checks 통과, eval-gate 2m10s 걸림. drudge/src/lib.rs 수정함.\n";
const BARE: &str = "[user] hello there\n[assistant] hi, how can I help\n";
const IN: u64 = 100;
const OUT: u64 = 20;

fn reply(text: &str) -> Answer {
    ok(&message(text, IN, OUT))
}

fn claims() -> Value {
    json!([
        {"subject": "ingest", "predicate": "completion-state", "value": "retry-visible", "kind": "decision", "confidence": "certain"},
        {"subject": "ci", "predicate": "passed-checks", "value": "8", "kind": "fact", "confidence": "certain"},
        {"subject": "eval-gate", "predicate": "duration", "value": "2m10s", "kind": "fact", "confidence": "certain"},
        {"subject": "resolution-gate", "predicate": "next-step", "value": "add verifier", "kind": "next", "confidence": "certain"},
    ])
}

fn rich_body(evidence: &str) -> String {
    format!(
        "## Problem\nHermes ingestion could claim success without a witness.\n## As-Is\nThe old state marked done.\n## To-Be\nRetry stays visible.\n## Decision\nUse retry backoff.\n## Evidence\n{evidence}\n## Result\nThe PR reached CLEAN state.\n## Next\nAdd a verifier."
    )
}

fn note(title: &str, body: &str) -> String {
    json!({"title": title, "body": body, "tags": ["omb"], "tools": ["git"], "concepts": ["ingest"], "claims": claims()})
        .to_string()
}

fn good() -> String {
    note("omb ingest truth witness PR #159", &rich_body(EVIDENCE))
}

fn good_ko() -> String {
    note("수집 증거 확인 PR #159", &rich_body(EVIDENCE))
}

fn thin() -> String {
    json!({"title": "thin", "body": "## Result\nIt worked and was checked.", "claims": [
        {"subject": "a", "predicate": "b", "value": "c", "kind": "fact", "confidence": "certain"}]})
    .to_string()
}

fn wall() -> String {
    format!("{EVIDENCE} {}", "filler context words ".repeat(20))
}

/// The wall-line note that makes the polish step call the model.
fn walled() -> String {
    note("omb ingest truth witness PR #159", &rich_body(&wall()))
}

/// A rewrite of `walled()`'s body that keeps every fact and reads better.
fn rewrite() -> String {
    let body = format!(
        "Ingest retries stay visible now.\n\n## Problem\n- Hermes ingestion could claim success without a witness.\n## As-Is\n- The old state marked done.\n## To-Be\n- Retry stays visible.\n## Decision\n- Use retry backoff.\n## Evidence\n- {EVIDENCE}\n- {}\n## Result\n- The PR reached CLEAN state.\n## Next\n- Add a verifier.",
        "filler context words ".repeat(20).trim_end()
    );
    json!({"body": body}).to_string()
}

fn rewrite_lost_fact() -> String {
    json!({"body": "Ingest retries stay visible now.\n\n## Problem\n- one\n## Result\n- two\n- three"}).to_string()
}

fn rewrite_no_list() -> String {
    let body =
        format!("Summary line.\n\n## Problem\nHermes.\n## Evidence\n{EVIDENCE}\n## Result\nDone.");
    json!({"body": body}).to_string()
}

fn headings_note_of(body: &str) -> String {
    json!({"title": "수집 정리", "body": body, "tags": ["omb"], "claims": claims()}).to_string()
}

/// Sound claims, a body that is only headings.
fn headings_note() -> String {
    headings_note_of("## 배경 / 문제\n## 결정\n## 근거\n## 결과\n## 남은 일")
}

fn skip() -> String {
    json!({"skip": true}).to_string()
}

fn door_text(text: &str) -> Answer {
    ok(&json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [{"type": "text", "text": text}]}}))
}

fn remembered() -> Answer {
    door_text("remembered: note 12")
}

fn turns(n: usize) -> String {
    (1..=n)
        .map(|i| {
            format!("[user] question {i} about PR #159 and the CI checks\n[assistant] answer {i}: 8 checks passed, eval-gate 2m10s, drudge/src/lib.rs\n")
        })
        .collect()
}

struct Flow {
    name: &'static str,
    group: &'static str,
    text: String,
    note_lang: &'static str,
    env: Vec<(&'static str, String)>,
    model: Vec<Answer>,
    door: Vec<Answer>,
    /// The engine's rows for the day's budget read; `None` = the read answers 500.
    rows: Option<Vec<Value>>,
    since: Option<f64>,
    until: Option<f64>,
    session_id: &'static str,
    origin: &'static str,
    repo: &'static str,
    /// Run the drain's budget gate instead of a try.
    gate: bool,
    /// What Python did: the drain status, then each row as `verifier/remember` or its reason.
    expect: &'static str,
}

fn flow(name: &'static str, group: &'static str, model: Vec<Answer>, door: Vec<Answer>) -> Flow {
    Flow {
        name,
        group,
        text: TEXT.to_owned(),
        note_lang: "",
        env: Vec::new(),
        model,
        door,
        rows: Some(Vec::new()),
        since: Some(1_700_000_000.5),
        until: Some(1_700_003_600.0),
        session_id: "s-flow",
        origin: "personal",
        repo: "omb",
        gate: false,
        expect: "",
    }
}

impl Flow {
    fn text(mut self, t: &str) -> Self {
        t.clone_into(&mut self.text);
        self
    }
    fn lang(mut self, l: &'static str) -> Self {
        self.note_lang = l;
        self
    }
    fn env(mut self, k: &'static str, v: &str) -> Self {
        self.env.push((k, v.to_owned()));
        self
    }
    fn rows(mut self, r: Option<Vec<Value>>) -> Self {
        self.rows = r;
        self
    }
    fn expect(mut self, e: &'static str) -> Self {
        self.expect = e;
        self
    }
    fn gate(mut self) -> Self {
        self.gate = true;
        self
    }
    fn who(mut self, session_id: &'static str, origin: &'static str, repo: &'static str) -> Self {
        (self.session_id, self.origin, self.repo) = (session_id, origin, repo);
        self
    }
    fn times(mut self, since: Option<f64>, until: Option<f64>) -> Self {
        (self.since, self.until) = (since, until);
        self
    }
}

fn spent(input: u64, output: u64) -> Value {
    json!({"ts": chrono::Utc::now().to_rfc3339(), "component": "distill-session", "event": "distill_resolution",
           "llm_input_tokens": input, "llm_output_tokens": output})
}

fn spent_at(ts: &str, input: u64) -> Value {
    json!({"ts": ts, "llm_input_tokens": input, "llm_output_tokens": 0})
}

fn flows() -> Vec<Flow> {
    let model = |texts: &[String]| texts.iter().map(|t| reply(t)).collect::<Vec<_>>();
    let door = |a: Answer| vec![a];
    let refusal = || {
        let mut m = message("{\"title\": \"cut\"}", IN, OUT);
        m["stop_reason"] = json!("refusal");
        ok(&m)
    };
    let max_tokens = || {
        let mut m = message("{\"title\": \"cut\"", IN, OUT);
        m["stop_reason"] = json!("max_tokens");
        ok(&m)
    };
    let mut out = vec![
        // ───────── one try, no chunks
        flow(
            "one-remembered",
            "one-shot",
            model(&[good()]),
            door(remembered()),
        ),
        flow(
            "one-duplicate",
            "one-shot",
            model(&[good()]),
            door(door_text("skipped — duplicate of note 5")),
        ),
        flow(
            "one-door-says-something-else",
            "one-shot",
            model(&[good()]),
            door(door_text("nothing to report")),
        ),
        flow(
            "one-compact",
            "one-shot",
            model(&[good()]),
            door(remembered()),
        )
        .env("BORING_DISTILL_RESOLUTION", "compact"),
        flow(
            "one-standard",
            "one-shot",
            model(&[good()]),
            door(remembered()),
        )
        .env("BORING_DISTILL_RESOLUTION", "standard"),
        flow(
            "one-forensic",
            "one-shot",
            model(&[good(), good()]),
            door(remembered()),
        )
        .env("BORING_DISTILL_RESOLUTION", "forensic"),
        flow(
            "one-bad-resolution-setting",
            "one-shot",
            model(&[good()]),
            door(remembered()),
        )
        .env("BORING_DISTILL_RESOLUTION", "loud"),
        flow(
            "one-lang-en",
            "one-shot",
            model(&[good()]),
            door(remembered()),
        )
        .lang("en"),
        flow(
            "one-lang-ja",
            "one-shot",
            model(&[good()]),
            door(remembered()),
        )
        .lang("ja"),
        flow(
            "one-lang-unknown",
            "one-shot",
            model(&[good()]),
            door(remembered()),
        )
        .lang("fr"),
        flow(
            "one-no-times",
            "one-shot",
            model(&[good()]),
            door(remembered()),
        )
        .times(None, None),
        flow(
            "one-since-zero",
            "one-shot",
            model(&[good()]),
            door(remembered()),
        )
        .times(Some(0.0), Some(1.9)),
        flow(
            "one-no-session-id",
            "one-shot",
            model(&[good()]),
            door(remembered()),
        )
        .who("", "personal", "omb"),
        flow(
            "one-non-ascii-names",
            "one-shot",
            model(&[good()]),
            door(remembered()),
        )
        .who("s-한글", "회사 \"x\"", "리포/📦"),
        // ───────── polish
        flow(
            "polish-applied",
            "polish",
            model(&[walled(), rewrite()]),
            door(remembered()),
        ),
        flow(
            "polish-lost-fact-then-ok",
            "polish",
            model(&[walled(), rewrite_lost_fact(), rewrite()]),
            door(remembered()),
        ),
        flow(
            "polish-lost-fact-twice",
            "polish",
            model(&[walled(), rewrite_lost_fact(), rewrite_lost_fact()]),
            door(remembered()),
        ),
        flow(
            "polish-missed-shape-then-ok",
            "polish",
            model(&[walled(), rewrite_no_list(), rewrite()]),
            door(remembered()),
        ),
        flow(
            "polish-no-body",
            "polish",
            model(&[walled(), json!({"x": 1}).to_string()]),
            door(remembered()),
        ),
        flow(
            "polish-refused",
            "polish",
            model(&[walled()]).into_iter().chain([refusal()]).collect(),
            door(remembered()),
        ),
        flow(
            "polish-lang-ko",
            "polish",
            model(&[
                note("수집 증거 확인 PR #159", &rich_body(&wall())),
                rewrite(),
            ]),
            door(remembered()),
        )
        .lang("ko"),
        // ───────── repair
        flow(
            "repair-ok",
            "repair",
            model(&[thin(), good()]),
            door(remembered()),
        ),
        flow(
            "repair-ok-then-polish",
            "repair",
            model(&[thin(), walled(), rewrite()]),
            door(remembered()),
        ),
        flow(
            "repair-skip-answer",
            "repair",
            model(&[thin(), skip()]),
            door(remembered()),
        ),
        flow(
            "repair-no-answer",
            "repair",
            model(&[thin(), "not json at all".to_owned()]),
            door(remembered()),
        ),
        flow(
            "repair-no-note",
            "repair",
            model(&[thin(), json!({"title": ""}).to_string()]),
            door(remembered()),
        ),
        flow(
            "repair-still-short",
            "repair",
            model(&[thin(), thin()]),
            door(remembered()),
        ),
        flow(
            "repair-answer-not-an-object",
            "repair",
            model(&[thin(), "[1, 2]".to_owned()]),
            door(remembered()),
        ),
        flow(
            "repair-compact",
            "repair",
            model(&[
                json!({"title": "t", "body": "text only", "claims": []}).to_string(),
                good(),
            ]),
            door(remembered()),
        )
        .env("BORING_DISTILL_RESOLUTION", "compact"),
        // ───────── the session ends with no note
        flow(
            "skip-by-model",
            "ends-early",
            model(&[skip()]),
            door(remembered()),
        ),
        flow(
            "skip-no-evidence",
            "ends-early",
            model(&[good()]),
            door(remembered()),
        )
        .text(BARE),
        flow(
            "skip-no-evidence-compact",
            "ends-early",
            model(&[good()]),
            door(remembered()),
        )
        .text(BARE)
        .env("BORING_DISTILL_RESOLUTION", "compact"),
        flow(
            "model-refused",
            "ends-early",
            vec![refusal()],
            door(remembered()),
        ),
        flow(
            "model-ran-out-of-tokens",
            "ends-early",
            vec![max_tokens()],
            door(remembered()),
        ),
        flow(
            "model-said-no-json",
            "ends-early",
            model(&["I cannot do that".to_owned()]),
            door(remembered()),
        ),
        flow(
            "model-http-error",
            "ends-early",
            vec![status(
                400,
                &json!({"type": "error", "error": {"type": "invalid_request_error", "message": "bad"}}),
            )],
            door(remembered()),
        ),
        flow(
            "note-without-title",
            "ends-early",
            model(&[json!({"title": "", "body": "b"}).to_string()]),
            door(remembered()),
        ),
        flow(
            "note-title-not-text",
            "ends-early",
            model(&[json!({"title": 5, "body": "b"}).to_string()]),
            door(remembered()),
        ),
        flow(
            "answer-is-a-list",
            "ends-early",
            model(&["[1, 2]".to_owned()]),
            door(remembered()),
        ),
        flow(
            "empty-answer-object",
            "ends-early",
            model(&["{}".to_owned()]),
            door(remembered()),
        ),
        // ───────── headings with nothing under them: Python's judgement, no correction
        flow(
            "headings-only-several",
            "headings",
            model(&[headings_note(), headings_note()]),
            door(remembered()),
        ),
        flow(
            "headings-only-repair-empty",
            "headings",
            model(&[headings_note(), "{}".to_owned()]),
            door(remembered()),
        ),
        flow(
            "headings-only-repair-no-answer",
            "headings",
            model(&[headings_note(), "nope".to_owned()]),
            door(remembered()),
        ),
        flow(
            "headings-only-repair-fixes",
            "headings",
            model(&[headings_note(), good()]),
            door(remembered()),
        ),
        flow(
            "headings-two-lines",
            "headings",
            model(&[headings_note_of("## 결과\n## 남은 일"), good()]),
            door(remembered()),
        ),
        flow(
            "heading-plus-prose",
            "headings",
            model(&[
                headings_note_of("## 배경\n실제 내용이 있다\n## 남은 일"),
                good(),
            ]),
            door(remembered()),
        ),
        flow(
            "heading-plus-prose-twice",
            "headings",
            model(&[
                headings_note_of("## 배경\n실제 내용이 있다\n## 남은 일"),
                headings_note_of("## 배경\n실제 내용이 있다"),
            ]),
            door(remembered()),
        ),
        // one line of nothing but titles
        flow(
            "title-bare-repair-fixes",
            "headings",
            model(&[headings_note_of("## 결과"), good()]),
            door(remembered()),
        ),
        flow(
            "title-bare-repair-empty",
            "headings",
            model(&[headings_note_of("## 결과"), headings_note_of("## 결과")]),
            door(remembered()),
        ),
        flow(
            "titles-one-line-repair-fixes",
            "headings",
            model(&[headings_note_of("## 배경 / 문제 ## 결정 ## 결과"), good()]),
            door(remembered()),
        ),
        flow(
            "titles-one-line-repair-empty",
            "headings",
            model(&[
                headings_note_of("## 배경 / 문제 ## 결정 ## 결과"),
                headings_note_of("## 배경 / 문제 ## 결정 ## 결과"),
            ]),
            door(remembered()),
        ),
        flow(
            "title-ja-repair-fixes",
            "headings",
            model(&[headings_note_of("## 結果"), good()]),
            door(remembered()),
        ),
        flow(
            "title-ja-repair-empty",
            "headings",
            model(&[headings_note_of("## 結果"), headings_note_of("## 結果")]),
            door(remembered()),
        ),
        flow(
            "title-en-repair-empty",
            "headings",
            model(&[
                headings_note_of("## Background / Problem"),
                headings_note_of("## Background / Problem"),
            ]),
            door(remembered()),
        ),
        // ───────── the door's answers
        flow(
            "door-5xx-then-ok",
            "door",
            model(&[good()]),
            vec![status(503, &json!({"e": 1})), remembered()],
        )
        .env("DISTILL_REMEMBER_RETRIES", "1"),
        flow(
            "door-5xx-always",
            "door",
            model(&[good()]),
            door(status(500, &json!({"e": 1}))),
        )
        .env("DISTILL_REMEMBER_RETRIES", "1"),
        flow(
            "door-4xx",
            "door",
            model(&[good()]),
            door(status(422, &json!({"e": 1}))),
        ),
        flow(
            "door-no-retries",
            "door",
            model(&[good()]),
            door(status(500, &json!({"e": 1}))),
        )
        .env("DISTILL_REMEMBER_RETRIES", "0"),
        flow(
            "door-negative-retries",
            "door",
            model(&[good()]),
            door(remembered()),
        )
        .env("DISTILL_REMEMBER_RETRIES", "-1"),
        flow(
            "door-error-refused",
            "door",
            model(&[good()]),
            door(ok(
                &json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -1, "message": "no", "data": {"outcome": "refused"}}}),
            )),
        ),
        flow(
            "door-error-other",
            "door",
            model(&[good()]),
            door(ok(
                &json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -1, "message": "no"}}),
            )),
        ),
        flow(
            "door-error-text",
            "door",
            model(&[good()]),
            door(ok(&json!({"error": "boom"}))),
        ),
        flow(
            "door-reply-not-json",
            "door",
            model(&[good()]),
            door(raw(200, "<html>")),
        ),
        flow(
            "door-reply-is-a-list",
            "door",
            model(&[good()]),
            door(ok(&json!([1]))),
        ),
        flow(
            "door-result-null",
            "door",
            model(&[good()]),
            door(ok(&json!({"result": null}))),
        ),
        flow(
            "door-no-result",
            "door",
            model(&[good()]),
            door(ok(&json!({"id": 1}))),
        ),
        flow(
            "door-content-not-a-list",
            "door",
            model(&[good()]),
            door(ok(&json!({"result": {"content": "x"}}))),
        ),
        flow(
            "door-text-not-text",
            "door",
            model(&[good()]),
            door(ok(
                &json!({"result": {"content": [{"type": "text", "text": 5}]}}),
            )),
        ),
        flow(
            "door-two-text-parts",
            "door",
            model(&[good()]),
            door(ok(
                &json!({"result": {"content": [{"type": "image"}, {"type": "text", "text": "remem"}, {"type": "text", "text": "bered"}]}}),
            )),
        ),
        flow(
            "door-bad-retries-setting",
            "door",
            model(&[good()]),
            door(remembered()),
        )
        .env("DISTILL_REMEMBER_RETRIES", "many"),
        // ───────── the Korean title retry
        flow(
            "ko-title-ok",
            "language",
            model(&[good_ko()]),
            door(remembered()),
        )
        .lang("ko"),
        flow(
            "ko-retry-gets-korean",
            "language",
            model(&[good(), good_ko()]),
            door(remembered()),
        )
        .lang("ko"),
        flow(
            "ko-retry-still-english",
            "language",
            model(&[good(), good()]),
            door(remembered()),
        )
        .lang("ko"),
        flow(
            "ko-retry-no-answer",
            "language",
            model(&[good(), "nope".to_owned()]),
            door(remembered()),
        )
        .lang("ko"),
        flow(
            "ko-retry-title-missing",
            "language",
            model(&[good(), json!({"body": "b"}).to_string()]),
            door(remembered()),
        )
        .lang("ko"),
        flow(
            "ko-retry-title-not-text",
            "language",
            model(&[good(), json!({"title": 7}).to_string()]),
            door(remembered()),
        )
        .lang("ko"),
        flow(
            "ko-title-not-text",
            "language",
            model(&[json!({"title": 7, "body": "b"}).to_string()]),
            door(remembered()),
        )
        .lang("ko"),
        flow(
            "ko-answer-is-a-list",
            "language",
            model(&["[1]".to_owned()]),
            door(remembered()),
        )
        .lang("ko"),
        flow(
            "ko-skip-with-english-title",
            "language",
            model(&[json!({"skip": true, "title": "english"}).to_string()]),
            door(remembered()),
        )
        .lang("ko"),
        flow(
            "en-no-language-retry",
            "language",
            model(&[good()]),
            door(remembered()),
        )
        .lang("en"),
    ];
    out.extend(chunk_flows());
    out.extend(budget_flows());
    out.extend(head_flows());
    out
}

// ───────────────────────── the verifier's 47 heading forms ─────────────────────────

const KO: [&str; 7] = [
    "배경 / 문제",
    "현재 상태",
    "목표 상태",
    "결정",
    "근거 / 검증",
    "결과",
    "남은 일",
];
const JA: [&str; 7] = [
    "背景 / 問題",
    "現状",
    "あるべき姿",
    "決定",
    "根拠 / 検証",
    "結果",
    "残件",
];
const EN: [&str; 7] = [
    "Background / Problem",
    "As-Is",
    "To-Be",
    "Decision",
    "Evidence",
    "Result",
    "Next",
];
/// The prompt's own description of each section, copied into a heading by some models.
const DESC: [&str; 7] = [
    "what was being solved and why it mattered",
    "the previous or current state before the change",
    "the intended target state after the change",
    "what was decided, with the reason",
    "commands, PRs, ids, counts",
    "what changed and what was verified",
    "unfinished work or next action",
];
const KO_NFD: [&str; 7] = [
    "\u{1107}\u{1162}\u{1100}\u{1167}\u{11bc}\u{20}\u{2f}\u{20}\u{1106}\u{116e}\u{11ab}\u{110c}\u{1166}",
    "\u{1112}\u{1167}\u{11ab}\u{110c}\u{1162}\u{20}\u{1109}\u{1161}\u{11bc}\u{1110}\u{1162}",
    "\u{1106}\u{1169}\u{11a8}\u{1111}\u{116d}\u{20}\u{1109}\u{1161}\u{11bc}\u{1110}\u{1162}",
    "\u{1100}\u{1167}\u{11af}\u{110c}\u{1165}\u{11bc}",
    "\u{1100}\u{1173}\u{11ab}\u{1100}\u{1165}\u{20}\u{2f}\u{20}\u{1100}\u{1165}\u{11b7}\u{110c}\u{1173}\u{11bc}",
    "\u{1100}\u{1167}\u{11af}\u{1100}\u{116a}",
    "\u{1102}\u{1161}\u{11b7}\u{110b}\u{1173}\u{11ab}\u{20}\u{110b}\u{1175}\u{11af}",
];

/// The verifier's 47 forms of "a note that is only section titles", at one resolution level: the
/// sections the level asks for, each titled as the model might write it, joined as given.
fn head_forms(level: &str) -> Vec<(&'static str, String)> {
    let idx: Vec<usize> = match level {
        "compact" => vec![0, 5],
        "standard" => vec![0, 3, 5],
        _ => (0..7).collect(),
    };
    let mk = |titles: &[String], f: &dyn Fn(usize, &str) -> String, sep: &str| {
        idx.iter()
            .map(|&i| f(i, &titles[i]))
            .collect::<Vec<_>>()
            .join(sep)
    };
    let own = |t: &[&str; 7]| t.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let (ko, ja, en) = (own(&KO), own(&JA), own(&EN));
    let h = |_: usize, t: &str| format!("## {t}");
    let with =
        |pre: &'static str, post: &'static str| move |_: usize, t: &str| format!("{pre}{t}{post}");
    let tail = |f: String| f;
    let slash = |to: &str| ko.iter().map(|t| t.replace(" / ", to)).collect::<Vec<_>>();
    let words: Vec<String> = [
        "문제점",
        "현재 상황",
        "목표",
        "결정사항",
        "근거",
        "결과 요약",
        "다음 할 일",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let plural: Vec<String> = [
        "Problems",
        "As-Is",
        "To-Be",
        "Decisions",
        "Evidence",
        "Results",
        "Next",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let spaced: Vec<String> = [
        "Background",
        "As Is",
        "To Be",
        "Decision",
        "Evidence",
        "Result",
        "Next Steps",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let lower: Vec<String> = en.iter().map(|t| t.to_lowercase()).collect();
    let upper: Vec<String> = en.iter().map(|t| t.to_uppercase()).collect();
    let nfd = own(&KO_NFD);
    vec![
        ("ko-bare-one-line", mk(&ko, &h, " ")),
        ("ko-colon", mk(&ko, &with("## ", ":"), " ")),
        ("ko-fullwidth-colon", mk(&ko, &with("## ", "："), " ")),
        ("ko-bold", mk(&ko, &with("## **", "**"), " ")),
        ("ko-paren", mk(&ko, &with("## ", " (요약)"), " ")),
        (
            "ko-number-dot",
            mk(&ko, &|i, t| format!("## {}. {t}", i + 1), " "),
        ),
        (
            "ko-number-paren",
            mk(&ko, &|i, t| format!("## {}) {t}", i + 1), " "),
        ),
        ("ko-dash", mk(&ko, &with("## ", " —"), " ")),
        ("ko-period", mk(&ko, &with("## ", "."), " ")),
        ("ko-bracket", mk(&ko, &with("## [", "]"), " ")),
        ("ko-none", mk(&ko, &with("## ", " 없음"), " ")),
        ("ko-hyphen", mk(&ko, &with("## ", " -"), " ")),
        ("ko-na", mk(&ko, &with("## ", " N/A"), " ")),
        ("ko-dots", mk(&ko, &with("## ", " ..."), " ")),
        ("ko-level-1", mk(&ko, &with("# ", ""), " ")),
        ("ko-level-3", mk(&ko, &with("### ", ""), " ")),
        ("ko-closing-marks", mk(&ko, &with("## ", " ##"), " ")),
        ("ko-emoji", mk(&ko, &with("## ✅ ", ""), " ")),
        ("ko-slash-tight", mk(&slash("/"), &h, " ")),
        ("ko-slash-fullwidth", mk(&slash("／"), &h, " ")),
        ("ko-middle-dot", mk(&slash("·"), &h, " ")),
        ("ko-variant-words", mk(&words, &h, " ")),
        ("en-bare", mk(&en, &h, " ")),
        ("en-lower", mk(&lower, &h, " ")),
        ("en-upper", mk(&upper, &h, " ")),
        ("en-plural", mk(&plural, &h, " ")),
        ("en-as-is-next-steps", mk(&spaced, &h, " ")),
        ("en-colon", mk(&en, &with("## ", ":"), " ")),
        ("ja-bare", mk(&ja, &h, " ")),
        ("ja-fullwidth-colon", mk(&ja, &with("## ", "："), " ")),
        ("ko-nfd", mk(&nfd, &h, " ")),
        (
            "prompt-description-copied",
            mk(&en, &|i, t| format!("## {t} — {}", DESC[i]), " "),
        ),
        ("fullwidth-hash", mk(&ko, &with("＃＃ ", ""), " ")),
        ("bold-only-one-line", mk(&ko, &with("**", "**"), " ")),
        ("multi-line-bare", mk(&ko, &h, "\n")),
        ("multi-line-colon", mk(&ko, &with("## ", ":"), "\n\n")),
        ("multi-line-bold", mk(&ko, &with("**", "**"), "\n")),
        (
            "multi-line-empty-bullet",
            mk(&ko, &|_, t| format!("## {t}\n-"), "\n"),
        ),
        (
            "multi-line-none-under",
            mk(&ko, &|_, t| format!("## {t}\n없음"), "\n"),
        ),
        (
            "multi-line-zero-width-under",
            mk(&ko, &|_, t| format!("## {t}\n\u{200b}"), "\n"),
        ),
        ("joined-by-literal-backslash-n", mk(&ko, &h, "\\n")),
        ("joined-by-cr", mk(&ko, &h, "\r")),
        ("joined-by-u2028", mk(&ko, &h, "\u{2028}")),
        ("joined-by-form-feed", mk(&ko, &h, "\u{c}")),
        ("tab-after-marks", mk(&ko, &with("##\t", ""), " ")),
        ("nbsp-after-marks", mk(&ko, &with("##\u{a0}", ""), " ")),
        (
            "titles-then-one-colon",
            tail(format!("{}:", mk(&ko, &h, " "))),
        ),
    ]
}

/// What the verifier's other samples looked like: a sentence after the title, prose, a title with
/// one line under it.
const HEAD_REAL: [(&str, &str); 6] = [
    (
        "real-lines-with-sentences",
        "## 배경 / 문제 CI 가 2m10s 걸려 실패\n## 현재 상태 재시도 없음\n## 목표 상태 초록\n## 결정 재시도 2번으로 정함\n## 근거 / 검증 PR #159 8 checks 통과\n## 결과 모두 통과\n## 남은 일 문서 고침",
    ),
    (
        "real-one-line-with-sentences",
        "## 배경 / 문제 CI 가 2m10s 걸려 실패 ## 현재 상태 재시도 없음 ## 목표 상태 초록 ## 결정 재시도 2번으로 정함 ## 근거 / 검증 PR #159 8 checks 통과 ## 결과 모두 통과 ## 남은 일 문서 고침",
    ),
    (
        "real-title-then-title-with-sentence",
        "## 결과\n## PR #159 병합, 8 checks 통과",
    ),
    ("real-short-prose-line", "PR #159 병합함. 8 checks 통과."),
    ("real-title-then-prose", "## 결과\nPR #159 병합함."),
    ("real-prose-then-empty-title", "PR #159 병합함.\n## 남은 일"),
];

fn head_note(body: &str) -> String {
    json!({"title": "수집 PR #159", "body": body, "tags": ["x"], "tools": [], "concepts": [], "claims": claims()})
        .to_string()
}

/// The 47 forms (two levels) on three paths, and the other samples on the single, repair and chunk
/// paths, each against the real Python: a draft that is the form (then a sound repair), a repair
/// that is the form (after a draft too short to pass), and chunks that are the form.
fn head_flows() -> Vec<Flow> {
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    let reply_all = |texts: &[String]| texts.iter().map(|t| reply(t)).collect::<Vec<_>>();
    let text6 = turns(6);
    let first_good = note("first", &rich_body(EVIDENCE));
    let mut out = Vec::new();
    let mut add = |name: &str, level: &str, body: &str| {
        let single = flow(
            leak(format!("{name}/{level}/single")),
            "heads-single",
            reply_all(&[head_note(body), good()]),
            vec![remembered()],
        )
        .env("BORING_DISTILL_RESOLUTION", level);
        let repair = flow(
            leak(format!("{name}/{level}/repair")),
            "heads-repair",
            reply_all(&[head_note("짧은 글"), head_note(body), "{}".to_owned()]),
            vec![remembered()],
        )
        .env("BORING_DISTILL_RESOLUTION", level);
        let chunk = flow(
            leak(format!("{name}/{level}/chunk")),
            "heads-chunk",
            reply_all(&[head_note(body), head_note(body), head_note(body)]),
            vec![remembered()],
        )
        .text(&text6)
        .env("DISTILL_CLAMP", "260")
        .env("BORING_DISTILL_RESOLUTION", level);
        let chunk_after_good = flow(
            leak(format!("{name}/{level}/chunk-after-good")),
            "heads-chunk",
            reply_all(&[first_good.clone(), head_note(body), head_note(body)]),
            vec![remembered()],
        )
        .text(&text6)
        .env("DISTILL_CLAMP", "260")
        .env("BORING_DISTILL_RESOLUTION", level);
        out.extend([single, repair, chunk, chunk_after_good]);
    };
    for level in ["compact", "evidence"] {
        for (name, body) in head_forms(level) {
            add(name, level, &body);
        }
    }
    for (name, body) in HEAD_REAL {
        add(name, "evidence", body);
    }
    out
}

fn long(n: usize, clamp: &str) -> (String, String) {
    (turns(n), clamp.to_owned())
}

fn chunk_flows() -> Vec<Flow> {
    let model = |texts: &[String]| texts.iter().map(|t| reply(t)).collect::<Vec<_>>();
    let n = |t: &str| note(t, &rich_body(EVIDENCE));
    let (text6, clamp) = long(6, "260");
    let chunky = |name: &'static str, answers: Vec<Answer>| {
        flow(name, "chunks", answers, vec![remembered()])
            .text(&text6)
            .env("DISTILL_CLAMP", &clamp)
    };
    vec![
        chunky(
            "chunks-all-answered",
            model(&[n("first"), n("second"), n("third")]),
        ),
        chunky(
            "chunks-one-skipped",
            model(&[n("first"), skip(), n("third")]),
        ),
        chunky(
            "chunks-one-unanswered",
            model(&[n("first"), "nope".to_owned(), n("third")]),
        ),
        chunky(
            "chunks-two-unanswered",
            model(&["nope".to_owned(), n("second"), "nope".to_owned()]),
        ),
        chunky("chunks-all-skipped", model(&[skip(), skip(), skip()])),
        chunky(
            "chunks-all-unanswered",
            model(&["nope".to_owned(), "nope".to_owned(), "nope".to_owned()]),
        ),
        chunky("chunks-cap-two", model(&[n("first"), n("second")]))
            .env("BORING_DISTILL_MAX_CHUNKS", "2"),
        chunky("chunks-cap-one", model(&[n("first")])).env("BORING_DISTILL_MAX_CHUNKS", "1"),
        chunky("chunks-cap-bad", model(&[n("first")])).env("BORING_DISTILL_MAX_CHUNKS", "0"),
        chunky("chunks-cap-not-a-number", model(&[n("first")]))
            .env("BORING_DISTILL_MAX_CHUNKS", "x"),
        chunky(
            "chunks-thin-notes-give-up",
            model(&[thin(), thin(), thin()]),
        ),
        chunky(
            "chunks-note-without-title",
            model(&[
                json!({"title": "", "body": "b"}).to_string(),
                n("second"),
                n("third"),
            ]),
        ),
        chunky(
            "chunks-empty-answer",
            model(&["{}".to_owned(), n("second"), n("third")]),
        ),
        chunky(
            "chunks-answer-is-a-list",
            model(&["[1]".to_owned(), n("second"), n("third")]),
        ),
        chunky(
            "chunks-heading-only-body",
            model(&[
                json!({"title": "t", "body": "## 결과 모두 통과", "claims": claims()}).to_string(),
                n("second"),
                n("third"),
            ]),
        ),
        chunky(
            "chunks-ko-retry",
            model(&[n("first"), n("second"), n("third"), n("retry")]),
        )
        .lang("ko"),
        chunky(
            "chunks-door-fails",
            model(&[n("first"), n("second"), n("third")]),
        ),
        chunky("chunks-clamp-bad", model(&[n("first")])).env("DISTILL_CLAMP", "wide"),
        chunky(
            "chunks-clamp-ingest",
            model(&[n("first"), n("second"), n("third")]),
        )
        .env("DISTILL_CLAMP", "")
        .env("INGEST_CLAMP", "260"),
        flow(
            "chunks-zero-clamp",
            "chunks",
            model(&[good()]),
            vec![remembered()],
        )
        .env("DISTILL_CLAMP", "0"),
        flow(
            "chunks-text-just-under-clamp",
            "chunks",
            model(&[good()]),
            vec![remembered()],
        )
        .env("DISTILL_CLAMP", &TEXT.chars().count().to_string()),
        flow(
            "chunks-text-one-over-clamp",
            "chunks",
            model(&[n("first"), n("second")]),
            vec![remembered()],
        )
        .env("DISTILL_CLAMP", &(TEXT.chars().count() - 1).to_string()),
        flow(
            "chunks-no-turn-markers",
            "chunks",
            model(&[n("first"), n("second"), n("third")]),
            vec![remembered()],
        )
        .text(&format!(
            "PR #159 and 8 checks and 2m10s {}",
            "plain words ".repeat(60)
        ))
        .env("DISTILL_CLAMP", "300"),
    ]
}

fn budget_flows() -> Vec<Flow> {
    let model = |texts: &[String]| texts.iter().map(|t| reply(t)).collect::<Vec<_>>();
    let n = |t: &str| note(t, &rich_body(EVIDENCE));
    let text6 = turns(6);
    let chunky = |name: &'static str, answers: Vec<Answer>| {
        flow(name, "budget", answers, vec![remembered()])
            .text(&text6)
            .env("DISTILL_CLAMP", "260")
    };
    let gate = |name: &'static str| flow(name, "budget", vec![], vec![]).gate();
    vec![
        chunky("budget-stops-after-two", model(&[n("first"), n("second"), n("third")])).env("BORING_DISTILL_DAILY_USD", "0.00005"),
        chunky("budget-stops-at-start", model(&[n("first")])).rows(Some(vec![spent(10_000_000, 0)])),
        chunky("budget-stops-after-unanswered", model(&["nope".to_owned(), n("second"), n("third")])).env("BORING_DISTILL_DAILY_USD", "0.000019").expect("deferred|"),
        chunky("budget-read-fails", model(&[n("first")])).rows(None),
        chunky("budget-row-without-time", model(&[n("first")])).rows(Some(vec![json!({"llm_input_tokens": 5})])),
        chunky("budget-yesterday-not-counted", model(&[n("first"), n("second"), n("third")]))
            .rows(Some(vec![spent_at("2020-01-01T00:00:00+00:00", 90_000_000)])),
        chunky("budget-bad-knob", model(&[n("first")])).env("BORING_DISTILL_PRICE_IN_PER_MTOK", "cheap"),
        chunky("budget-negative-knob", model(&[n("first")])).env("BORING_DISTILL_PRICE_OUT_PER_MTOK", "-0.5"),
        chunky("budget-blank-knob", model(&[n("first"), n("second"), n("third")])).env("BORING_DISTILL_DAILY_USD", "  "),
        chunky("budget-bad-sink-timeout", model(&[n("first")])).env("BORING_EVENT_SINK_TIMEOUT", "soon"),
        gate("gate-empty-day").rows(Some(vec![])).expect("none|"),
        gate("gate-within").rows(Some(vec![spent(1_000_000, 0)])),
        gate("gate-at-limit").rows(Some(vec![spent(10_000_000, 0)])),
        gate("gate-over-limit").rows(Some(vec![spent(10_000_000, 0), spent(0, 1_000_000)])),
        gate("gate-limit-half-cent").rows(Some(vec![spent(1_250_000, 0)])).env("BORING_DISTILL_DAILY_USD", "0.125"),
        gate("gate-limit-three-eighths").rows(Some(vec![spent(3_750_000, 0)])).env("BORING_DISTILL_DAILY_USD", "0.375"),
        gate("gate-read-fails").rows(None),
        gate("gate-unparseable-time").rows(Some(vec![json!({"ts": "yesterday", "llm_input_tokens": 1})])),
        gate("gate-null-time").rows(Some(vec![json!({"ts": null})])),
        gate("gate-number-time").rows(Some(vec![json!({"ts": 5})])),
        gate("gate-time-without-offset").rows(Some(vec![json!({"ts": "2020-01-01T00:00:00", "llm_input_tokens": 9})])),
        gate("gate-date-only-time").rows(Some(vec![json!({"ts": "2020-01-01", "llm_input_tokens": 9})])),
        gate("gate-old-rows-have-no-tokens").rows(Some(vec![json!({"ts": chrono::Utc::now().to_rfc3339()})])),
        gate("gate-null-tokens").rows(Some(vec![json!({"ts": chrono::Utc::now().to_rfc3339(), "llm_input_tokens": null, "llm_output_tokens": 0})])),
        gate("gate-text-tokens").rows(Some(vec![json!({"ts": chrono::Utc::now().to_rfc3339(), "llm_input_tokens": "5"})])),
        gate("gate-list-tokens").rows(Some(vec![json!({"ts": chrono::Utc::now().to_rfc3339(), "llm_input_tokens": [5]})])),
        gate("gate-text-tokens-of-another-day").rows(Some(vec![json!({"ts": "2020-01-01T00:00:00+00:00", "llm_input_tokens": "5"})])),
        gate("gate-bad-knob").rows(Some(vec![])).env("BORING_DISTILL_DAILY_USD", "$1"),
        gate("gate-zero-limit").rows(Some(vec![])).env("BORING_DISTILL_DAILY_USD", "0"),
        gate("gate-nan-limit").rows(Some(vec![spent(1, 1)])).env("BORING_DISTILL_DAILY_USD", "nan"),
        gate("gate-underscored-knob").rows(Some(vec![spent(1_000_000, 0)])).env("BORING_DISTILL_DAILY_USD", "1_0"),
        gate("gate-exponent-knob").rows(Some(vec![spent(1_000_000, 0)])).env("BORING_DISTILL_DAILY_USD", "1e-1"),
        gate("gate-full-page").rows(Some((0..1000).map(|_| spent(1, 1)).collect())),
        gate("gate-page-just-short").rows(Some((0..999).map(|_| spent(1, 1)).collect())),
        gate("gate-entries-are-not-a-list").rows(Some(vec![])).env("BORING_EVENT_SINK_URL_REPLY", "bad"),
        gate("gate-bad-sink-timeout").rows(Some(vec![])).env("BORING_EVENT_SINK_TIMEOUT", "nan"),
    ]
}

// ───────────────────────── running a scene ─────────────────────────

#[derive(Debug)]
struct Ran {
    /// The drain status and reason, or the gate's reason / crash.
    ended: Value,
    spool: Vec<Value>,
    model: Vec<Seen>,
    door: Vec<Seen>,
    posted: Vec<Value>,
    reads: Vec<String>,
}

fn pairs(f: &Flow, work: &Path, urls: &Urls) -> Vec<(String, String)> {
    let path = |name: &str| work.join(name).to_string_lossy().into_owned();
    let mut p: Vec<(String, String)> = vec![
        ("HOME".into(), work.to_string_lossy().into_owned()),
        ("BORING_CONFIG".into(), path("boring.json")),
        ("BORING_DISTILL_BASE_URL".into(), urls.model.clone()),
        ("BORING_DISTILL_PROVIDER".into(), "anthropic".into()),
        ("BORING_DISTILL_API_KEY".into(), "sk-test-claude".into()),
        ("BORING_DISTILL_MODEL".into(), "test-model".into()),
        ("BORING_DOOR_URL".into(), urls.door.clone()),
        ("BORING_EVENT_SINK".into(), "both".into()),
        (
            "BORING_EVENT_SINK_URL".into(),
            format!("{}/events", urls.events),
        ),
        ("BORING_EVENT_LOG".into(), path("events.ndjson")),
        ("BORING_EVENT_SINK_TIMEOUT".into(), "5".into()),
        ("DISTILL_REMEMBER_TIMEOUT".into(), "10".into()),
    ];
    for (k, v) in &f.env {
        p.retain(|(name, _)| name != k);
        p.push(((*k).to_owned(), v.clone()));
    }
    p
}

struct Urls {
    model: String,
    door: String,
    events: String,
}

fn entries(f: &Flow) -> Answer {
    match &f.rows {
        None => status(500, &json!({"error": "down"})),
        Some(rows)
            if f.env
                .iter()
                .any(|(k, _)| *k == "BORING_EVENT_SINK_URL_REPLY") =>
        {
            let _ = rows;
            ok(&json!({"entries": "not a list"}))
        }
        Some(rows) => ok(&json!({"entries": rows})),
    }
}

fn mask(mut row: Value) -> Value {
    if let Some(o) = row.as_object_mut() {
        o.remove("ts");
        if let Some(otel) = o.get_mut("otel").and_then(Value::as_object_mut) {
            otel.remove("observed_timestamp");
            otel.remove("time_unix_nano");
            if let Some(a) = otel.get_mut("attributes").and_then(Value::as_object_mut) {
                a.remove("ts");
            }
        }
    }
    row
}

fn read_spool(work: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(work.join("events.ndjson")) else {
        return Vec::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| mask(serde_json::from_str(l).unwrap()))
        .collect()
}

fn item_json(f: &Flow) -> Value {
    json!({"session_id": f.session_id, "agent": "claude-code", "origin": f.origin, "repo": f.repo,
           "text": f.text, "enqueued_at": 1_700_000_000.0, "since": f.since, "until": f.until})
}

fn fakes(f: &Flow) -> (Fake, Fake, Fake) {
    (
        Fake::start(f.model.clone()),
        Fake::start(f.door.clone()),
        Fake::start_with_gets(vec![ok(&json!({"ok": true}))], vec![entries(f)]),
    )
}

fn collect(f: &Flow, work: &Path, ended: Value, fakes: &(Fake, Fake, Fake)) -> Ran {
    let _ = f;
    let events = fakes.2.seen();
    Ran {
        ended,
        spool: read_spool(work),
        model: fakes.0.seen(),
        door: fakes.1.seen(),
        posted: events
            .iter()
            .filter(|s| s.method == "POST")
            .map(|s| mask(s.body.clone()))
            .collect(),
        reads: events
            .iter()
            .filter(|s| s.method == "GET")
            .map(|s| s.query.clone())
            .collect(),
    }
}

fn run_python(f: &Flow, work: &Path) -> Ran {
    python_ready();
    std::fs::create_dir_all(work).unwrap();
    let boring = if f.note_lang.is_empty() {
        json!({})
    } else {
        json!({"note_lang": f.note_lang})
    };
    std::fs::write(work.join("boring.json"), boring.to_string()).unwrap();
    let case = if f.gate {
        json!({"op": "gate"})
    } else {
        json!({"op": "attempt", "item": item_json(f)})
    };
    std::fs::write(work.join("case.json"), case.to_string()).unwrap();
    let fakes = fakes(f);
    let urls = Urls {
        model: fakes.0.url(),
        door: fakes.1.url(),
        events: fakes.2.url(),
    };
    let mut cmd = Command::new(python());
    cmd.arg(fixtures().join("run_distill.py"))
        .arg(work.join("case.json"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("PYTHONPATH", root().join("src"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .current_dir(work)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in pairs(f, work, &urls) {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}: python failed: {}",
        f.name,
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().last().unwrap_or_default();
    let ended: Value = serde_json::from_str(line)
        .unwrap_or_else(|e| panic!("{}: python said {e}: {stdout}", f.name));
    collect(f, work, ended, &fakes)
}

fn run_rust(f: &Flow, work: &Path) -> Ran {
    std::fs::create_dir_all(work).unwrap();
    let boring = if f.note_lang.is_empty() {
        json!({})
    } else {
        json!({"note_lang": f.note_lang})
    };
    std::fs::write(work.join("boring.json"), boring.to_string()).unwrap();
    let fakes = fakes(f);
    let urls = Urls {
        model: fakes.0.url(),
        door: fakes.1.url(),
        events: fakes.2.url(),
    };
    let owned = pairs(f, work, &urls);
    let refs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let env = Env::from_pairs(&refs);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let ended = rt.block_on(async {
        let mut out = Outcome::default();
        let ended = if f.gate {
            match budget::drain_reason(&env, &mut out).await {
                Ok(reason) => json!({"reason": reason}),
                Err(c) => json!({"crash": c.0.split(':').next().unwrap_or_default()}),
            }
        } else {
            let session = Session {
                text: &f.text,
                origin: f.origin,
                repo: f.repo,
                session_id: f.session_id,
                since: f.since,
                until: f.until,
            };
            match distill_session(&env, session, &mut out).await {
                DistillResult::Ok => json!({"status": "ok", "reason": ""}),
                DistillResult::Failed(r) => json!({"status": "failed", "reason": r}),
                DistillResult::Deferred(r) => json!({"status": "deferred", "reason": r}),
            }
        };
        assert!(
            !out.stderr.contains("sk-test-claude"),
            "{}: the key reached stderr",
            f.name
        );
        ended
    });
    collect(f, work, ended, &fakes)
}

fn row_tag(row: &Value) -> String {
    row.get("reason").and_then(Value::as_str).map_or_else(
        || {
            format!(
                "{}/{}",
                row["verifier_status"].as_str().unwrap_or("?"),
                row["remember_status"].as_str().unwrap_or("?")
            )
        },
        str::to_owned,
    )
}

fn signature(ran: &Ran) -> String {
    let head = match ran.ended["status"].as_str() {
        Some(status) => status.to_owned(),
        None if ran.ended.get("crash").is_some() => format!("crash:{}", ran.ended["crash"]),
        None => ran.ended["reason"].as_str().unwrap_or("none").to_owned(),
    };
    let rows: Vec<String> = ran.spool.iter().map(row_tag).collect();
    format!("{head}|{}", rows.join(","))
}

fn requests(seen: &[Seen]) -> Vec<(String, String, Value)> {
    seen.iter()
        .map(|s| (s.method.clone(), s.path.clone(), s.body.clone()))
        .collect()
}

/// The budget read's query with the hour count taken out (it moves with the clock).
fn read_shape(q: &str) -> String {
    q.split('&')
        .filter(|p| !p.starts_with("since_hours="))
        .collect::<Vec<_>>()
        .join("&")
}

fn hours(q: &str) -> i64 {
    q.split('&')
        .find_map(|p| p.strip_prefix("since_hours="))
        .and_then(|h| h.parse().ok())
        .unwrap_or(-1)
}

fn same(f: &Flow, py: &Ran, rs: &Ran) {
    let name = f.name;
    assert_eq!(py.ended, rs.ended, "{name}: how it ended");
    assert_eq!(
        requests(&py.model),
        requests(&rs.model),
        "{name}: what the model was asked"
    );
    let door = |r: &Ran| {
        r.door
            .iter()
            .map(|s| {
                (
                    s.method.clone(),
                    s.path.clone(),
                    s.content_type.clone(),
                    s.raw.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(door(py), door(rs), "{name}: what the door was asked");
    assert_eq!(py.spool, rs.spool, "{name}: the rows written");
    assert_eq!(py.posted, rs.posted, "{name}: the rows sent to the engine");
    assert_eq!(
        py.reads.len(),
        rs.reads.len(),
        "{name}: how often the day was read"
    );
    for (a, b) in py.reads.iter().zip(&rs.reads) {
        assert_eq!(read_shape(a), read_shape(b), "{name}: the day's read");
        assert!(
            (hours(a) - hours(b)).abs() <= 1,
            "{name}: hours back {a} vs {b}"
        );
    }
}

/// Both sides of every scene, four scenes at a time (each is mostly a Python start-up).
fn run_all(flows: &[Flow]) -> Vec<(Ran, Ran)> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let done: Vec<Mutex<Option<(Ran, Ran)>>> = flows.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(f) = flows.get(i) else { break };
                    let tmp = tempfile::tempdir().unwrap();
                    let py = run_python(f, &tmp.path().join("py"));
                    let rs = run_rust(f, &tmp.path().join("rs"));
                    *done[i].lock().unwrap() = Some((py, rs));
                }
            });
        }
    });
    done.into_iter()
        .map(|m| m.into_inner().unwrap().unwrap())
        .collect()
}

pub fn compare_all() {
    python_ready();
    let flows = flows();
    let ran = run_all(&flows);
    // (group, scenes, equal, equal but for the one extra row Rust writes)
    let mut by_group: Vec<(&str, usize, usize, usize)> = Vec::new();
    let mut heads_accepted: Vec<(&str, usize)> = Vec::new();
    for (f, (py, rs)) in flows.iter().zip(&ran) {
        if std::env::var("DISTILL_SCENES_SHOW").is_ok() {
            eprintln!("SCENE {} => {}", f.name, signature(py));
        }
        if !f.expect.is_empty() {
            assert_eq!(
                signature(py),
                f.expect,
                "{}: the scene did not take the path it was written for",
                f.name
            );
        }
        if !by_group.iter().any(|g| g.0 == f.group) {
            by_group.push((f.group, 0, 0, 0));
        }
        let g = by_group.iter_mut().find(|g| g.0 == f.group).unwrap();
        g.1 += 1;
        if f.group.starts_with("heads-") {
            // how often Python accepted the form: the other way is `failed`
            let accepted = signature(py).starts_with("ok");
            match heads_accepted.iter_mut().find(|h| h.0 == f.group) {
                Some(h) => h.1 += usize::from(accepted),
                None => heads_accepted.push((f.group, usize::from(accepted))),
            }
        }
        if is_known_difference(f, py, rs) {
            g.3 += 1;
        } else {
            same(f, py, rs);
            g.2 += 1;
        }
    }
    for (group, total, equal, extra) in &by_group {
        eprintln!(
            "flow scenes, {group}: {} of {total} equal ({extra} of them with the extra row)",
            equal + extra
        );
    }
    for (group, accepted) in &heads_accepted {
        let total = by_group.iter().find(|g| g.0 == *group).map_or(0, |g| g.1);
        eprintln!("  {group}: python took {accepted} of {total} as a finished note");
    }
    let (total, equal, extra) = by_group
        .iter()
        .fold((0, 0, 0), |a, g| (a.0 + g.1, a.1 + g.2, a.2 + g.3));
    eprintln!(
        "flow scenes: {} of {total} equal ({extra} of them with the extra row)",
        equal + extra
    );
}

// ───────────────────────── where Rust differs on purpose ─────────────────────────

/// A scene whose only difference is the extra row for tokens that Python never wrote. The extra row
/// must be the last one, say why the run ended, and carry the tokens the model spent.
fn is_known_difference(f: &Flow, py: &Ran, rs: &Ran) -> bool {
    if rs.spool.len() != py.spool.len() + 1 || py.spool.as_slice() != &rs.spool[..py.spool.len()] {
        return false;
    }
    let extra = rs.spool.last().unwrap();
    let calls = extra["llm_calls"].as_u64().unwrap_or(0);
    let asked = u64::try_from(rs.model.len()).unwrap();
    assert!(
        calls >= 1 && calls <= asked,
        "{}: the extra row counts {calls} of {asked} calls",
        f.name
    );
    assert_eq!(
        extra["llm_input_tokens"].as_u64(),
        Some(calls * IN),
        "{}",
        f.name
    );
    assert_eq!(
        extra["llm_output_tokens"].as_u64(),
        Some(calls * OUT),
        "{}",
        f.name
    );
    assert_eq!(
        extra["status"], "ok",
        "{}: the extra row is not a failed verdict",
        f.name
    );
    assert_eq!(extra["verifier_status"], "skipped", "{}", f.name);
    assert_eq!(extra["remember_status"], "skipped", "{}", f.name);
    assert_eq!(extra["workflow_node"], "skipped", "{}", f.name);
    let known = drudge::distill::resolution_event::UNFINISHED_REASONS;
    assert!(
        known.contains(&extra["reason"].as_str().unwrap_or("")),
        "{}: reason {}",
        f.name,
        extra["reason"]
    );
    // everything else the same
    let trimmed = Ran {
        ended: rs.ended.clone(),
        spool: rs.spool[..py.spool.len()].to_vec(),
        model: rs.model.clone(),
        door: rs.door.clone(),
        posted: rs.posted[..py.posted.len()].to_vec(),
        reads: rs.reads.clone(),
    };
    assert_eq!(
        rs.posted.len(),
        py.posted.len() + 1,
        "{}: the extra row is sent to the engine too",
        f.name
    );
    same(f, py, &trimmed);
    true
}

/// The spool's rows with the clock put back: the day's sum and doctor's d4 read `ts`.
fn stamped(rows: &[Value]) -> Vec<serde_json::Map<String, Value>> {
    rows.iter()
        .map(|r| {
            let mut m = r.as_object().unwrap().clone();
            m.insert("ts".to_owned(), json!(chrono::Utc::now().to_rfc3339()));
            m
        })
        .collect()
}

fn day_spend(rows: &[Value]) -> f64 {
    let today = chrono::Utc::now()
        .with_timezone(&drudge::verdict_window::tz())
        .date_naive();
    let knobs = budget::distill_budget(&Env::from_pairs(&[])).unwrap();
    match budget::judge_day_budget(&stamped(rows), today, &knobs).unwrap() {
        budget::BudgetState::Within(spent) => spent,
        other => panic!("not a plain sum: {other:?}"),
    }
}

/// What doctor's d4 (`drudge events recent-resolution-failures`) says about these rows: its exit.
fn d4_exit(rows: &[Value], work: &Path) -> i32 {
    let log = work.join("d4.ndjson");
    let text: String = stamped(rows)
        .iter()
        .map(|m| format!("{}\n", Value::Object(m.clone())))
        .collect();
    std::fs::write(&log, text).unwrap();
    let log = log.to_string_lossy().into_owned();
    let env = Env::from_pairs(&[
        ("BORING_EVENT_SINK", "spool"),
        ("BORING_EVENT_LOG", log.as_str()),
        ("HOME", work.to_str().unwrap()),
    ]);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(drudge::events_cli::recent_resolution_failures(
        &env,
        3,
        Some(1),
    ))
    .exit
}

/// Python fault 1: a run that spent tokens and ended with no row left them out of the day's sum.
/// Rust writes one row for it; the budget counts it and d4 does not read it as a failed verdict.
pub fn leak_scenes() {
    python_ready();
    let names = [
        "model-refused",
        "model-ran-out-of-tokens",
        "model-said-no-json",
        "note-without-title",
        "chunks-all-unanswered",
        "budget-stops-after-unanswered",
        "answer-is-a-list",
        "note-title-not-text",
        "door-reply-is-a-list",
        "door-result-null",
    ];
    let all = flows();
    let ends: Vec<&Flow> = names
        .iter()
        .map(|n| all.iter().find(|f| f.name == *n).unwrap())
        .collect();
    let mut reasons = Vec::new();
    for f in ends {
        let tmp = tempfile::tempdir().unwrap();
        let py = run_python(f, &tmp.path().join("py"));
        let rs = run_rust(f, &tmp.path().join("rs"));
        assert!(
            is_known_difference(f, &py, &rs),
            "{}: Rust must write the one extra row\n python {:?}\n rust   {:?}",
            f.name,
            py.spool,
            rs.spool
        );
        let extra = rs.spool.last().unwrap();
        assert!(
            day_spend(&py.spool) == 0.0,
            "{}: python's rows count no spend",
            f.name
        );
        let spent = day_spend(&rs.spool);
        assert!(
            spent > 0.0,
            "{}: the day's sum counts what the model cost ({spent})",
            f.name
        );
        assert_eq!(
            d4_exit(&rs.spool, tmp.path()),
            0,
            "{}: d4 reads the extra row as a failed verdict",
            f.name
        );
        reasons.push(format!("{}={}", f.name, extra["reason"].as_str().unwrap()));
    }
    // the control: a failed verdict is what d4 is for, and it still sees one
    let control = all.iter().find(|f| f.name == "repair-still-short").unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let rs = run_rust(control, &tmp.path().join("rs"));
    assert_eq!(
        d4_exit(&rs.spool, tmp.path()),
        1,
        "d4 must still see a failed verdict"
    );
    // and a run that never called the model leaves no row to leak
    let quiet = all.iter().find(|f| f.name == "model-http-error").unwrap();
    let rs = run_rust(quiet, &tmp.path().join("quiet"));
    assert!(rs.spool.is_empty(), "no tokens, no row: {:?}", rs.spool);
    eprintln!(
        "leak scenes: {} of {} wrote the extra row ({})",
        names.len(),
        names.len(),
        reasons.join(", ")
    );
}

/// A reply with no `usage`: Python's run fails (`resp.usage.input_tokens`), so Rust fails it too
/// rather than book the call as free.
pub fn no_usage_scene() {
    python_ready();
    let mut m = message(&good(), IN, OUT);
    m.as_object_mut().unwrap().remove("usage");
    let f = flow("no-usage", "faults", vec![ok(&m)], vec![remembered()]);
    let tmp = tempfile::tempdir().unwrap();
    let py = run_python(&f, &tmp.path().join("py"));
    let rs = run_rust(&f, &tmp.path().join("rs"));
    for (side, r) in [("python", &py), ("rust", &rs)] {
        assert_eq!(r.ended["status"], "failed", "{side}: {:?}", r.ended);
        assert!(
            r.ended["reason"]
                .as_str()
                .unwrap()
                .starts_with("AttributeError"),
            "{side}: {:?}",
            r.ended
        );
        assert!(r.door.is_empty(), "{side}: nothing is remembered");
    }
    let extra = rs.spool.last().expect("rust leaves a row");
    assert_eq!(extra["reason"], "run_crashed");
    assert_eq!(extra["llm_calls"], 1);
}
