//! `drudge card morning` (the posting run) against `python agents/slack/card.py` in its live mode —
//! same door, same Slack, same vault, same clock.
//!
//! Every case builds a shared world (a vault of notes, an optional `boring.json`) and starts one
//! fake that is both the door and Slack (`/slack/<method>`, which both sides reach through
//! `BORING_SLACK_API_URL`). The Python script and the Rust card run against it in turn with the
//! clock pinned. Compared: stdout bytes, the exit code, every request the fake saw — door reads,
//! the Slack calls (method, path, content-type, the `Authorization` header and body bytes), the
//! events and the handover, in order — the event spool, and stderr by its line prefixes (the tail
//! of a transport error is the HTTP library's own wording).
//!
//! The scenes are `agents/slack/test_card_graph.py`'s live ones plus the ways a door, Slack, a
//! stored row or a switch can go wrong that its mocks do not reach. The token is a made-up string
//! and no case talks to a real Slack, door or Ollama: both sides are pointed at the fake, what is
//! not loopback goes to a proxy that nobody listens on, and Python's sockets are shut to anything
//! but loopback by the shim in `tests/fixtures/morning_post_parity`.
//!
//! Python is `$MORNING_POST_PARITY_PYTHON`, else the checkout's `.venv/bin/python`, else
//! `python3`; it needs the repo's dependencies. A python that cannot start or cannot import `card`
//! is a red test, naming the module, never a skip.
//!
//! Two switches Python reads from the environment have no port (`CARD_DRY_RUN`, and
//! `CARD_RENDER_ONLY` which is the `--render-only` flag): the Rust side refuses them with exit 2.
//! A test below pins that, with no Python to compare.

#![allow(
    clippy::cast_possible_wrap,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::format_collect,
    clippy::format_push_string,
    clippy::panic,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    clippy::too_many_arguments
)]

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const NOW: &str = "2026-10-06T03:00:00+00:00";
const CONCURRENCY: usize = 8;
/// The discard port: nothing listens there, so a connection through it is refused.
const NO_ONE: &str = "http://127.0.0.1:9";
/// Where the real door, engine and Ollama live; no fake may sit on one of these.
const REAL_PORTS: [u16; 3] = [7700, 7710, 11434];
/// Not a token: a string that looks like one to the code that reads it.
const TOKEN: &str = "xoxb-parity-fake-token-0000";
const CHANNEL: &str = "C0PARITYFAKE";
const POSTED_TS: &str = "1790000500.000100";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/morning_post_parity")
}

fn python() -> String {
    if let Ok(p) = std::env::var("MORNING_POST_PARITY_PYTHON") {
        return p;
    }
    let venv = root().join(".venv/bin/python");
    if venv.exists() {
        return venv.to_string_lossy().into_owned();
    }
    "python3".to_owned()
}

/// The Python side needs the repo's dependencies; checked once, by importing the card itself, so
/// a missing one is one clear failure naming the module and not a hundred diffs.
fn python_ready() {
    static CHECKED: OnceLock<()> = OnceLock::new();
    CHECKED.get_or_init(|| {
        let slack = root().join("agents/slack");
        let out = Command::new(python())
            .args([
                "-c",
                "import sys; sys.path.insert(0, sys.argv[1]); import card, slack_sdk, sitecustomize; print(sitecustomize.__file__)",
            ])
            .arg(&slack)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("PYTHONPATH", fixtures())
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .unwrap_or_else(|e| panic!("cannot start python ({}): {e}", python()));
        assert!(
            out.status.success(),
            "python ({}) cannot import agents/slack/card.py's modules: {}",
            python(),
            String::from_utf8_lossy(&out.stderr)
        );
        // the shim is what pins the clock and keeps Python on this machine: another
        // `sitecustomize` ahead of it on the path would leave both off without a word
        let loaded = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let want = fixtures().join("sitecustomize.py");
        assert_eq!(
            std::fs::canonicalize(&loaded).ok(),
            std::fs::canonicalize(&want).ok(),
            "python loads {loaded} as sitecustomize, not the guard shim {}",
            want.display()
        );
    });
}

// ───────────────────────── the case ─────────────────────────

/// What the fake answers.
#[derive(Clone)]
enum Resp {
    Json(u16, Value),
    Raw(u16, Vec<u8>),
    /// Read the request and close the socket without a word.
    Abort,
}

/// An answer that goes before the defaults: the first whose method and path match and whose
/// target-plus-body contains `needle` wins.
#[derive(Clone)]
struct Over {
    method: &'static str,
    path: &'static str,
    needle: String,
    resp: Resp,
}

#[derive(Clone, Copy)]
enum DoorEnv {
    Set,
    Slash,
    Missing,
    Empty,
    /// Nothing listens there.
    Dead,
}

