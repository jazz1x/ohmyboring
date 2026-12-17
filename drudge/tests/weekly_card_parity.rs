//! `drudge card weekly` against `agents/slack/weekly_card.py` — same week, same answers.
//!
//! Every case builds a vault in two temp worlds (one per side), starts one fake server that is
//! the door (`/events` read and write, `/weekly`) and Slack (`/slack/<method>`), and runs the
//! Python card and the Rust card against it in turn, both with the clock pinned to the day the
//! Python pins use (2026-09-28T09:00+09:00, a Monday). Compared: stdout bytes, exit code, every
//! request the fake received (method, path and query, content-type, authorization, body bytes),
//! the event spool, and stderr by its line prefixes (the tail of a transport error names the HTTP
//! library's own wording). The scenes are `src/ohmyboring/weekly/test_pins.py`'s, plus the ways a
//! reply, a refusal or a vault file can go wrong that the pins do not reach.
//!
//! Python is `$WEEKLY_PARITY_PYTHON`, else the checkout's `.venv/bin/python`, else `python3`; it
//! needs the repo's dependencies. A python that cannot start or import them is a red test, not a
//! skip. No case talks to real Slack: both sides post to the fake through `BORING_SLACK_API_URL`
//! (Python through the shim in `tests/fixtures/weekly_card_parity/sitecustomize.py`).
//!
//! The real-vault run is `#[ignore]`: it reads the owner's actual daily briefs.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::format_collect,
    clippy::format_push_string,
    clippy::panic,
    clippy::struct_excessive_bools,
    clippy::too_many_lines
)]

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const NOW: &str = "2026-09-28T09:00:00+09:00";
const TOKEN: &str = "tok-parity";
const CHANNEL: &str = "D0123456789";
const CONCURRENCY: usize = 8;
/// The discard port: nothing listens there, so a connection through it is refused.
const NO_ONE: &str = "http://127.0.0.1:9";

const ANSWER: &str = "# kb-rag-bot\n- Blocked: 컨플루언스 상태 확인 불가\n- Next: 색인 재시도\n- Done: 임베딩 배치 끝\n\n# foodspring-front\n- Next: 샘플링 확인\n- Decision: 캐시는 하루\n";
const DAILY: &str = "---\nid: daily\n---\n# kb-rag-bot\n- Blocked: 컨플루언스 상태 확인 불가 {n}\n- Done: 배치 {n}\n\n# foodspring-front\n- Next: 샘플링 확인 {n}\n";
const NO_PROJECT_DAILY: &str = "---\nid: daily\n---\n- 없음\n";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn python() -> String {
    if let Ok(p) = std::env::var("WEEKLY_PARITY_PYTHON") {
        return p;
    }
    let venv = root().join(".venv/bin/python");
    if venv.exists() {
        return venv.to_string_lossy().into_owned();
    }
    "python3".to_owned()
}

/// The Python side needs the repo's dependencies; checked once so a missing one is one clear
/// failure and not two hundred diffs.
fn python_ready() {
    static CHECKED: OnceLock<()> = OnceLock::new();
    CHECKED.get_or_init(|| {
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/weekly_card_parity");
        let out = Command::new(python())
            .args([
                "-c",
                "import slack_sdk, langgraph, sitecustomize; print(sitecustomize.__file__)",
            ])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("PYTHONPATH", &fixtures)
            .output()
            .unwrap_or_else(|e| panic!("cannot start python ({}): {e}", python()));
        assert!(
            out.status.success(),
            "python ({}) cannot import slack_sdk and langgraph: {}",
            python(),
            String::from_utf8_lossy(&out.stderr)
        );
        // the shim is what keeps Python off the real Slack: another `sitecustomize` ahead of it
        // on the path would leave the guard off without a word
        let loaded = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let want = fixtures.join("sitecustomize.py");
        assert_eq!(
            std::fs::canonicalize(&loaded).ok(),
            std::fs::canonicalize(&want).ok(),
            "python loads {loaded} as sitecustomize, not the guard shim {}",
            want.display()
        );
    });
}

// ───────────────────────── the world a case runs in ─────────────────────────

fn week(count: usize, body: &str) -> Vec<(String, Vec<u8>)> {
    (0..count)
        .map(|i| {
            (
                format!("2026-09-{}", 28 - i),
                body.replace("{n}", &i.to_string()).into_bytes(),
            )
        })
        .collect()
}