#[derive(Clone, Copy)]
enum Crash {
    No,
    /// Python dies with a traceback and so does Rust (exit 1); the Rust message is the text of the
    /// traceback's exception.
    Same,
    /// ... and the last lines of both carry this text.
    With(&'static str),
}

/// What a scene claims about the run the Rust side made (so a world that stopped exercising the
/// scene is a red test, not two sides agreeing on nothing).
#[derive(Clone)]
enum Expect {
    Stdout(&'static str),
    Stderr(&'static str),
    /// The names of the events written, in order.
    Events(Vec<&'static str>),
    HasEvent(&'static str),
    LacksEvent(&'static str),
    /// How many `chat.postMessage` requests reached Slack.
    Posts(usize),
    /// How many `auth.test` requests reached Slack.
    Auths(usize),
    Handovers(usize),
    /// The card that was posted has / lacks this text.
    Card(&'static str),
    NoCard(&'static str),
    /// A `card_row` event says its row was left out.
    Shed,
    /// No request reached the fake at all.
    Silent,
}

#[derive(Clone)]
struct Case {
    name: String,
    over: Vec<Over>,
    projects: Vec<&'static str>,
    /// (project, register name, the door's answer)
    registers: Vec<(&'static str, &'static str, Value)>,
    claims: Vec<(String, String)>,
    /// (note, what `/claim-priors` answers for it)
    priors: Vec<(String, Resp)>,
    approved: Vec<Value>,
    /// (event name, entries)
    events: Vec<(&'static str, Vec<Value>)>,
    split: Value,
    concept: Value,
    notes: Vec<(String, String)>,
    config: Option<Vec<u8>>,
    door_env: DoorEnv,
    token: bool,
    channel: bool,
    slack_auth: Resp,
    slack_post: Resp,
    /// Rows both worlds' spool starts with.
    spool_seed: Vec<Value>,
    spool_blocked: bool,
    env: Vec<(&'static str, String)>,
    proxy: String,
    /// What both sides must agree on besides each other.
    exit: i32,
    /// The pinned clock of both sides (an RFC 3339 instant with an offset).
    now: String,
    crash: Crash,
    expect: Vec<Expect>,
}

const NOTE_A: &str = "/vault/wiki/wiki-0100.md";
const NOTE_B: &str = "/vault/wiki/wiki-0200.md";
const NOTE_C: &str = "/vault/wiki/wiki-0300.md";
const QUOTE_A: &str = "배포 전에 점검표를 훑지 않아 사고가 두 번 났다";
const QUOTE_B: &str = "릴리스 노트는 금요일마다 한 번에 몰아서 쓴다";
const SUBJECT_A: &str = "배포 점검 누락";
const SUBJECT_B: &str = "릴리스 노트 지연";
const R1: &str = "/vault/wiki/wiki-00000000101.md";
const R2: &str = "/vault/wiki/wiki-00000000102.md";
const R3: &str = "/vault/wiki/wiki-00000000103.md";
const R4: &str = "/vault/wiki/wiki-00000000104.md";
const R5: &str = "/vault/wiki/wiki-00000000105.md";
/// Today in KST (the pinned clock reads 2026-10-06 12:00 there).
const TODAY_AT: &str = "2026-10-06T01:00:00+00:00";
const YESTERDAY_AT: &str = "2026-10-05T01:00:00+00:00";
const TODAY: &str = "2026-10-06";

fn note_text(title: &str, lines: &[&str]) -> String {
    format!("---\ntitle: '{title}'\n---\n{}\n", lines.join("\n"))
}

fn session_note(session: &str, date: &str, title: &str) -> String {
    format!(
        "---\ntitle: \"{title}\"\nproject: alpha\ndate: {date}\nomb_session_id: {session}\n---\n본문\n"
    )
}

fn default_notes() -> Vec<(String, String)> {
    vec![
        (
            "wiki/wiki-0100.md".to_owned(),
            note_text("배포 점검표", &[QUOTE_A, "점검표는 세 줄이면 충분하다"]),
        ),
        (
            "wiki/wiki-0200.md".to_owned(),
            note_text("릴리스 노트", &[QUOTE_B]),
        ),
        (
            "wiki/wiki-00000000101.md".to_owned(),
            note_text("첫째 노트", &["본문"]),
        ),
        (
            "wiki/wiki-00000000102.md".to_owned(),
            note_text("둘째 노트", &["본문"]),
        ),
        (
            "wiki/wiki-00000000103.md".to_owned(),
            "제목 없는 노트\n".to_owned(),
        ),
        (
            "wiki/wiki-00000000900.md".to_owned(),
            session_note("s-1", "2026-10-05", "배포 점검 정리"),
        ),
        (
            "wiki/wiki-00000000901.md".to_owned(),
            session_note("s-2", "2026-10-04", "릴리스 정리"),
        ),
        (
            "wiki/wiki-00000000902.md".to_owned(),
            session_note("s-2", "2026-10-06", "릴리스 두 번째 정리"),
        ),
    ]
}

fn ev(at: &str, attrs: &Value) -> Value {
    json!({"id": 1, "observed_at": at, "attributes": attrs})
}

fn proposed(session: &str, note: &str, kind: &str, reason: &str, at: &str) -> Value {
    ev(
        at,
        &json!({"session_id": session, "note": note, "kind": kind, "reason": reason}),
    )
}

fn reviewed(choice: &str, session: &str, note: &str, at: &str) -> Value {
    ev(
        at,
        &json!({"choice": choice, "session_id": session, "note": note, "proposed_kind": "used"}),
    )
}

fn judged(subject: &str, variants: &[&str], verdict: &str) -> Value {
    ev(
        TODAY_AT,
        &json!({"prompt_version": 2, "subject": subject, "variants": variants,
            "verdict": verdict, "reason": "철자만 다른 같은 이름이다"}),
    )
}

fn group(subject: &str, variants: &[&str], rows: i64, notes: i64) -> Value {
    json!({"subject": subject, "variants": variants, "rows": rows, "notes": notes})
}

/// A row the card left behind on an earlier morning (a `card_proposal`).
fn posted(card_ts: &str, idx: i64, note: &str, project: &str, at: &str) -> Value {
    ev(
        at,
        &json!({"card_ts": card_ts, "idx": idx, "note": note, "register": "risks",
            "project": project, "subject": SUBJECT_A,
            "bottleneck": "배포 전에 점검표를 훑지 않아 같은 사고가 반복된다",
            "advice": "오늘 배포 전에 점검표를 한 번 소리 내어 읽는다", "lang": "ko",
            "evidence": [{"note": NOTE_A, "quote": QUOTE_A, "line": 1}]}),
    )
}

/// What the advice step stored: one row of `card_advice_written`.
fn written(run: &str, rank: i64, subject: &str, note: &str, day: &str) -> Value {
    ev(
        TODAY_AT,
        &json!({"prompt_version": 1, "day": day, "run": run, "rank": rank, "register": "risks",
            "project": "alpha", "subject": subject, "note": note,
            "bottleneck": "배포 전에 점검표를 훑지 않아 같은 사고가 반복된다",
            "advice": "오늘 배포 전에 점검표를 한 번 소리 내어 읽는다",
            "evidence": [{"note": note, "quote": QUOTE_A, "line": 1}]}),
    )
}

/// A ledger row of an earlier card, as the once-a-day guard reads it.
fn ledger(at: &str, card_ts: &str) -> Value {
    ev(at, &json!({"card_ts": card_ts}))
}

fn slack_ok_post() -> Resp {
    Resp::Json(
        200,
        json!({"ok": true, "channel": CHANNEL, "ts": POSTED_TS}),
    )
}

/// The card the world posts: every lane has rows, the advice step stored two rows, and the guard
/// finds no card of today.
fn base() -> Case {
    Case {
        name: String::new(),
        over: Vec::new(),
        projects: vec!["alpha"],
        registers: vec![(
            "alpha",
            "risks",
            json!({"answer": "위험 목록", "sources": [SUBJECT_A, SUBJECT_B]}),
        )],
        claims: vec![
            (SUBJECT_A.to_owned(), NOTE_A.to_owned()),
            (SUBJECT_B.to_owned(), NOTE_B.to_owned()),
        ],
        priors: Vec::new(),
        approved: vec![json!({"session": "s-9", "note": NOTE_A, "at": YESTERDAY_AT})],
        events: vec![
            (
                "repair_judged",
                vec![
                    judged("배포 점검", &["배포 점검", "배포점검"], "same_name"),
                    judged(
                        "릴리스 노트",
                        &["릴리스 노트", "릴리스노트", "릴리스-노트"],
                        "unsure",
                    ),
                    judged("회의록", &["회의록", "회의 록"], "generic"),
                ],
            ),
            (
                "subject_merged",
                vec![
                    ev(TODAY_AT, &json!({"deleted_rows": 3})),
                    ev(TODAY_AT, &json!({"deleted_rows": "4"})),
                ],
            ),
            (
                "verdict_proposed",
                vec![
                    proposed(
                        "s-1",
                        R1,
                        "contested",
                        "이 노트는 낡은 값을 적고 있다.",
                        TODAY_AT,
                    ),
                    proposed(
                        "s-2",
                        R1,
                        "contested",
                        "같은 노트가 또 낡았다고 말했다.",
                        TODAY_AT,
                    ),
                    proposed(
                        "s-3",
                        R2,
                        "used",
                        "노트를 읽고 배포 절차를 바꿨다.",
                        TODAY_AT,
                    ),
                    proposed("s-4", R3, "used", "English only sentence here", TODAY_AT),
                    proposed(
                        "s-5",
                        R4,
                        "used",
                        "넷째 노트를 읽고 일정을 고쳤다.",
                        YESTERDAY_AT,
                    ),
                    proposed(
                        "s-6",
                        R5,
                        "contested",
                        "다섯째 노트의 값이 틀렸다.",
                        YESTERDAY_AT,
                    ),
                ],
            ),
            (
                "verdict_reviewed",
                vec![
                    reviewed("agree", "x-1", "/vault/wiki/x-1.md", YESTERDAY_AT),
                    reviewed("agree", "x-2", "/vault/wiki/x-2.md", YESTERDAY_AT),
                    reviewed("flip", "x-3", "/vault/wiki/x-3.md", YESTERDAY_AT),
                    ev(
                        TODAY_AT,
                        &json!({"choice": "delegate", "session_id": "s-3", "note": R2,
                            "proposed_kind": "used", "kind": "used",
                            "reason": "모델이 다시 읽고 이 노트가 쓰였다고 봤다."}),
                    ),
                    ev(
                        TODAY_AT,
                        &json!({"choice": "defer", "session_id": "s-4", "note": R3,
                            "proposed_kind": "used"}),
                    ),
                ],
            ),
            (
                "card_proposal",
                vec![posted(
                    "1780000000.000100",
                    0,
                    NOTE_C,
                    "alpha",
                    YESTERDAY_AT,
                )],
            ),
            (
                "card_advice_written",
                vec![
                    written("2026-10-06T00:00:00+00:00", 0, SUBJECT_A, NOTE_A, TODAY),
                    written("2026-10-06T00:00:00+00:00", 1, SUBJECT_B, NOTE_B, TODAY),
                ],
            ),
        ],
        split: json!({"groups": [
            group("배포 점검", &["배포 점검", "배포점검"], 1234, 5),
            group("릴리스 노트", &["릴리스 노트", "릴리스노트", "릴리스-노트"], 12, 2),
            group("회의록", &["회의록", "회의 록"], 40, 3),
            group("일정", &["일정", "일 정"], 7, 1)], "total_groups": 4}),
        concept: json!({"groups": [
            {"subject": "deploy", "variants": ["deploy", "deploys", "deploying"],
             "rows": 0, "notes": 4, "canonical": "deploy", "members": []}], "total_groups": 1}),
        notes: default_notes(),
        config: Some(br#"{"note_lang": "ko"}"#.to_vec()),
        door_env: DoorEnv::Set,
        token: true,
        channel: true,
        slack_auth: Resp::Json(200, json!({"ok": true, "user_id": "U0PARITY"})),
        slack_post: slack_ok_post(),
        spool_seed: Vec::new(),
        spool_blocked: false,
        env: Vec::new(),
        proxy: NO_ONE.to_owned(),
        exit: 0,
        now: NOW.to_owned(),
        crash: Crash::No,
        expect: Vec::new(),
    }
}

fn sc(name: &str, tweak: impl FnOnce(&mut Case)) -> Case {
    let mut case = base();
    name.clone_into(&mut case.name);
    tweak(&mut case);
    case
}

/// A run both sides die in with a traceback (Python) and one `[card]` line (Rust): exit 1.
fn dies(name: &str, how: Crash, tweak: impl FnOnce(&mut Case)) -> Case {
    sc(name, |c| {
        c.exit = 1;
        c.crash = how;
        tweak(c);
    })
}

/// A run that ends with `exit` and says what it did.
fn ends(name: &str, exit: i32, expect: Vec<Expect>, tweak: impl FnOnce(&mut Case)) -> Case {
    sc(name, |c| {
        c.exit = exit;
        c.expect = expect;
        tweak(c);
    })
}

/// A run that posts the card (exit 0).
fn posts(name: &str, expect: Vec<Expect>, tweak: impl FnOnce(&mut Case)) -> Case {
    ends(name, 0, expect, tweak)
}

fn over(method: &'static str, path: &'static str, needle: &str, resp: Resp) -> Over {
    Over {
        method,
        path,
        needle: needle.to_owned(),
        resp,
    }
}

fn put(c: &mut Case, name: &'static str, entries: Vec<Value>) {
    if let Some(slot) = c.events.iter_mut().find(|(n, _)| *n == name) {
        slot.1 = entries;
    } else {
        c.events.push((name, entries));
    }
}

fn config(c: &mut Case, text: &str) {
    c.config = Some(text.as_bytes().to_vec());
}

/// The events a posted base card leaves, in the order it leaves them.
fn base_ledger() -> Vec<&'static str> {
    vec![
        "card_row",
        "card_row",
        "card_row",
        "card_row",
        "card_row",
        "card_row",
        "verdict_sample_shown",
        "card_fit",
        "card_proposal",
        "card_proposal",
        "card_confirmation",
    ]
}

// ───────────────────────── the scenes ─────────────────────────

fn scenes() -> Vec<Case> {
    let mut all = Vec::new();
    all.extend(environment_scenes());
    all.extend(guard_scenes());
    all.extend(slack_scenes());
    all.extend(graph_scenes());
    all.extend(ledger_scenes());
    all
}

fn environment_scenes() -> Vec<Case> {
    vec![
        posts(
            "posted-card-ko",
            vec![
                Expect::Stdout("[card] posted ts=1790000500.000100"),
                Expect::Auths(1),
                Expect::Posts(1),
                Expect::Handovers(1),
                Expect::Events(base_ledger()),
                Expect::Card("오늘 할 일"),
            ],
            |_| {},
        ),
        posts("lang-en", vec![Expect::Card("Today's picks")], |c| {
            config(c, r#"{"note_lang": "en"}"#);
        }),
        posts("lang-ja", vec![Expect::Card("今日")], |c| {
            config(c, r#"{"note_lang": "ja"}"#);
        }),
        posts(
            "lang-default-is-english",
            vec![Expect::Card("Today's picks")],
            |c| c.config = None,
        ),
        posts(
            "config-not-json",
            vec![Expect::Stderr("[boring_config]")],
            |c| config(c, "{\"note_lang\": "),
        ),
        ends(
            "token-missing",
            2,
            vec![
                Expect::Silent,
                Expect::Stderr("SLACK_BOT_TOKEN must be set"),
            ],
            |c| c.token = false,
        ),
        ends(
            "channel-missing",
            2,
            vec![
                Expect::Silent,
                Expect::Stderr("SLACK_CARD_CHANNEL must be set"),
            ],
            |c| c.channel = false,
        ),
        ends(
            "door-missing",
            2,
            vec![
                Expect::Silent,
                Expect::Stderr("BORING_DOOR_URL must be set"),
            ],
            |c| c.door_env = DoorEnv::Missing,
        ),
        ends(
            "door-empty",
            2,
            vec![
                Expect::Silent,
                Expect::Stderr("BORING_DOOR_URL must be set"),
            ],
            |c| c.door_env = DoorEnv::Empty,
        ),
        ends(
            "token-is-checked-before-the-channel",
            2,
            vec![Expect::Stderr("SLACK_BOT_TOKEN must be set")],
            |c| {
                c.token = false;
                c.channel = false;
            },
        ),
        ends(
            "channel-is-checked-before-the-door",
            2,
            vec![Expect::Stderr("SLACK_CARD_CHANNEL must be set")],
            |c| {
                c.channel = false;
                c.door_env = DoorEnv::Missing;
            },
        ),
        ends(
            "token-empty-is-missing",
            2,
            vec![Expect::Stderr("SLACK_BOT_TOKEN must be set")],
            |c| c.env.push(("SLACK_BOT_TOKEN", String::new())),
        ),
        // the morning card hands `WebClient` the whole value; only the press plugin reads a
        // comma list (hermes's multi-workspace setting) and takes its first token. Both sides of
        // this scene must send the whole value, not the first token.
        posts(
            "token-list-goes-whole",
            vec![Expect::Auths(1), Expect::Posts(1)],
            |c| c.env.push(("SLACK_BOT_TOKEN", "xoxb-a, xoxb-b".to_owned())),
        ),
        ends(
            "door-trailing-slash",
            3,
            vec![Expect::Stderr("//events"), Expect::Posts(0)],
            |c| c.door_env = DoorEnv::Slash,
        ),
        dies(
            "float-env-engine-timeout",
            Crash::With("could not convert string to float: 'abc'"),
            |c| c.env.push(("CARD_ENGINE_TIMEOUT", "abc".to_owned())),
        ),
        dies(
            "float-env-answerable-hours",
            Crash::With("could not convert string to float: 'x'"),
            |c| c.env.push(("CARD_ANSWERABLE_HOURS", "x".to_owned())),
        ),
        dies(
            "float-env-is-read-before-the-token-check",
            Crash::With("could not convert string to float: 'abc'"),
            |c| {
                c.token = false;
                c.env.push(("CARD_REPAIR_TIMEOUT", "abc".to_owned()));
            },
        ),
        posts("float-env-valid", vec![], |c| {
            c.env.push(("CARD_ANSWERABLE_HOURS", " 30 ".to_owned()));
            c.env.push(("CARD_ENGINE_TIMEOUT", "12.5".to_owned()));
        }),
        posts("ollama-host-with-a-scheme", vec![], |c| {
            c.env.push(("OLLAMA_HOST", "http://127.0.0.1:9".to_owned()));
        }),
    ]
}

/// The once-a-day guard: the four events a posted card leaves behind.
fn guard_scenes() -> Vec<Case> {
    let seen = |event: &'static str| {
        ends(
            &format!("guard-{}-today", event.replace('_', "-")),
            0,
            vec![
                Expect::Stdout("[card] already posted today (ts=1790000123.000100)"),
                Expect::Auths(0),
                Expect::Posts(0),
                Expect::Events(vec![]),
            ],
            move |c| put(c, event, vec![ledger(TODAY_AT, "1790000123.000100")]),
        )
    };
    vec![
        seen("card_proposal"),
        seen("card_confirmation"),
        seen("verdict_sample_shown"),
        seen("card_fit"),
        posts(
            "guard-posted-yesterday-posts-again",
            vec![Expect::Posts(1)],
            |c| {
                put(
                    c,
                    "card_fit",
                    vec![ledger(YESTERDAY_AT, "1780000123.000100")],
                );
            },
        ),
        ends(
            "guard-newest-card-wins",
            0,
            vec![Expect::Stdout("(ts=1790000999.000100)")],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![
                        ledger("2026-10-06T00:30:00+00:00", "1790000111.000100"),
                        ledger("2026-10-06T02:00:00+00:00", "1790000999.000100"),
                    ],
                );
                put(c, "card_fit", vec![ledger(TODAY_AT, "1790000555.000100")]);
            },
        ),
        ends(
            "guard-newest-wins-across-the-four-events",
            0,
            vec![Expect::Stdout("(ts=1790000888.000100)")],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![ledger("2026-10-06T00:30:00+00:00", "1790000111.000100")],
                );
                put(
                    c,
                    "verdict_sample_shown",
                    vec![ledger("2026-10-06T02:30:00+00:00", "1790000888.000100")],
                );
            },
        ),
        // 16:00Z on the 5th is 01:00 on the 6th in Seoul: today by the KST clock, yesterday by UTC's
        ends(
            "guard-day-is-the-kst-day-not-the-utc-day",
            0,
            vec![Expect::Stdout("(ts=1790000321.000100)"), Expect::Posts(0)],
            |c| {
                put(
                    c,
                    "card_fit",
                    vec![ledger("2026-10-05T16:00:00+00:00", "1790000321.000100")],
                );
            },
        ),
        posts(
            "guard-last-second-of-the-kst-day-before-is-not-today",
            vec![Expect::Posts(1)],
            |c| {
                put(
                    c,
                    "card_fit",
                    vec![ledger("2026-10-05T14:59:59+00:00", "1790000321.000100")],
                );
            },
        ),
        ends(
            "guard-first-second-of-the-kst-day-is-today",
            0,
            vec![Expect::Stdout("already posted today"), Expect::Posts(0)],
            |c| {
                put(
                    c,
                    "card_fit",
                    vec![ledger("2026-10-05T15:00:00+00:00", "1790000321.000100")],
                );
            },
        ),
        // the production cron: 08:00 KST is 23:00Z of the day before
        posts("production-time-0800-kst", vec![Expect::Posts(1)], |c| {
            "2026-10-05T23:00:00+00:00".clone_into(&mut c.now);
        }),
        ends(
            "production-time-0800-kst-after-a-card-of-the-same-kst-day",
            0,
            vec![Expect::Stdout("already posted today")],
            |c| {
                "2026-10-05T23:00:00+00:00".clone_into(&mut c.now);
                put(
                    c,
                    "card_fit",
                    vec![ledger("2026-10-05T22:30:00+00:00", "1790000444.000100")],
                );
            },
        ),
        posts(
            "guard-row-without-a-card-ts-is-skipped",
            vec![Expect::Posts(1)],
            |c| put(c, "card_fit", vec![ev(TODAY_AT, &json!({"chars": 100}))]),
        ),
        posts(
            "guard-row-with-an-empty-card-ts-is-skipped",
            vec![Expect::Posts(1)],
            |c| put(c, "card_fit", vec![ledger(TODAY_AT, "")]),
        ),
        posts(
            "guard-row-with-an-unreadable-time-is-skipped",
            vec![Expect::Posts(1)],
            |c| {
                put(
                    c,
                    "card_fit",
                    vec![ledger("not a time", "1790000321.000100")],
                );
            },
        ),
        ends(
            "guard-time-without-an-offset-reads-as-utc",
            0,
            vec![Expect::Stdout("(ts=1790000321.000100)")],
            |c| {
                put(
                    c,
                    "card_fit",
                    vec![ledger("2026-10-06T01:00:00", "1790000321.000100")],
                );
            },
        ),
        ends(
            "guard-time-with-a-z-suffix",
            0,
            vec![Expect::Stdout("(ts=1790000321.000100)")],
            |c| {
                put(
                    c,
                    "card_fit",
                    vec![ledger("2026-10-06T01:00:00Z", "1790000321.000100")],
                );
            },
        ),
        ends(
            "guard-engine-read-fails-and-the-spool-has-the-card",
            0,
            vec![Expect::Stdout("(ts=1790000777.000100)"), Expect::Posts(0)],
            |c| {
                c.over
                    .push(over("GET", "/events", "", Resp::Json(500, json!({}))));
                c.spool_seed
                    .push(json!({"ts": TODAY_AT, "component": "slack-card",
                    "event": "card_fit", "status": "ok", "card_ts": "1790000777.000100"}));
            },
        ),
        ends(
            "guard-engine-read-fails-and-the-spool-has-yesterdays-only",
            3,
            vec![Expect::Stderr("카드 거부"), Expect::Auths(1)],
            |c| {
                c.over
                    .push(over("GET", "/events", "", Resp::Json(500, json!({}))));
                c.spool_seed
                    .push(json!({"ts": YESTERDAY_AT, "component": "slack-card",
                    "event": "card_fit", "status": "ok", "card_ts": "1780000777.000100"}));
            },
        ),
        ends(
            "guard-engine-read-fails-for-one-event-only",
            3,
            vec![Expect::Stderr("카드 거부")],
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=card_proposal",
                    Resp::Json(500, json!({})),
                ));
            },
        ),
        ends(
            "guard-engine-drops-the-connection-and-the-spool-has-the-card",
            0,
            vec![Expect::Stdout("(ts=1790000777.000100)")],
            |c| {
                c.over
                    .push(over("GET", "/events", "event=card_fit", Resp::Abort));
                c.spool_seed
                    .push(json!({"ts": TODAY_AT, "component": "slack-card",
                    "event": "card_fit", "status": "ok", "card_ts": "1790000777.000100"}));
            },
        ),
        ends(
            "guard-engine-answer-is-not-json",
            3,
            vec![Expect::Stderr("Expecting value"), Expect::Posts(0)],
            |c| {
                c.over
                    .push(over("GET", "/events", "", Resp::Raw(200, b"nope".to_vec())));
            },
        ),
        ends(
            "door-dead-falls-to-the-spool-then-the-graph-refuses",
            3,
            vec![
                Expect::Stderr("카드 거부"),
                Expect::Auths(1),
                Expect::Posts(0),
            ],
            |c| c.door_env = DoorEnv::Dead,
        ),
    ]
}

fn slack_scenes() -> Vec<Case> {
    let api_error = |error: &str| Resp::Json(200, json!({"ok": false, "error": error}));
    vec![
        ends(
            "auth-test-says-no",
            1,
            vec![
                Expect::Stderr("auth_test failed"),
                Expect::Auths(1),
                Expect::Posts(0),
                Expect::Events(vec![]),
            ],
            |c| c.slack_auth = api_error("invalid_auth"),
        ),
        ends(
            "auth-test-500",
            1,
            vec![Expect::Stderr("auth_test failed"), Expect::Posts(0)],
            |c| c.slack_auth = Resp::Json(500, json!({})),
        ),
        ends(
            "auth-test-not-json",
            1,
            vec![Expect::Stderr("auth_test failed")],
            |c| c.slack_auth = Resp::Raw(200, b"<html>down</html>".to_vec()),
        ),
        ends(
            "auth-test-connection-dropped",
            1,
            vec![Expect::Stderr("auth_test failed")],
            |c| c.slack_auth = Resp::Abort,
        ),
        ends(
            "auth-test-broken-object",
            1,
            vec![Expect::Stderr("auth_test failed")],
            |c| c.slack_auth = Resp::Raw(200, b"{broken".to_vec()),
        ),
        dies("post-says-no", Crash::Same, |c| {
            c.slack_post = api_error("channel_not_found");
        }),
        dies("post-is-not-json", Crash::Same, |c| {
            c.slack_post = Resp::Raw(200, b"<html>down</html>".to_vec());
        }),
        dies(
            "post-answers-a-list",
            Crash::With("'list' object has no attribute 'get'"),
            |c| {
                c.slack_post = Resp::Raw(200, b"[1]".to_vec());
            },
        ),
        ends(
            "post-answers-a-broken-object",
            3,
            vec![Expect::Stderr("카드 거부"), Expect::Events(vec![])],
            |c| c.slack_post = Resp::Raw(200, b"{broken".to_vec()),
        ),
        dies("post-500", Crash::Same, |c| {
            c.slack_post = Resp::Json(500, json!({"ok": false}));
        }),
        ends(
            "post-connection-dropped",
            3,
            vec![Expect::Stderr("카드 거부"), Expect::Events(vec![])],
            |c| c.slack_post = Resp::Abort,
        ),
        ends(
            "post-ok-without-a-ts",
            3,
            vec![
                Expect::Stderr("PostedCard"),
                Expect::Stderr("ts"),
                Expect::Events(vec![]),
            ],
            |c| c.slack_post = Resp::Json(200, json!({"ok": true, "channel": CHANNEL})),
        ),
        ends(
            "post-ok-with-a-number-for-a-ts",
            3,
            vec![Expect::Stderr("PostedCard")],
            |c| c.slack_post = Resp::Json(200, json!({"ok": true, "ts": 1_790_000_500})),
        ),
        ends(
            "post-ok-with-a-null-ts",
            3,
            vec![Expect::Stderr("PostedCard")],
            |c| c.slack_post = Resp::Json(200, json!({"ok": true, "ts": null})),
        ),
        posts(
            "post-ok-ts-is-passed-through-as-written",
            vec![Expect::Stdout("[card] posted ts=1.5")],
            |c| c.slack_post = Resp::Json(200, json!({"ok": true, "ts": "1.5"})),
        ),
        posts(
            "post-ok-with-extra-fields",
            vec![Expect::Stdout("posted ts=")],
            |c| {
                c.slack_post = Resp::Json(
                    200,
                    json!({"ok": true, "ts": POSTED_TS, "channel": CHANNEL, "message": {"text": "x"}}),
                );
            },
        ),
    ]
}

/// The nodes before the post: advice, claim pairs, lanes, the language.
fn graph_scenes() -> Vec<Case> {
    let prior = |note: &str| {
        json!({"claims": [
            {"subject": SUBJECT_A, "predicate": "점검 주기", "value": "주 1회", "state": "prior",
             "prior": {"value": "월 1회", "note": note, "superseded_at": "2026-10-04T00:00:00Z"}},
            {"subject": SUBJECT_B, "predicate": "발행일", "value": "금요일", "state": "current"}]})
    };
    vec![
        posts(
            "advice-two-rows-shown",
            vec![
                Expect::Card("점검표를 한 번 소리 내어 읽는다"),
                Expect::HasEvent("card_proposal"),
            ],
            |_| {},
        ),
        posts(
            "advice-absent-leaves-the-lane-empty",
            vec![
                Expect::Stderr("오늘 미리 쓴 조언이 없다"),
                Expect::LacksEvent("card_proposal"),
                Expect::NoCard("점검표를 한 번 소리 내어 읽는다"),
            ],
            |c| put(c, "card_advice_written", vec![]),
        ),
        posts(
            "advice-of-yesterday-only-is-none",
            vec![
                Expect::Stderr("오늘 미리 쓴 조언이 없다"),
                Expect::LacksEvent("card_proposal"),
            ],
            |c| {
                put(
                    c,
                    "card_advice_written",
                    vec![written("r", 0, SUBJECT_A, NOTE_A, "2026-10-05")],
                );
            },
        ),
        posts(
            "advice-newest-run-only",
            vec![Expect::Card("릴리스 노트")],
            |c| {
                put(
                    c,
                    "card_advice_written",
                    vec![
                        written("2026-10-06T00:00:00+00:00", 0, SUBJECT_A, NOTE_A, TODAY),
                        written("2026-10-06T00:10:00+00:00", 0, SUBJECT_B, NOTE_B, TODAY),
                    ],
                );
            },
        ),
        posts(
            "advice-ranks-sort-the-rows",
            vec![Expect::HasEvent("card_proposal")],
            |c| {
                put(
                    c,
                    "card_advice_written",
                    vec![
                        written("r", 1, SUBJECT_A, NOTE_A, TODAY),
                        written("r", 0, SUBJECT_B, NOTE_B, TODAY),
                    ],
                );
            },
        ),
        posts(
            "advice-other-prompt-version-is-ignored",
            vec![Expect::Stderr("오늘 미리 쓴 조언이 없다")],
            |c| {
                let mut row = written("r", 0, SUBJECT_A, NOTE_A, TODAY);
                row["attributes"]["prompt_version"] = json!(2);
                put(c, "card_advice_written", vec![row]);
            },
        ),
        ends(
            "advice-row-without-a-rank-is-refused",
            3,
            vec![
                Expect::Stderr("malformed card_advice_written row"),
                Expect::Posts(0),
            ],
            |c| {
                let mut row = written("r", 0, SUBJECT_A, NOTE_A, TODAY);
                row["attributes"].as_object_mut().unwrap().remove("rank");
                put(c, "card_advice_written", vec![row]);
            },
        ),
        ends(
            "advice-row-without-a-note-is-refused",
            3,
            vec![Expect::Stderr("malformed card_advice_written row")],
            |c| {
                let mut row = written("r", 0, SUBJECT_A, NOTE_A, TODAY);
                row["attributes"].as_object_mut().unwrap().remove("note");
                put(c, "card_advice_written", vec![row]);
            },
        ),
        ends(
            "advice-row-with-a-blank-advice-is-refused",
            3,
            vec![Expect::Stderr("malformed card_advice_written row")],
            |c| {
                let mut row = written("r", 0, SUBJECT_A, NOTE_A, TODAY);
                row["attributes"]["advice"] = json!("");
                put(c, "card_advice_written", vec![row]);
            },
        ),
        ends(
            "advice-read-fails-at-the-door",
            3,
            vec![Expect::Stderr("카드 거부"), Expect::Posts(0)],
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=card_advice_written",
                    Resp::Json(500, json!({})),
                ));
            },
        ),
        posts(
            "advice-whose-subject-moved-is-dropped-by-resolve",
            vec![Expect::NoCard("릴리스 노트 지연")],
            |c| {
                c.claims.retain(|(s, _)| s != SUBJECT_B);
            },
        ),
        posts("advice-on-the-same-note-twice-keeps-one", vec![], |c| {
            put(
                c,
                "card_advice_written",
                vec![
                    written("r", 0, SUBJECT_A, NOTE_A, TODAY),
                    written("r", 1, SUBJECT_B, NOTE_A, TODAY),
                ],
            );
        }),
        posts(
            "pairs-with-a-prior-draw-the-carousel",
            vec![Expect::Card("월 1회")],
            |c| {
                c.priors
                    .push((NOTE_A.to_owned(), Resp::Json(200, prior(NOTE_B))));
            },
        ),
        posts(
            "pairs-of-the-review-notes-too",
            vec![Expect::Card("월 1회")],
            |c| {
                c.priors
                    .push((R1.to_owned(), Resp::Json(200, prior(NOTE_B))));
            },
        ),
        posts("pairs-none-found", vec![], |c| {
            c.priors
                .push((NOTE_A.to_owned(), Resp::Json(200, json!({"claims": []}))));
        }),
        posts(
            "pairs-500-says-the-prior-is-unreadable",
            vec![
                Expect::Stderr("claim-priors for"),
                Expect::Stderr("unreadable"),
            ],
            |c| {
                c.priors
                    .push((NOTE_A.to_owned(), Resp::Json(500, json!({}))));
            },
        ),
        posts(
            "pairs-connection-dropped",
            vec![Expect::Stderr("unreadable")],
            |c| c.priors.push((NOTE_B.to_owned(), Resp::Abort)),
        ),
        posts("pairs-not-json", vec![Expect::Stderr("unreadable")], |c| {
            c.priors
                .push((NOTE_A.to_owned(), Resp::Raw(200, b"nope".to_vec())));
        }),
        posts(
            "pairs-without-claims",
            vec![Expect::Stderr("unreadable")],
            |c| {
                c.priors
                    .push((NOTE_A.to_owned(), Resp::Json(200, json!({}))));
            },
        ),
        posts(
            "pairs-claim-without-a-subject",
            vec![Expect::Stderr("unreadable")],
            |c| {
                c.priors.push((
                    NOTE_A.to_owned(),
                    Resp::Json(
                        200,
                        json!({"claims": [{"predicate": "p", "value": "v", "state": "current"}]}),
                    ),
                ));
            },
        ),
        posts(
            "pairs-prior-state-without-a-prior",
            vec![Expect::Stderr("unreadable")],
            |c| {
                c.priors.push((
                    NOTE_A.to_owned(),
                    Resp::Json(
                        200,
                        json!({"claims": [{"subject": "s", "predicate": "p", "value": "v", "state": "prior"}]}),
                    ),
                ));
            },
        ),
        posts(
            "pairs-prior-that-is-not-an-object",
            vec![Expect::Stderr("unreadable")],
            |c| {
                c.priors.push((
                    NOTE_A.to_owned(),
                    Resp::Json(
                        200,
                        json!({"claims": [{"subject": "s", "predicate": "p", "value": "v", "state": "prior", "prior": null}]}),
                    ),
                ));
            },
        ),
        posts(
            "pairs-value-that-is-not-text",
            vec![Expect::Stderr("unreadable")],
            |c| {
                c.priors.push((
                    NOTE_A.to_owned(),
                    Resp::Json(
                        200,
                        json!({"claims": [{"subject": "s", "predicate": "p", "value": 5, "state": "current"}]}),
                    ),
                ));
            },
        ),
        posts(
            "pairs-are-looked-up-once-per-note-in-sorted-order",
            vec![],
            |c| {
                add_proposals(c, 2, "used");
            },
        ),
        posts(
            "overflow-sheds-rows-and-writes-them-as-not-shown",
            vec![Expect::Shed],
            |c| {
                let mut rows = Vec::new();
                let mut claims = Vec::new();
                let mut sources = Vec::new();
                for i in 0..12 {
                    let subject = format!("조언 주제 {i}");
                    let note = format!("/vault/wiki/wiki-0100{i}.md");
                    let mut row = written("r", i, &subject, &note, TODAY);
                    row["attributes"]["advice"] = json!("오늘 배포 전에 ".repeat(40));
                    row["attributes"]["bottleneck"] = json!("병목이 계속 반복된다 ".repeat(30));
                    rows.push(row);
                    claims.push((subject.clone(), note));
                    sources.push(subject);
                }
                put(c, "card_advice_written", rows);
                c.claims.extend(claims);
                c.registers = vec![(
                    "alpha",
                    "risks",
                    json!({"answer": "위험 목록", "sources": sources}),
                )];
            },
        ),
        posts(
            "reviews-and-repairs-are-in-the-ledger",
            vec![Expect::HasEvent("card_row")],
            |c| add_proposals(c, 5, "used"),
        ),
        posts(
            "no-confirmation-when-nothing-was-approved",
            vec![Expect::LacksEvent("card_confirmation")],
            |c| c.approved.clear(),
        ),
        posts(
            "no-samples-no-sample-event",
            vec![Expect::LacksEvent("verdict_sample_shown")],
            |c| {
                put(c, "verdict_reviewed", vec![]);
                put(c, "verdict_proposed", vec![]);
            },
        ),
        posts(
            "empty-world-still-posts-a-card",
            vec![Expect::Posts(1), Expect::HasEvent("card_fit")],
            |c| {
                c.registers.clear();
                c.claims.clear();
                c.approved.clear();
                c.events.clear();
                c.split = json!({"groups": [], "total_groups": 0});
                c.concept = json!({"groups": [], "total_groups": 0});
            },
        ),
        // C-MERGE-BATCH1: the batch row's recorded value (what the Python boring-card plugin reads
        // back when the owner presses it) is the same bytes, and the rest bundles ride under it.
        posts(
            "a-door-that-offers-the-batch-posts-the-batch-row",
            vec![
                Expect::Posts(1),
                Expect::Card("한꺼번에 합치기"),
                Expect::Card("7묶음"),
                Expect::HasEvent("card_row"),
            ],
            |c| {
                c.split = json!({"groups": [], "total_groups": 0});
                c.concept = json!({"groups": [
                    {"subject": "rest-a", "variants": ["rest-a", "rest-as"], "rows": 4, "notes": 3, "plural_only": false},
                    {"subject": "pl", "variants": ["pl", "pls"], "rows": 4, "notes": 3, "plural_only": true}],
                    "total_groups": 2,
                    "plural_batch": {"bundles": 7, "notes": 11, "examples": [{"to": "handoff", "from": ["handoffs"]}]}});
            },
        ),
        posts(
            "note-links-in-the-posted-card",
            vec![Expect::Card("obsidian://open?vault=")],
            |c| {
                config(
                    c,
                    r#"{"note_lang": "ko", "card": {"note_links": {"obsidian": {"vault": "내 볼트", "folder": "wiki"}}}}"#,
                );
            },
        ),
        posts(
            "note-links-not-an-object-warns-and-posts",
            vec![Expect::Stderr("[boring_config]")],
            |c| config(c, r#"{"card": {"note_links": []}}"#),
        ),
        ends(
            "registers-500-refuses-the-card",
            3,
            vec![Expect::Stderr("카드 거부"), Expect::Posts(0)],
            |c| {
                c.over
                    .push(over("POST", "/risks", "", Resp::Json(500, json!({}))));
            },
        ),
        ends(
            "door-drops-a-read-and-the-card-is-refused",
            3,
            vec![Expect::Stderr("카드 거부"), Expect::Events(vec![])],
            |c| c.over.push(over("GET", "/approved", "", Resp::Abort)),
        ),
    ]
}

fn add_proposals(c: &mut Case, n: usize, kind: &str) {
    let mut rows = c
        .events
        .iter()
        .find(|(name, _)| *name == "verdict_proposed")
        .map(|(_, rows)| rows.clone())
        .unwrap_or_default();
    for i in 0..n {
        rows.push(proposed(
            &format!("a-{i}"),
            &format!("/vault/wiki/wiki-00000000{}.md", 700 + i),
            kind,
            "노트를 읽고 일을 고쳤다.",
            TODAY_AT,
        ));
    }
    put(c, "verdict_proposed", rows);
}

/// What the ledger does when a write or the handover goes wrong.
fn ledger_scenes() -> Vec<Case> {
    vec![
        ends(
            "handover-500-refuses-after-the-fit-event",
            3,
            vec![
                Expect::Stderr("카드 거부"),
                Expect::Posts(1),
                Expect::Handovers(1),
                Expect::LacksEvent("card_proposal"),
                Expect::HasEvent("card_fit"),
            ],
            |c| {
                c.over
                    .push(over("POST", "/handover", "", Resp::Json(500, json!({}))));
            },
        ),
        ends(
            "handover-connection-dropped",
            3,
            vec![
                Expect::Stderr("카드 거부"),
                Expect::LacksEvent("card_proposal"),
            ],
            |c| c.over.push(over("POST", "/handover", "", Resp::Abort)),
        ),
        posts(
            "handover-carries-the-shown-notes",
            vec![Expect::Handovers(1)],
            |_| {},
        ),
        posts(
            "handover-with-no-advice-has-no-paths",
            vec![Expect::Handovers(1)],
            |c| put(c, "card_advice_written", vec![]),
        ),
        ends(
            "events-post-500-warns-and-spools",
            0,
            vec![Expect::Stderr("[event-log]"), Expect::Posts(1)],
            |c| {
                c.over
                    .push(over("POST", "/events", "", Resp::Json(500, json!({}))));
            },
        ),
        ends(
            "events-post-drops-and-spools",
            0,
            vec![Expect::Posts(1)],
            |c| c.over.push(over("POST", "/events", "", Resp::Abort)),
        ),
        posts(
            "events-to-the-spool-only",
            vec![Expect::Events(base_ledger())],
            |c| c.env.push(("BORING_EVENT_SINK", "spool".to_owned())),
        ),
        posts(
            "events-to-the-door-and-the-spool",
            vec![Expect::HasEvent("card_fit")],
            |c| c.env.push(("BORING_EVENT_SINK", "both".to_owned())),
        ),
        ends(
            "event-write-fails-after-the-post",
            3,
            vec![
                Expect::Stderr("카드 거부"),
                Expect::Posts(1),
                Expect::Handovers(0),
                Expect::Events(vec![]),
            ],
            |c| {
                c.spool_blocked = true;
                c.env.push(("BORING_EVENT_SINK", "spool".to_owned()));
            },
        ),
        ends(
            "event-write-fails-and-the-door-refused-too",
            3,
            vec![Expect::Stderr("카드 거부"), Expect::Posts(1)],
            |c| {
                c.spool_blocked = true;
                c.over
                    .push(over("POST", "/events", "", Resp::Json(500, json!({}))));
            },
        ),
        posts(
            "card-ts-is-the-key-of-every-event",
            vec![Expect::HasEvent("card_row")],
            |c| {
                c.slack_post = Resp::Json(200, json!({"ok": true, "ts": "1790000999.999999"}));
            },
        ),
        posts(
            "session-of-the-handover-names-the-channel-and-the-ts",
            vec![Expect::Handovers(1)],
            |_| {},
        ),
        posts("channel-with-odd-characters", vec![Expect::Posts(1)], |c| {
            c.env.push(("SLACK_CARD_CHANNEL", "C0 ODD&1".to_owned()));
        }),
    ]
}

// ───────────────────────── the fake ─────────────────────────

#[derive(Clone, PartialEq, Debug)]
struct Seen {
    method: String,
    target: String,
    content_type: Option<String>,
    authorization: Option<String>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct Fake {
    case: Arc<Case>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&String::from_utf8_lossy(&bytes[i + 1..i + 3]), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_of<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    let query = target.split_once('?')?.1;
    query
        .split('&')
        .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
}

impl Fake {
    fn respond(&self, method: &str, target: &str, body: &[u8]) -> Resp {
        let case = &self.case;
        let path = target.split('?').next().unwrap_or("");
        let hay = format!("{target} {}", String::from_utf8_lossy(body));
        for o in &case.over {
            if o.method == method && o.path == path && hay.contains(&o.needle) {
                return o.resp.clone();
            }
        }
        let json_body: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let project = json_body["project"].as_str().unwrap_or("").to_owned();
        match (method, path) {
            ("POST", "/slack/auth.test") => case.slack_auth.clone(),
            ("POST", "/slack/chat.postMessage") => case.slack_post.clone(),
            ("POST", "/events" | "/handover") => Resp::Json(200, json!({})),
            ("GET", "/projects") => Resp::Json(
                200,
                json!({"projects": case.projects.iter().map(|p| json!({"project": p})).collect::<Vec<_>>()}),
            ),
            ("POST", "/next_actions" | "/risks" | "/stalled") => {
                let name = path.trim_start_matches('/');
                let found = case
                    .registers
                    .iter()
                    .find(|(p, n, _)| *p == project && *n == name);
                Resp::Json(
                    200,
                    found.map_or_else(
                        || json!({"answer": "", "sources": []}),
                        |(_, _, v)| v.clone(),
                    ),
                )
            }
            ("POST", "/recurrences") => {
                let found = case
                    .registers
                    .iter()
                    .find(|(p, n, _)| *p == project && *n == "recurrences");
                Resp::Json(
                    200,
                    found.map_or_else(|| json!({"rows": []}), |(_, _, v)| v.clone()),
                )
            }
            ("GET", "/approved") => Resp::Json(200, json!({"approved": case.approved})),
            ("GET", "/claim-source") => {
                let subject = query_of(target, "subject")
                    .map(percent_decode)
                    .unwrap_or_default();
                match case.claims.iter().find(|(s, _)| *s == subject) {
                    Some((_, note)) => Resp::Json(200, json!({"note": note})),
                    None => Resp::Json(404, json!({"detail": "no current claim"})),
                }
            }
            ("GET", "/claim-priors") => {
                let note = query_of(target, "source")
                    .map(percent_decode)
                    .unwrap_or_default();
                case.priors.iter().find(|(n, _)| *n == note).map_or_else(
                    || Resp::Json(200, json!({"claims": []})),
                    |(_, r)| r.clone(),
                )
            }
            ("GET", "/events") => {
                let name = query_of(target, "event").unwrap_or("");
                let entries = case
                    .events
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map_or_else(Vec::new, |(_, e)| e.clone());
                Resp::Json(200, json!({"entries": entries}))
            }
            ("GET", "/repairs/split-subjects") => Resp::Json(200, case.split.clone()),
            ("GET", "/repairs/concept-variants") => Resp::Json(200, case.concept.clone()),
            _ => Resp::Json(404, json!({})),
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// One connection: HTTP/1.1 requests in order, each answered whole; `Abort` closes without a word.
async fn conn(mut stream: tokio::net::TcpStream, fake: Fake) {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let head_end = loop {
            if let Some(i) = find(&buf, b"\r\n\r\n") {
                break i;
            }
            let mut chunk = [0u8; 8192];
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or("").split(' ');
        let method = first.next().unwrap_or("").to_owned();
        let target = first.next().unwrap_or("").to_owned();
        let mut length = 0usize;
        let mut content_type = None;
        let mut authorization = None;
        let mut close = false;
        for line in lines {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            match k.as_str() {
                "content-length" => length = v.parse().unwrap_or(0),
                "content-type" => content_type = Some(v.to_owned()),
                "authorization" => authorization = Some(v.to_owned()),
                "connection" => close = v.eq_ignore_ascii_case("close"),
                _ => {}
            }
        }
        let body_start = head_end + 4;
        while buf.len() < body_start + length {
            let mut chunk = [0u8; 8192];
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let body = buf[body_start..body_start + length].to_vec();
        buf.drain(..body_start + length);
        fake.seen.lock().unwrap().push(Seen {
            method: method.clone(),
            target: target.clone(),
            content_type,
            authorization,
            body: body.clone(),
        });
        let (status, bytes) = match fake.respond(&method, &target, &body) {
            Resp::Abort => return,
            Resp::Json(s, v) => (s, v.to_string().into_bytes()),
            Resp::Raw(s, b) => (s, b),
        };
        let reason = http_reason(status);
        let mut out = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            bytes.len()
        )
        .into_bytes();
        out.extend_from_slice(&bytes);
        if stream.write_all(&out).await.is_err() || close {
            return;
        }
    }
}

fn http_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Unknown",
    }
}

async fn serve(fake: Fake) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(
        !REAL_PORTS.contains(&addr.port()),
        "a fake landed on the real port {}",
        addr.port()
    );
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(conn(stream, fake.clone()));
        }
    });
    format!("http://{addr}")
}

// ───────────────────────── running a side ─────────────────────────

struct Out {
    stdout: Vec<u8>,
    stderr: String,
    code: i32,
}

struct Side {
    out: Out,
    seen: Vec<Seen>,
    spool: Option<Vec<u8>>,
    /// The rows the spool started with: not events of the run.
    seed: Vec<Value>,
}

/// Where the notes and the config of a case live: outside both sides' worlds, so a path a side
/// prints is the same text on both.
struct Shared {
    vault: PathBuf,
    config: PathBuf,
}

fn write_notes(dir: &Path, notes: &[(String, String)]) {
    for (rel, text) in notes {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
    }
}

fn build_shared(dir: &Path, case: &Case) -> Shared {
    let vault = dir.join("vault");
    let config = dir.join("boring.json");
    write_notes(&vault, &case.notes);
    if let Some(bytes) = &case.config {
        std::fs::write(&config, bytes).unwrap();
    }
    Shared { vault, config }
}

fn spool_path(world: &Path, case: &Case) -> PathBuf {
    if case.spool_blocked {
        world.join("blocker/events.ndjson")
    } else {
        world.join("events.ndjson")
    }
}

fn build_world(world: &Path, case: &Case) {
    if case.spool_blocked {
        std::fs::write(world.join("blocker"), "a file, not a directory").unwrap();
    }
    if !case.spool_seed.is_empty() {
        let text: String = case
            .spool_seed
            .iter()
            .map(|row| format!("{row}\n"))
            .collect();
        std::fs::write(spool_path(world, case), text).unwrap();
    }
}