/// Seven days of the shapes a real brief takes: markup characters, a CRLF file with a BOM, a note
/// with no frontmatter, an empty body, a missing day, headings that are not projects.
fn rich_week() -> Vec<(String, Vec<u8>)> {
    let daily = |n: usize| {
        let mut s = String::from("---\nid: daily\ntags: [a, b]\n---\n");
        s += &format!(
            "# kb-rag-bot\n- Blocked: 컨플루언스 <상태> & 확인 불가 {n}\n- Stalled: 색인 정체 장기\n- Next: 색인 재시도를 해야 합니다.\n- Done: 임베딩 배치 끝했습니다.\n\n"
        );
        s += &format!("# foodspring-front\n- Next: **샘플링** 확인 {n}\n- Risk: 캐시 정책 {n}\n");
        if n.is_multiple_of(2) {
            s += "- Blocked: 배포 키 만료\n";
        }
        // a Stalled-only project with more days than the Blocked foodspring-front: the
        // intervention order is (days desc, label order), and only this tells the two keys apart
        s += "# late-stall\n- Stalled: 늦은 정체\n";
        if n.is_multiple_of(3) {
            s += "# oh-my-codereview\n- Stalled: 리뷰 대기\n- Done: 완료됨\n";
        }
        s += "## 1. **문제 개요**\n- Fact: 흘러든 항목\n### Done\n- 완료 A\n- 완료 B\n# Brief\n- Decision：전각 콜론 결정\n나머지 한 줄\n";
        s
    };
    let mut days = Vec::new();
    for n in 0..7usize {
        if n == 3 {
            continue;
        }
        let date = format!("2026-09-{}", 28 - n);
        let body: Vec<u8> = match n {
            1 => {
                let mut b = vec![0xEF, 0xBB, 0xBF];
                b.extend(daily(n).replace('\n', "\r\n").into_bytes());
                b
            }
            2 => daily(n)
                .split("---\n")
                .last()
                .unwrap_or_default()
                .as_bytes()
                .to_vec(),
            4 => b"---\nid: daily\n---\n".to_vec(),
            _ => daily(n).into_bytes(),
        };
        days.push((date, body));
    }
    days
}

fn busy_answer() -> String {
    let mut a = String::new();
    for p in ["alpha-svc", "beta-front", "gamma-bot", "delta-db"] {
        a += &format!("# {p}\n");
        for i in 0..2 {
            a += &format!("- Blocked: {p} 막힘 {i} — 원인 조사를 해야 합니다.\n");
        }
        for i in 0..7 {
            a += &format!("- Next: {p} 다음 {i} <a&b>\n");
        }
        for i in 0..3 {
            a += &format!("- Stalled: {p} 정체 {i}\n");
        }
        a += "- Risk: 위험 요소\n- Decision: 결정 사항입니다.\n- Fact: 사실 하나\n";
        for i in 0..5 {
            a += &format!("- Done: {p} 끝 {i}했습니다.\n");
        }
    }
    a += "# beta-front\n- Next: alpha-svc 다음 1 <a&b>\n";
    a += &format!("# long-one\n- Fact: {}\n", "가나다라마바사 ".repeat(500));
    a
}

fn mid_answer() -> String {
    let mut a = String::from("# one\n- Blocked: 하나 막힘\n");
    for i in 0..6 {
        a += &format!("- Next: 다음 {i}\n");
    }
    a += "# two\n- Stalled: 정체 a\n- Stalled: 정체 b\n- Done: 끝 1\n- Done: 끝 2\n- Done: 끝 3\n- Done: 끝 4\n- Decision: 결정\n";
    a
}

#[derive(Clone, Debug)]
enum Days {
    Full,
    Two,
    One,
    Zero,
    TwoNoProject,
    Rich,
    /// The owner's vault, read in place.
    Real(PathBuf),
}

impl Days {
    fn label(&self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Two => "two",
            Self::One => "one",
            Self::Zero => "zero",
            Self::TwoNoProject => "two-no-project",
            Self::Rich => "rich",
            Self::Real(_) => "real",
        }
    }

    fn files(&self) -> Vec<(String, Vec<u8>)> {
        match self {
            Self::Full => week(5, DAILY),
            Self::Two => week(2, DAILY),
            Self::One => week(1, DAILY),
            Self::Zero | Self::Real(_) => Vec::new(),
            Self::TwoNoProject => week(2, NO_PROJECT_DAILY),
            Self::Rich => rich_week(),
        }
    }

    /// Whether the card reads the trend (two days that name a project) or asks the engine.
    fn trend(&self) -> bool {
        matches!(self, Self::Full | Self::Two | Self::Rich)
    }
}

#[derive(Clone)]
enum At {
    Fake,
    Dead,
    Dropping,
}