/// A fake is on this machine, on a port that is not a real service's; the one name allowed
/// beyond that is `.invalid`, which cannot resolve (the guard test points it at the proxy).
fn assert_fake(what: &str, address: &str) {
    let host = address.trim_start_matches("http://").trim_end_matches('/');
    assert!(
        host.starts_with("127.0.0.1:") || host.contains(".invalid"),
        "{what} must be a fake on this machine, not {address}"
    );
    let port: u16 = host
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    assert!(
        !REAL_PORTS.contains(&port),
        "{what} must not be on a real service's port: {address}"
    );
}

/// `slack` is where both sides send Slack calls: never left unset (the client's default is the
/// real Slack) and never off this machine.
fn run_side(
    python_side: bool,
    case: &Case,
    world: &Path,
    door: &str,
    slack: &str,
    shared: &Shared,
) -> Out {
    assert_fake("the door", door);
    assert_fake("Slack", slack);
    let mut cmd = if python_side {
        let mut c = Command::new(python());
        c.arg(root().join("agents/slack/card.py"));
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.args(["card", "morning", "--now", &case.now]);
        c
    };
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", world)
        .env("BORING_EVENT_LOG", spool_path(world, case))
        .env("BORING_VAULT_DIR", &shared.vault)
        .env("BORING_SLACK_API_URL", format!("{slack}/slack"))
        // reqwest and urllib send what is not loopback to the proxy; the fake is loopback
        .env("HTTP_PROXY", &case.proxy)
        .env("HTTPS_PROXY", &case.proxy)
        .env("http_proxy", &case.proxy)
        .env("https_proxy", &case.proxy)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        // the card calls no model; a call would find nothing here
        .env("OLLAMA_HOST", "127.0.0.1:9")
        .current_dir(world)
        .stdin(Stdio::null());
    if case.config.is_some() {
        cmd.env("BORING_CONFIG", &shared.config);
    }
    if case.token {
        cmd.env("SLACK_BOT_TOKEN", TOKEN);
    }
    if case.channel {
        cmd.env("SLACK_CARD_CHANNEL", CHANNEL);
    }
    match case.door_env {
        DoorEnv::Set => {
            cmd.env("BORING_DOOR_URL", door);
        }
        DoorEnv::Slash => {
            cmd.env("BORING_DOOR_URL", format!("{door}/"));
        }
        DoorEnv::Empty => {
            cmd.env("BORING_DOOR_URL", "");
        }
        DoorEnv::Dead => {
            cmd.env("BORING_DOOR_URL", NO_ONE);
        }
        DoorEnv::Missing => {}
    }
    if python_side {
        cmd.env("PYTHONDONTWRITEBYTECODE", "1")
            .env("NO_COLOR", "1")
            .env("PYTHONPATH", fixtures())
            .env("MORNING_POST_PARITY_NOW", &case.now);
    }
    for (k, v) in &case.env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap_or_else(|e| {
        panic!(
            "cannot start the {} side: {e}",
            if python_side { "python" } else { "rust" }
        )
    });
    Out {
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        code: out.status.code().unwrap_or(-1),
    }
}

/// The lines whose tail is a library's own wording are cut where the library starts talking; what
/// the card itself says stays whole. The Slack SDK's own log lines about a request it will retry
/// are Python's noise, not the card's.
fn stderr_lines(text: &str) -> Vec<String> {
    const LIBRARY: [&str; 7] = [
        "urlopen error",
        "Connection refused",
        "Remote end closed",
        "RemoteDisconnected",
        "IncompleteRead",
        "error sending request",
        "Connection reset",
    ];
    const NOISE: [&str; 2] = ["Failed to send a request to Slack API server", "Retry"];
    // what a library or the operating system says after the card's own words
    const TAILS: [&str; 8] = [
        "Expecting value",
        "expected ident",
        "[Errno",
        "os error",
        "Remote end closed",
        "error sending request",
        "Connection refused",
        "Connection reset",
    ];
    text.lines()
        .filter(|line| !NOISE.iter().any(|n| line.contains(n)))
        .map(|line| {
            if let Some(rest) = line
                .strip_prefix("[event-log] DB read failed:")
                .or_else(|| line.strip_prefix("[event-log] DB sink failed:"))
                && !rest.starts_with(" HTTP Error")
            {
                return line[..line.len() - rest.len()].to_owned();
            }
            for prefix in ["[card] auth_test failed:", "[card] 카드 거부:"] {
                if line.starts_with(prefix) && TAILS.iter().any(|t| line.contains(t)) {
                    return prefix.to_owned();
                }
            }
            if LIBRARY.iter().any(|l| line.contains(l))
                && let Some(at) = line.find("http://127.0.0.1:")
                && let Some(colon) = line[at..].find(": ")
            {
                return line[..=at + colon].to_owned();
            }
            line.to_owned()
        })
        .filter(|line| !line.is_empty())
        .collect()
}