#[derive(Clone)]
struct Case {
    name: String,
    days: Days,
    now: String,
    fmt: Option<&'static str>,
    token: bool,
    channel: bool,
    engine: Option<(u16, Vec<u8>)>,
    engine_at: At,
    slack: (u16, Vec<u8>),
    slack_at: At,
    events_get: (u16, Vec<u8>),
    events_post: u16,
    spool_pre: Option<String>,
    spool_blocked: bool,
    door_slash: bool,
    hang: bool,
    env: Vec<(&'static str, String)>,
    vault_under_home: bool,
    vault_via_boring_home: bool,
    bad_file: Option<Vec<u8>>,
    /// Where an address that is not on this machine is sent: a port nobody listens on, so that
    /// whatever either side tries to reach outside fails at once. Only the guard test changes it.
    proxy: String,
    /// (exit code, requests Slack should have seen): what both sides must agree on, so that two
    /// sides failing the same wrong way are not a pass.
    expect: Option<(i32, usize)>,
}

fn reply(answer: &str) -> (u16, Vec<u8>) {
    (
        200,
        json!({"answer": answer, "sources": []})
            .to_string()
            .into_bytes(),
    )
}

fn base() -> Case {
    Case {
        name: String::new(),
        days: Days::Full,
        now: NOW.to_owned(),
        fmt: Some("blocks"),
        token: true,
        channel: true,
        engine: Some(reply(ANSWER)),
        engine_at: At::Fake,
        slack: (200, br#"{"ok": true, "ts": "1234.5678"}"#.to_vec()),
        slack_at: At::Fake,
        events_get: (200, json!({"entries": []}).to_string().into_bytes()),
        events_post: 200,
        spool_pre: None,
        spool_blocked: false,
        door_slash: false,
        hang: false,
        env: Vec::new(),
        vault_under_home: false,
        vault_via_boring_home: false,
        bad_file: None,
        proxy: NO_ONE.to_owned(),
        expect: Some((0, 1)),
    }
}

fn entries(rows: &[Value]) -> (u16, Vec<u8>) {
    (200, json!({"entries": rows}).to_string().into_bytes())
}

fn posted_row(week: &str, ts: &str) -> Value {
    json!({"event": "weekly_card", "component": "slack-card", "status": "ok", "week": week, "ts": ts})
}

// ───────────────────────── the scenes ─────────────────────────

#[derive(Clone, Copy)]
enum Set {
    All,
    Some,
    FullOnly,
}

impl Set {
    fn days(self) -> Vec<Days> {
        match self {
            Self::All => vec![
                Days::Full,
                Days::Two,
                Days::One,
                Days::Zero,
                Days::TwoNoProject,
                Days::Rich,
            ],
            Self::Some => vec![Days::Full, Days::One, Days::Zero],
            Self::FullOnly => vec![Days::Full],
        }
    }
}

struct Scene {
    name: &'static str,
    days: Set,
    tweak: fn(&mut Case),
    /// engine path, trend path: (exit code, requests Slack saw)
    expect: ((i32, usize), (i32, usize)),
}

const ALL_DAYS: Set = Set::All;
const SOME_DAYS: Set = Set::Some;
const FULL_ONLY: Set = Set::FullOnly;

const NO_POST: (i32, usize) = (0, 0);
const POSTED: (i32, usize) = (0, 1);
const FAILED_RUN: (i32, usize) = (3, 0);

fn engine_fails() -> ((i32, usize), (i32, usize)) {
    (FAILED_RUN, POSTED)
}

fn s(
    name: &'static str,
    days: Set,
    tweak: fn(&mut Case),
    expect: ((i32, usize), (i32, usize)),
) -> Scene {
    Scene {
        name,
        days,
        tweak,
        expect,
    }
}

fn scenes() -> Vec<Scene> {
    let any = (POSTED, POSTED);
    vec![
        // The pins: the two settings the card cannot post without.
        s(
            "token-missing",
            FULL_ONLY,
            |c| c.token = false,
            ((2, 0), (2, 0)),
        ),
        // hermes's multi-workspace setting is a comma list; the weekly card sends the whole value
        // (the press path alone takes the first token), on both sides.
        s(
            "token-list-goes-whole",
            FULL_ONLY,
            |c| c.env.push(("SLACK_BOT_TOKEN", "xoxb-a, xoxb-b".to_owned())),
            ((0, 1), (0, 1)),
        ),
        s(
            "channel-missing",
            FULL_ONLY,
            |c| c.channel = false,
            ((2, 0), (2, 0)),
        ),
        s(
            "both-missing",
            FULL_ONLY,
            |c| {
                c.token = false;
                c.channel = false;
            },
            ((2, 0), (2, 0)),
        ),
        // The pins: already posted this ISO week, and only an older week.
        s(
            "already-posted",
            FULL_ONLY,
            |c| {
                c.events_get =
                    entries(&[posted_row("2026-W40", "1.6"), posted_row("2026-W40", "1.5")]);
            },
            (NO_POST, NO_POST),
        ),
        s(
            "older-week-only",
            FULL_ONLY,
            |c| {
                c.events_get = entries(&[posted_row("2026-W39", "1.5")]);
            },
            any,
        ),
        s(
            "already-posted-from-the-spool",
            FULL_ONLY,
            |c| {
                c.events_get = (500, b"{}".to_vec());
                c.spool_pre = Some(format!("{}\n", posted_row("2026-W40", "3.3")));
            },
            (NO_POST, NO_POST),
        ),
        s(
            "events-reply-is-not-json",
            FULL_ONLY,
            |c| c.events_get = (200, b"nope".to_vec()),
            any,
        ),
        s(
            "events-row-without-ts",
            FULL_ONLY,
            |c| {
                c.events_get = entries(&[json!({"event": "weekly_card", "week": "2026-W40"})]);
            },
            any,
        ),
        s(
            "events-row-with-nested-attributes",
            FULL_ONLY,
            |c| {
                c.events_get = entries(&[json!({"attributes": {"week": "2026-W40", "ts": "9.9"}})]);
            },
            (NO_POST, NO_POST),
        ),
        s(
            "events-row-with-a-numeric-ts",
            FULL_ONLY,
            |c| {
                c.events_get = entries(&[json!({"week": "2026-W40", "ts": 7})]);
            },
            (NO_POST, NO_POST),
        ),
        // Python's `.decode("utf-8")` of the reply is outside its `except`, so the run dies (3)
        // before anything is posted; the spool is not consulted.
        s(
            "events-reply-is-not-utf8",
            FULL_ONLY,
            |c| c.events_get = (200, vec![b'{', 0xFF, 0xFE, b'}']),
            (FAILED_RUN, FAILED_RUN),
        ),
        // The spool keeps only the last 20 rows of the event: the W40 row is the 23rd of 25.
        s(
            "spool-holds-more-than-twenty-rows",
            FULL_ONLY,
            |c| {
                c.events_get = (500, b"{}".to_vec());
                let rows: Vec<String> = (1..=25)
                    .map(|i| {
                        let week = if i == 23 { "2026-W40" } else { "2026-W39" };
                        posted_row(week, &format!("{i}.5")).to_string()
                    })
                    .collect();
                c.spool_pre = Some(format!("{}\n", rows.join("\n")));
            },
            (NO_POST, NO_POST),
        ),
        // The clock: half past midnight on Monday is still Monday in Seoul (Sunday in UTC), and
        // late Sunday night is the week before.
        s(
            "monday-half-past-midnight-in-seoul",
            ALL_DAYS,
            |c| "2026-09-28T00:30:00+09:00".clone_into(&mut c.now),
            any,
        ),
        s(
            "sunday-half-past-eleven-in-seoul",
            ALL_DAYS,
            |c| "2026-09-27T23:30:00+09:00".clone_into(&mut c.now),
            any,
        ),
        // The pins: the post, and what the engine can say.
        s("engine-answers", ALL_DAYS, |_| {}, any),
        s(
            "engine-answers-with-sources",
            ALL_DAYS,
            |c| {
                c.engine = Some((200, json!({"answer": ANSWER, "sources": [{"title": "wiki-1", "path": "vault/wiki/wiki-1.md"}]}).to_string().into_bytes()));
            },
            any,
        ),
        s(
            "engine-answers-mid-sized",
            ALL_DAYS,
            |c| c.engine = Some(reply(&mid_answer())),
            any,
        ),
        s(
            "engine-answers-busy",
            ALL_DAYS,
            |c| c.engine = Some(reply(&busy_answer())),
            any,
        ),
        s(
            "engine-answers-blank",
            ALL_DAYS,
            |c| c.engine = Some(reply("  ")),
            (NO_POST, POSTED),
        ),
        s(
            "engine-unreachable",
            ALL_DAYS,
            |c| c.engine_at = At::Dead,
            engine_fails(),
        ),
        s(
            "engine-not-json",
            ALL_DAYS,
            |c| c.engine = Some((200, b"<html>502</html>".to_vec())),
            engine_fails(),
        ),
        s(
            "engine-answers-a-list",
            ALL_DAYS,
            |c| c.engine = Some((200, b"[1]".to_vec())),
            engine_fails(),
        ),
        s(
            "engine-hangs",
            ALL_DAYS,
            |c| {
                c.engine = None;
                c.hang = true;
            },
            engine_fails(),
        ),
        s(
            "slack-refuses",
            ALL_DAYS,
            |c| {
                c.slack = (
                    200,
                    br#"{"ok": false, "error": "channel_not_found"}"#.to_vec(),
                );
            },
            ((1, 1), (1, 1)),
        ),
        s(
            "record-fails-everywhere",
            ALL_DAYS,
            |c| {
                c.events_post = 500;
                c.spool_blocked = true;
            },
            any,
        ),
        s(
            "record-falls-to-the-spool",
            ALL_DAYS,
            |c| c.events_post = 500,
            any,
        ),
        // Beyond the pins: other ways a reply goes wrong.
        s(
            "engine-500",
            SOME_DAYS,
            |c| c.engine = Some((500, b"boom".to_vec())),
            engine_fails(),
        ),
        s(
            "engine-drops-the-connection",
            SOME_DAYS,
            |c| c.engine_at = At::Dropping,
            engine_fails(),
        ),
        s(
            "engine-empty-body",
            SOME_DAYS,
            |c| c.engine = Some((200, Vec::new())),
            engine_fails(),
        ),
        s(
            "engine-answers-null",
            SOME_DAYS,
            |c| c.engine = Some((200, b"null".to_vec())),
            engine_fails(),
        ),
        s(
            "engine-answer-is-a-number",
            SOME_DAYS,
            |c| {
                c.engine = Some((200, br#"{"answer": 5}"#.to_vec()));
            },
            engine_fails(),
        ),
        s(
            "engine-answer-is-a-list",
            SOME_DAYS,
            |c| {
                c.engine = Some((200, br#"{"answer": ["a"]}"#.to_vec()));
            },
            engine_fails(),
        ),
        s(
            "engine-answer-is-false",
            SOME_DAYS,
            |c| {
                c.engine = Some((200, br#"{"answer": false}"#.to_vec()));
            },
            (NO_POST, POSTED),
        ),
        s(
            "engine-reply-is-not-utf8",
            SOME_DAYS,
            |c| {
                c.engine = Some((200, vec![b'{', 0xE2, 0x82]));
            },
            engine_fails(),
        ),
        s(
            "slack-500",
            SOME_DAYS,
            |c| c.slack = (500, b"oops".to_vec()),
            ((1, 1), (1, 1)),
        ),
        s(
            "slack-answers-text",
            SOME_DAYS,
            |c| c.slack = (200, b"<html>".to_vec()),
            ((1, 1), (1, 1)),
        ),
        s(
            "slack-ok-without-ts",
            SOME_DAYS,
            |c| c.slack = (200, br#"{"ok": true}"#.to_vec()),
            any,
        ),
        s(
            "slack-answers-a-broken-object",
            SOME_DAYS,
            |c| c.slack = (200, b"{broken".to_vec()),
            ((1, 1), (1, 1)),
        ),
        s(
            "slack-answers-a-list",
            SOME_DAYS,
            |c| c.slack = (200, b"[1]".to_vec()),
            ((1, 1), (1, 1)),
        ),
        s(
            "slack-drops-the-connection",
            SOME_DAYS,
            |c| c.slack_at = At::Dropping,
            ((1, 2), (1, 2)),
        ),
        s(
            "door-url-with-a-trailing-slash",
            SOME_DAYS,
            |c| c.door_slash = true,
            any,
        ),
        s(
            "events-sink-is-the-spool-only",
            SOME_DAYS,
            |c| {
                c.env.push(("BORING_EVENT_SINK", "spool".to_owned()));
            },
            any,
        ),
        s(
            "events-sink-timeout-is-not-a-number",
            FULL_ONLY,
            |c| {
                c.env.push(("BORING_EVENT_SINK_TIMEOUT", "abc".to_owned()));
            },
            (FAILED_RUN, FAILED_RUN),
        ),
        // A number urlopen cannot take raises outside the `except`, so the run ends at 3.
        s(
            "events-sink-timeout-is-nan",
            FULL_ONLY,
            |c| {
                c.env.push(("BORING_EVENT_SINK_TIMEOUT", "nan".to_owned()));
            },
            (FAILED_RUN, FAILED_RUN),
        ),
        s(
            "events-sink-timeout-is-negative",
            FULL_ONLY,
            |c| {
                c.env.push(("BORING_EVENT_SINK_TIMEOUT", "-1".to_owned()));
            },
            (FAILED_RUN, FAILED_RUN),
        ),
        s(
            "events-sink-timeout-is-infinite",
            FULL_ONLY,
            |c| {
                c.env.push(("BORING_EVENT_SINK_TIMEOUT", "inf".to_owned()));
            },
            (FAILED_RUN, FAILED_RUN),
        ),
        s(
            "events-sink-timeout-is-ten-billion-seconds",
            FULL_ONLY,
            |c| {
                c.env.push(("BORING_EVENT_SINK_TIMEOUT", "1e10".to_owned()));
            },
            (FAILED_RUN, FAILED_RUN),
        ),
        s(
            "a-vault-file-is-not-utf8",
            SOME_DAYS,
            |c| c.bad_file = Some(vec![0xFF, 0xFE, b'x']),
            (FAILED_RUN, FAILED_RUN),
        ),
        s(
            "vault-under-home",
            SOME_DAYS,
            |c| c.vault_under_home = true,
            any,
        ),
        s(
            "vault-from-boring-home",
            SOME_DAYS,
            |c| c.vault_via_boring_home = true,
            any,
        ),
    ]
}

fn cases() -> Vec<Case> {
    let mut out = Vec::new();
    for scene in scenes() {
        for days in scene.days.days() {
            for fmt in ["blocks", "text"] {
                let mut c = base();
                (scene.tweak)(&mut c);
                c.name = format!("{} / {fmt} / {}", scene.name, days.label());
                c.expect = Some(if days.trend() {
                    scene.expect.1
                } else {
                    scene.expect.0
                });
                c.days = days.clone();
                c.fmt = Some(fmt);
                out.push(c);
            }
        }
    }
    // The format name is not read by the card; unset must be the same as the two named.
    for days in [Days::Full, Days::Zero] {
        let mut c = base();
        c.name = format!("engine-answers / unset / {}", days.label());
        c.days = days;
        c.fmt = None;
        out.push(c);
    }
    out
}

// ───────────────────────── the fake door and Slack ─────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
struct Seen {
    method: String,
    target: String,
    content_type: Option<String>,
    authorization: Option<String>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct Fake {
    engine: Option<(u16, Vec<u8>)>,
    slack: (u16, Vec<u8>),
    events_get: (u16, Vec<u8>),
    events_post: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
}

fn answer(status: u16, body: Vec<u8>) -> Response {
    (
        StatusCode::from_u16(status).unwrap(),
        [(header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

async fn route(
    State(fake): State<Fake>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let header_of = |name: &str| {
        headers
            .get(name)
            .map(|v| v.to_str().unwrap_or("<binary>").to_owned())
    };
    fake.seen.lock().unwrap().push(Seen {
        method: method.to_string(),
        target: uri
            .path_and_query()
            .map(ToString::to_string)
            .unwrap_or_default(),
        content_type: header_of("content-type"),
        authorization: header_of("authorization"),
        body: body.to_vec(),
    });
    let path = uri.path();
    if path.starts_with("/slack/") {
        return answer(fake.slack.0, fake.slack.1.clone());
    }
    match (method.as_str(), path.trim_start_matches('/')) {
        ("GET", "events") => answer(fake.events_get.0, fake.events_get.1.clone()),
        ("POST", "events") => answer(fake.events_post, b"{}".to_vec()),
        ("POST", "weekly") => match &fake.engine {
            Some((status, text)) => answer(*status, text.clone()),
            None => std::future::pending::<Response>().await,
        },
        _ => answer(404, b"{}".to_vec()),
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// Reads whatever arrives and closes the socket without answering; counts the connections.
fn dropping_listener() -> (String, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    std::thread::spawn(move || {
        use std::io::Read as _;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf);
        }
    });
    (format!("http://{addr}"), count)
}

fn dead_url() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", l.local_addr().unwrap())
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
    drops: usize,
}

struct Urls {
    door: String,
    sink: Option<String>,
    slack: String,
}

fn build_world(world: &Path, case: &Case) {
    let vault_rel = if case.vault_under_home {
        "oh-my-boring/vault"
    } else {
        "vault"
    };
    let wiki = world.join(vault_rel).join("wiki");
    std::fs::create_dir_all(&wiki).unwrap();
    for (date, body) in case.days.files() {
        std::fs::write(wiki.join(format!("daily-brief-{date}.md")), body).unwrap();
    }
    if let Some(bytes) = &case.bad_file {
        std::fs::write(wiki.join("daily-brief-2026-09-28.md"), bytes).unwrap();
    }
    if let Some(pre) = &case.spool_pre {
        std::fs::write(world.join("events.ndjson"), pre).unwrap();
    }
    if case.spool_blocked {
        std::fs::write(world.join("blocker"), "a file, not a directory").unwrap();
    }
}

fn spool_path(world: &Path, case: &Case) -> PathBuf {
    if case.spool_blocked {
        world.join("blocker/events.ndjson")
    } else {
        world.join("events.ndjson")
    }
}

fn run_side(python_side: bool, case: &Case, world: &Path, urls: &Urls) -> Out {
    assert!(
        urls.slack.starts_with("http://127.0.0.1:"),
        "the Slack address of a case must be a fake on this machine: {}",
        urls.slack
    );
    let mut cmd = if python_side {
        let mut c = Command::new(python());
        c.arg(root().join("agents/slack/weekly_card.py"));
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.args(["card", "weekly", "--now", &case.now]);
        if case.hang {
            c.args(["--budget-secs", "1"]);
        }
        c
    };
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", world)
        .env("BORING_EVENT_LOG", spool_path(world, case))
        // reqwest and urllib both send what is not loopback to the proxy; the fakes are loopback
        .env("HTTP_PROXY", &case.proxy)
        .env("HTTPS_PROXY", &case.proxy)
        .env("http_proxy", &case.proxy)
        .env("https_proxy", &case.proxy)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env("BORING_SLACK_API_URL", &urls.slack)
        .env(
            "BORING_DOOR_URL",
            if case.door_slash {
                format!("{}/", urls.door)
            } else {
                urls.door.clone()
            },
        )
        .current_dir(world)
        .stdin(Stdio::null());
    if python_side {
        cmd.env("PYTHONDONTWRITEBYTECODE", "1")
            .env("NO_COLOR", "1")
            .env(
                "PYTHONPATH",
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/weekly_card_parity"),
            )
            .env("WEEKLY_PARITY_NOW", &case.now);
        if case.hang {
            cmd.env("WEEKLY_PARITY_JOIN_CLAMP", "1");
        }
    }
    if let Some(sink) = &urls.sink {
        cmd.env("BORING_EVENT_SINK_URL", sink);
    }
    if case.token {
        cmd.env("SLACK_BOT_TOKEN", TOKEN);
    }
    if case.channel {
        cmd.env("SLACK_CARD_CHANNEL", CHANNEL);
    }
    if let Some(fmt) = case.fmt {
        cmd.env("BORING_BRIEFING_FORMAT", fmt);
    }
    if let Days::Real(vault) = &case.days {
        cmd.env("BORING_VAULT_DIR", vault);
    } else if case.vault_via_boring_home {
        cmd.env("BORING_HOME", world);
    } else if !case.vault_under_home {
        cmd.env("BORING_VAULT_DIR", world.join("vault"));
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

/// Prefixes of the lines whose tail is a library's own wording; what the card itself says stays
/// whole.
fn stderr_lines(text: &str) -> Vec<String> {
    const OPEN: [&str; 4] = [
        "[event-log] DB sink failed:",
        "[event-log] DB read failed:",
        "[weekly] 슬랙 전송 실패:",
        "[weekly] weekly_card event not recorded:",
    ];
    const OURS: [&str; 3] = [
        " HTTP Error",
        " The request to the Slack API failed.",
        " 'list' object has no attribute 'get'",
    ];
    const ENGINE_DOWN: &str = "엔진 가동 확인 필요. (";
    text.lines()
        .map(|line| {
            if let Some(at) = line.find(ENGINE_DOWN) {
                let cut = at + ENGINE_DOWN.len();
                return if line[cut..].starts_with("HTTP Error") {
                    line.to_owned()
                } else {
                    line[..cut].to_owned()
                };
            }
            for prefix in OPEN {
                if let Some(rest) = line.strip_prefix(prefix) {
                    return if OURS.iter().any(|o| rest.starts_with(o)) {
                        line.to_owned()
                    } else {
                        prefix.to_owned()
                    };
                }
            }
            line.to_owned()
        })
        .collect()
}

struct Verdict {
    name: String,
    diffs: Vec<String>,
    rust: (i32, usize),
    stdout_len: usize,
}

async fn run_case(case: Case, work: PathBuf) -> Verdict {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake {
        engine: case.engine.clone(),
        slack: case.slack.clone(),
        events_get: case.events_get.clone(),
        events_post: case.events_post,
        seen: Arc::clone(&seen),
    };
    let base_url = serve(Router::new().fallback(route).with_state(fake)).await;
    let (engine_drop, engine_drops) = dropping_listener();
    let (slack_drop, slack_drops) = dropping_listener();
    let door = match case.engine_at {
        At::Fake => base_url.clone(),
        At::Dead => dead_url(),
        At::Dropping => engine_drop,
    };
    let slack = match case.slack_at {
        At::Fake => format!("{base_url}/slack"),
        At::Dead => dead_url(),
        At::Dropping => slack_drop,
    };
    let sink = match case.engine_at {
        At::Fake => None,
        At::Dead | At::Dropping => Some(format!("{base_url}/events")),
    };
    let urls = Arc::new(Urls { door, sink, slack });

    let dir = work.join(case.name.replace([' ', '/'], "_"));
    let mut sides = Vec::new();
    for python_side in [true, false] {
        let world = dir.join(if python_side { "py" } else { "rs" });
        std::fs::create_dir_all(&world).unwrap();
        let world = world.canonicalize().unwrap();
        build_world(&world, &case);
        seen.lock().unwrap().clear();
        let before = (
            engine_drops.load(Ordering::SeqCst),
            slack_drops.load(Ordering::SeqCst),
        );
        let (c, w, u) = (case.clone(), world.clone(), Arc::clone(&urls));
        let out = tokio::task::spawn_blocking(move || run_side(python_side, &c, &w, &u))
            .await
            .unwrap();
        let drops = engine_drops.load(Ordering::SeqCst) - before.0
            + slack_drops.load(Ordering::SeqCst)
            - before.1;
        sides.push(Side {
            out,
            seen: seen.lock().unwrap().clone(),
            spool: std::fs::read(spool_path(&world, &case)).ok(),
            drops,
        });
    }
    let (py, rs) = (&sides[0], &sides[1]);

    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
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
    if stderr_lines(&py.out.stderr) != stderr_lines(&rs.out.stderr) {
        diffs.push(format!(
            "stderr\n  py: {:?}\n  rs: {:?}",
            py.out.stderr, rs.out.stderr
        ));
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
    if py.drops != rs.drops {
        diffs.push(format!(
            "connections dropped py={} rs={}",
            py.drops, rs.drops
        ));
    }
    let slack_calls = rs
        .seen
        .iter()
        .filter(|s| s.target.starts_with("/slack/"))
        .count()
        + if matches!(case.slack_at, At::Dropping) {
            rs.drops
        } else {
            0
        };
    if let Some(want) = case.expect
        && (rs.out.code, slack_calls) != want
    {
        diffs.push(format!(
            "expected (exit, slack requests) {want:?}, rust gave {:?}: Python and Rust agree on a result nobody expects",
            (rs.out.code, slack_calls)
        ));
    }
    Verdict {
        name: case.name.clone(),
        diffs,
        rust: (rs.out.code, slack_calls),
        stdout_len: rs.out.stdout.len(),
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
            println!(
                "PASS {:70} exit {} slack {} stdout {}B",
                v.name, v.rust.0, v.rust.1, v.stdout_len
            );
        } else {
            failures.push(format!("FAIL {}\n{}", v.name, v.diffs.join("\n")));
        }
    }
    let matched = verdicts.len() - failures.len();
    println!("PARITY {matched} of {} cases match", verdicts.len());
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn weekly_card_answers_like_weekly_card_py() {
    let mut cases = cases();
    // For iterating by hand only: WEEKLY_PARITY_ONLY=<part of a case name>.
    if let Ok(only) = std::env::var("WEEKLY_PARITY_ONLY") {
        cases.retain(|c| c.name.contains(&only));
        assert!(!cases.is_empty(), "no case name contains {only:?}");
    }
    let verdicts = run_all(cases).await;
    report(&verdicts);
}

/// The guard under every case: an address that is not on this machine is sent to the proxy the
/// harness names and goes nowhere else. Slack's address is pointed at a name that cannot resolve
/// (`.invalid`) and the proxy is a listener that hangs up, so each side must try the proxy (a
/// connection counted there), post nothing to the fake, and give up in seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_address_off_the_machine_goes_to_the_proxy_and_nowhere_else() {
    python_ready();
    let (proxy, proxied) = dropping_listener();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake {
        engine: Some(reply(ANSWER)),
        slack: (200, br#"{"ok": true, "ts": "1.2"}"#.to_vec()),
        events_get: (200, json!({"entries": []}).to_string().into_bytes()),
        events_post: 200,
        seen: Arc::clone(&seen),
    };
    let base_url = serve(Router::new().fallback(route).with_state(fake)).await;
    let urls = Arc::new(Urls {
        door: base_url.clone(),
        sink: None,
        slack: format!("{base_url}/slack"),
    });
    let case = Case {
        name: "off-the-machine".to_owned(),
        proxy,
        env: vec![(
            "BORING_SLACK_API_URL",
            "https://slack.invalid/api".to_owned(),
        )],
        expect: None,
        ..base()
    };
    let work = tempfile::tempdir().unwrap();
    let mut codes = Vec::new();
    for python_side in [true, false] {
        let world = work.path().join(if python_side { "py" } else { "rs" });
        std::fs::create_dir_all(&world).unwrap();
        build_world(&world, &case);
        seen.lock().unwrap().clear();
        let before = proxied.load(Ordering::SeqCst);
        let started = std::time::Instant::now();
        let (c, w, u) = (case.clone(), world.clone(), Arc::clone(&urls));
        let out = tokio::task::spawn_blocking(move || run_side(python_side, &c, &w, &u))
            .await
            .unwrap();
        let side = if python_side { "python" } else { "rust" };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{side}: a refused proxy must end the run in seconds, it took {:?}",
            started.elapsed()
        );
        assert!(
            proxied.load(Ordering::SeqCst) > before,
            "{side}: the off-machine address never reached the proxy, so it went somewhere else"
        );
        let slack_seen = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.target.starts_with("/slack/"))
            .count();
        assert_eq!(slack_seen, 0, "{side}: the fake Slack must see nothing");
        assert_ne!(out.code, 0, "{side}: stderr {}", out.stderr);
        codes.push(out.code);
    }
    assert_eq!(
        codes[0], codes[1],
        "exit codes python={} rust={}",
        codes[0], codes[1]
    );
}

/// The owner's real daily briefs, one window per day that has a brief, read in place (nothing is
/// written there) and posted to the fake only. `WEEKLY_PARITY_VAULT` names the vault directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "reads the owner's real vault: set WEEKLY_PARITY_VAULT=<vault dir>; run with --ignored"]
async fn real_vault_windows_match_weekly_card_py() {
    let vault = PathBuf::from(std::env::var("WEEKLY_PARITY_VAULT").unwrap_or_else(|_| {
        panic!(
            "WEEKLY_PARITY_VAULT must name a vault directory holding wiki/daily-brief-YYYY-MM-DD.md"
        )
    }));
    let mut dates: Vec<String> = std::fs::read_dir(vault.join("wiki"))
        .unwrap_or_else(|e| panic!("cannot read {}/wiki: {e}", vault.display()))
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let date = name.strip_prefix("daily-brief-")?.strip_suffix(".md")?;
            (date.len() == 10).then(|| date.to_owned())
        })
        .collect();
    dates.sort();
    assert!(
        !dates.is_empty(),
        "no daily-brief-*.md under {}/wiki",
        vault.display()
    );
    let cases: Vec<Case> = dates
        .iter()
        .map(|date| Case {
            name: format!("real vault, now = {date}T09:00+09:00"),
            days: Days::Real(vault.clone()),
            now: format!("{date}T09:00:00+09:00"),
            expect: None,
            ..base()
        })
        .collect();
    let verdicts = run_all(cases).await;
    let matched = verdicts.iter().filter(|v| v.diffs.is_empty()).count();
    println!("REAL-VAULT {matched} of {} windows match", verdicts.len());
    report(&verdicts);
}