/// The end of a traceback: langgraph adds a note line after the exception's own line, so the
/// message is looked for in the last few lines.
fn last_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join("\n")
}

struct Verdict {
    name: String,
    diffs: Vec<String>,
    rust: (i32, String),
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn is_event_post(s: &Seen) -> bool {
    s.method == "POST" && s.target == "/events"
}

/// The events a side wrote, in order: what the door was sent, then what is in the spool.
fn events_of(side: &Side) -> Vec<Value> {
    let mut rows: Vec<Value> = side
        .seen
        .iter()
        .filter(|s| is_event_post(s))
        .filter_map(|s| serde_json::from_slice(&s.body).ok())
        .collect();
    let spooled: Vec<Value> = text(side.spool.as_deref().unwrap_or_default())
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    rows.extend(spooled.into_iter().skip(side.seed.len()));
    rows
}

fn count(seen: &[Seen], method: &str, target: &str) -> usize {
    seen.iter()
        .filter(|s| s.method == method && s.target == target)
        .count()
}

fn posted_card(seen: &[Seen]) -> String {
    seen.iter()
        .filter(|s| s.target == "/slack/chat.postMessage")
        .map(|s| {
            // the body is JSON with `\uXXXX` escapes: read it back so the check sees the text
            serde_json::from_slice::<Value>(&s.body)
                .map_or_else(|_| text(&s.body), |v| v.to_string())
        })
        .collect()
}

fn check(side: &Side, expect: &Expect) -> Option<String> {
    let stdout = text(&side.out.stdout);
    let names = || -> Vec<String> {
        events_of(side)
            .iter()
            .filter_map(|r| r["event"].as_str().map(ToOwned::to_owned))
            .collect()
    };
    match expect {
        Expect::Stdout(needle) if !stdout.contains(needle) => {
            Some(format!("stdout lacks {needle:?}: {stdout:?}"))
        }
        Expect::Stderr(needle) if !side.out.stderr.contains(needle) => {
            Some(format!("stderr lacks {needle:?}: {:?}", side.out.stderr))
        }
        Expect::Events(want) => {
            let got: Vec<String> = names();
            let want: Vec<String> = want.iter().map(|s| (*s).to_owned()).collect();
            (got != want).then(|| format!("events are {got:?}, wanted {want:?}"))
        }
        Expect::HasEvent(name) if !names().iter().any(|n| n == name) => {
            Some(format!("no {name} event was written"))
        }
        Expect::LacksEvent(name) if names().iter().any(|n| n == name) => {
            Some(format!("a {name} event was written"))
        }
        Expect::Posts(n) => {
            let got = count(&side.seen, "POST", "/slack/chat.postMessage");
            (got != *n).then(|| format!("{got} posts reached Slack, wanted {n}"))
        }
        Expect::Auths(n) => {
            let got = count(&side.seen, "POST", "/slack/auth.test");
            (got != *n).then(|| format!("{got} auth.test calls reached Slack, wanted {n}"))
        }
        Expect::Handovers(n) => {
            let got = count(&side.seen, "POST", "/handover");
            (got != *n).then(|| format!("{got} handovers reached the door, wanted {n}"))
        }
        Expect::Card(needle) if !posted_card(&side.seen).contains(needle) => {
            Some(format!("the posted card lacks {needle:?}"))
        }
        Expect::NoCard(needle) if posted_card(&side.seen).contains(needle) => {
            Some(format!("the posted card has {needle:?}"))
        }
        Expect::Shed
            if !events_of(side)
                .iter()
                .any(|r| r["event"] == "card_row" && r["shown"] == json!(false)) =>
        {
            Some("no card_row says it was left out".to_owned())
        }
        Expect::Silent if !side.seen.is_empty() => {
            Some(format!("{} requests reached the fake", side.seen.len()))
        }
        _ => None,
    }
}

async fn run_case(case: Case, work: PathBuf) -> Verdict {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake {
        case: Arc::new(case.clone()),
        seen: Arc::clone(&seen),
    };
    let door = Arc::new(serve(fake).await);

    let dir = work.join(case.name.replace([' ', '/'], "_"));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let shared = Arc::new(build_shared(&dir, &case));
    let mut sides = Vec::new();
    for python_side in [true, false] {
        let world = dir.join(if python_side { "py" } else { "rs" });
        std::fs::create_dir_all(&world).unwrap();
        build_world(&world, &case);
        seen.lock().unwrap().clear();
        let (c, w, d, s) = (
            case.clone(),
            world.clone(),
            Arc::clone(&door),
            Arc::clone(&shared),
        );
        let out = tokio::task::spawn_blocking(move || run_side(python_side, &c, &w, &d, &d, &s))
            .await
            .unwrap();
        sides.push(Side {
            out,
            seen: seen.lock().unwrap().clone(),
            spool: std::fs::read(spool_path(&world, &case)).ok(),
            seed: case.spool_seed.clone(),
        });
    }
    let (py, rs) = (&sides[0], &sides[1]);
    if std::env::var_os("MORNING_POST_PARITY_DUMP").is_some() {
        println!(
            "DUMP {}\n  stdout {:?}\n  stderr {:?}\n  events {:?}",
            case.name,
            text(&rs.out.stdout),
            rs.out.stderr,
            events_of(rs)
                .iter()
                .map(|r| r["event"].as_str().unwrap_or("?").to_owned())
                .collect::<Vec<_>>()
        );
    }

    let mut diffs = Vec::new();
    if py.out.stdout != rs.out.stdout {
        diffs.push(format!(
            "stdout\n  py: {:?}\n  rs: {:?}",
            text(&py.out.stdout),
            text(&rs.out.stdout)
        ));
    }
    if py.out.code != rs.out.code {
        diffs.push(format!("exit py={} rs={}", py.out.code, rs.out.code));
    }
    match case.crash {
        Crash::No => {
            if stderr_lines(&py.out.stderr) != stderr_lines(&rs.out.stderr) {
                diffs.push(format!(
                    "stderr\n  py: {:?}\n  rs: {:?}",
                    py.out.stderr, rs.out.stderr
                ));
            }
        }
        Crash::Same | Crash::With(_) => {
            if !py.out.stderr.contains("Traceback") {
                diffs.push(format!(
                    "python was expected to die with a traceback: {:?}",
                    py.out.stderr
                ));
            }
            let message = rs.out.stderr.trim_end().strip_prefix("[card] ");
            match message {
                None => diffs.push(format!(
                    "rust stderr is not a card line: {:?}",
                    rs.out.stderr
                )),
                Some(message) if matches!(case.crash, Crash::Same) => {
                    if !py.out.stderr.contains(message) {
                        diffs.push(format!(
                            "the traceback does not carry rust's message\n  py: {:?}\n  rs: {message:?}",
                            last_lines(&py.out.stderr)
                        ));
                    }
                }
                Some(_) => {}
            }
            if let Crash::With(needle) = case.crash {
                for (side, err) in [("py", &py.out.stderr), ("rs", &rs.out.stderr)] {
                    if !last_lines(err).contains(needle) {
                        diffs.push(format!(
                            "{side}: the last stderr lines lack {needle:?}: {:?}",
                            last_lines(err)
                        ));
                    }
                }
            }
        }
    }
    if py.seen != rs.seen {
        let show = |seen: &[Seen]| {
            seen.iter()
                .map(|s| {
                    format!(
                        "\n    {} {} ct={:?} auth={:?} body={}",
                        s.method,
                        s.target,
                        s.content_type,
                        s.authorization,
                        text(&s.body)
                    )
                })
                .collect::<String>()
        };
        diffs.push(format!(
            "requests\n  py:{}\n  rs:{}",
            show(&py.seen),
            show(&rs.seen)
        ));
    }
    if py.spool != rs.spool {
        diffs.push(format!(
            "spool\n  py: {:?}\n  rs: {:?}",
            py.spool.as_deref().map(text),
            rs.spool.as_deref().map(text)
        ));
    }
    if rs.out.code != case.exit {
        diffs.push(format!(
            "expected exit {}, rust gave {}: Python and Rust agree on a result nobody expects",
            case.exit, rs.out.code
        ));
    }
    for expect in &case.expect {
        if let Some(why) = check(rs, expect) {
            diffs.push(why);
        }
    }
    let shown = format!(
        "{} requests, {} events | {}",
        rs.seen.len(),
        events_of(rs).len(),
        last_lines(&rs.out.stderr).replace('\n', " | ")
    );
    Verdict {
        name: case.name.clone(),
        diffs,
        rust: (rs.out.code, shown),
    }
}

async fn run_all(cases: Vec<Case>) -> Vec<Verdict> {
    python_ready();
    let work = tempfile::tempdir().unwrap();
    let mut verdicts = Vec::new();
    for chunk in cases.chunks(CONCURRENCY) {
        let handles: Vec<_> = chunk
            .iter()
            .cloned()
            .map(|c| tokio::spawn(run_case(c, work.path().to_path_buf())))
            .collect();
        for h in handles {
            verdicts.push(h.await.unwrap());
        }
    }
    verdicts
}

fn report(verdicts: &[Verdict]) {
    let mut failures = Vec::new();
    for v in verdicts {
        if v.diffs.is_empty() {
            println!("PASS {:64} exit {} | {}", v.name, v.rust.0, v.rust.1);
        } else {
            failures.push(format!("FAIL {}\n{}", v.name, v.diffs.join("\n")));
        }
    }
    let matched = verdicts.len() - failures.len();
    println!("PARITY {matched} of {} cases match", verdicts.len());
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_morning_card_posts_like_card_py() {
    let mut cases = scenes();
    let names: std::collections::HashSet<_> = cases.iter().map(|c| c.name.clone()).collect();
    assert_eq!(names.len(), cases.len(), "two scenes share a name");
    // For iterating by hand only: MORNING_POST_PARITY_ONLY=<part of a case name>.
    if let Ok(only) = std::env::var("MORNING_POST_PARITY_ONLY") {
        cases.retain(|c| c.name.contains(&only));
        assert!(!cases.is_empty(), "no case name contains {only:?}");
    }
    let verdicts = run_all(cases).await;
    report(&verdicts);
}

/// The guard under every case: an address that is not on this machine goes to the proxy the
/// harness names and nowhere else. The door's address is a name that cannot resolve (`.invalid`)
/// and the proxy hangs up, so each side must try the proxy (a connection counted there), reach no
/// fake, and give up in seconds with the same exit code. Slack is a port nothing listens on: the
/// run ends at `auth.test` and no card is posted anywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_address_off_the_machine_goes_to_the_proxy_and_nowhere_else() {
    python_ready();
    let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", proxy_listener.local_addr().unwrap());
    let proxied = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&proxied);
    std::thread::spawn(move || {
        use std::io::Read as _;
        for stream in proxy_listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf);
        }
    });
    let case = Case {
        name: "off-the-machine".to_owned(),
        proxy,
        ..base()
    };
    let work = tempfile::tempdir().unwrap();
    let shared = Arc::new(build_shared(&work.path().canonicalize().unwrap(), &case));
    for python_side in [true, false] {
        let world = work.path().join(if python_side { "py" } else { "rs" });
        std::fs::create_dir_all(&world).unwrap();
        let before = proxied.load(Ordering::SeqCst);
        let started = std::time::Instant::now();
        let (c, w, s) = (case.clone(), world.clone(), Arc::clone(&shared));
        // `assert_fake` allows the one name that cannot resolve
        let out = tokio::task::spawn_blocking(move || {
            run_side(python_side, &c, &w, "http://door.invalid:5555", NO_ONE, &s)
        })
        .await
        .unwrap();
        let side = if python_side { "python" } else { "rust" };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "{side}: a refused proxy must end the run in seconds, it took {:?}",
            started.elapsed()
        );
        assert!(
            proxied.load(Ordering::SeqCst) > before,
            "{side}: the off-machine address never reached the proxy, so it went somewhere else"
        );
        assert_eq!(out.code, 1, "{side}: stderr {}", out.stderr);
        assert!(out.stdout.is_empty(), "{side}: said something with no door");
        assert!(
            out.stderr.contains("auth_test failed"),
            "{side}: the run did not stop at auth.test: {}",
            out.stderr
        );
    }
}

/// `CARD_DRY_RUN` runs the model and `CARD_RENDER_ONLY` is the `--render-only` flag: a run that
/// finds either set has no Python twin here, and the Rust side refuses before it reads or posts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_with_no_port_is_refused_before_anything_is_read_or_posted() {
    for (name, hint) in [
        ("CARD_DRY_RUN", "dry run"),
        ("CARD_RENDER_ONLY", "--render-only"),
    ] {
        let mut case = base();
        case.env.push((name, "1".to_owned()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let door = serve(Fake {
            case: Arc::new(case.clone()),
            seen: Arc::clone(&seen),
        })
        .await;
        let work = tempfile::tempdir().unwrap();
        let dir = work.path().canonicalize().unwrap();
        let shared = build_shared(&dir, &case);
        let world = dir.join("rs");
        std::fs::create_dir_all(&world).unwrap();
        let (c, w, d) = (case.clone(), world.clone(), door.clone());
        let out = tokio::task::spawn_blocking(move || run_side(false, &c, &w, &d, &d, &shared))
            .await
            .unwrap();
        assert_eq!(out.code, 2, "{name}: stderr {}", out.stderr);
        assert!(out.stdout.is_empty(), "{name}: said something");
        assert!(
            out.stderr.contains(name) && out.stderr.contains(hint),
            "{name}: {}",
            out.stderr
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "{name}: a request reached the fake"
        );
    }
}
