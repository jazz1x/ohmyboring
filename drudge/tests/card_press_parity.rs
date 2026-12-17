//! `drudge card press <file>` against the real hermes plugin `boring-card` (`_handler` and
//! `_view_handler`, driven by `tests/fixtures/card_press_parity/driver.py` with a scripted
//! `ctx.llm`) — same door, same Slack, same vault, same clock.
//!
//! Every scene builds one world (the card the press is on, what the door's `/events` answers) and
//! starts one fake that is both the door and Slack (`/slack/<method>`, which both sides reach
//! through `BORING_SLACK_API_URL`). The plugin and `card press` each run against a fresh copy of
//! it. Compared: every request the fake saw (method, target, `Authorization`, body bytes, in
//! order), the rows each side appended to the event spool, and for a delegate press the prompt the
//! model was asked. `card_press_failed` rows are Rust's own (the plugin has no process to leave a
//! row behind from) and are set aside before the comparison, then checked on their own.
//!
//! The scenes are `agents/hermes/plugins/boring-card/test_boring_card.py`'s, grouped as it groups
//! them, plus the ways the door, Slack, a row or a model can go wrong that its mocks do not reach.
//! No scene talks to a real Slack, door or model: both sides are pointed at the fake, what is not
//! loopback goes to a proxy nobody listens on, and Python's sockets are shut to anything but
//! loopback by the shim in `tests/fixtures/card_press_parity`.
//!
//! The 62 tests of `test_boring_card.py`, by what became of each (S = a scene here, R = a Rust-only
//! test below, H = `tests/hermes_card_hook.rs`, — = no Rust counterpart, with the reason). The
//! numbers in parentheses are rough group sizes (a test can sit in two groups), not a partition;
//! the list of tests with no counterpart at the end is exact:
//! - import path langchain-free, register without BORING_HOME, plugin reads the card root,
//!   (3 tests) —: there is no registration and no Python import path; the hook is the entry.
//! - register without owner id, register hands the handler the `card:` ids, handler acks first
//!   (3): H (owner id, `card:` filter, hand-off time; the ack is the patch's and precedes the hook).
//! - old card refused, not-owner/rejected press, raising effect stops the fold, engine down,
//!   failed effect shows its reason, failed chat.update, merge answered non-done, accepted merge
//!   stays in progress, bare press reads its row, old-value press, unreadable row (11): S.
//! - advice do, review do/defer, every lane shows progress first, delegate (agree, flips, model
//!   dies, malformed, unreadable note, grouped fan-out, comments in the prompt, 모르겠음 signal,
//!   comments unreadable, 모르겠음 unreadable) (16): S, with the model scripted; the Ollama wire
//!   itself (no ctx.llm exists in Rust): R.
//! - delegate without a seat (1): R (Ollama unreachable) — Python's early return has no twin.
//! - racing second press, claim kept/released (3): R (really concurrent processes, retry).
//! - row the door settled mid-press, already judged row, comment/unclear open, modal fails, submit
//!   (empty, other user, repair row, old card, unreadable row), unclear (review, repair, unreadable,
//!   other user), comment/unclear the door cannot store (19): S.
//! - more: one message, records and handover, each lane, rows unreadable, Slack refuses, other user
//!   or old card (7): S; second press on a lane sends nothing (1): R.
//! - NOT covered, with the reason (the remaining 7): a press on a carousel card button (the fixture
//!   card has no carousel block), the same failure twice keeps the row, a retry leaves no old
//!   failure line (the row text of a second press), page-row buttons work as on the first card,
//!   an advice page row is judged against the page's own session, a page that still overflows
//!   carries its own more button, a page the card left unopened leaves nothing seen (all four need
//!   a second, larger card fixture and a page that was itself pressed).
//!
//! Python is `$CARD_PRESS_PARITY_PYTHON`, else the checkout's `.venv/bin/python`, else `python3`;
//! it needs the repo's dependencies. A python that cannot start is a red test, never a skip.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::struct_excessive_bools,
    clippy::type_complexity,
    clippy::vec_init_then_push,
    clippy::needless_pass_by_value
)]

use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// 1790000060: a minute after the card (`ts` 1790000000) was posted.
const NOW: &str = "2026-09-21T14:14:20+00:00";
const NO_ONE: &str = "http://127.0.0.1:9";
const REAL_PORTS: [u16; 3] = [7700, 7710, 11434];
const TOKEN: &str = "xoxb-parity-fake-token-0000";
const OWNER: &str = "U_PARITY_OWNER";
const OTHER: &str = "U_PARITY_OTHER";
const CHANNEL: &str = "C0PARITYFAKE";
const PAGE_TS: &str = "1790000100.000200";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/card_press_parity")
}

fn python() -> String {
    if let Ok(p) = std::env::var("CARD_PRESS_PARITY_PYTHON") {
        return p;
    }
    let venv = root().join(".venv/bin/python");
    if venv.exists() {
        return venv.to_string_lossy().into_owned();
    }
    "python3".to_owned()
}

fn py_env(cmd: &mut Command) -> &mut Command {
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONPATH", fixtures())
        .env("BORING_CARD_ROOT", root())
}

// ───────────────────────── the world ─────────────────────────

/// What the fake answers.
#[derive(Clone)]
enum Resp {
    Json(u16, Value),
    Abort,
}

#[derive(Clone)]
struct Card {
    ts: String,
    plain: Value,
    more: Value,
}

fn load_cards() -> Card {
    let out = py_env(&mut Command::new(python()))
        .arg(fixtures().join("driver.py"))
        .arg("dump")
        .output()
        .expect("cannot start python");
    assert!(
        out.status.success(),
        "python cannot build the cards: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    Card {
        ts: v["card_ts"].as_str().unwrap().to_owned(),
        plain: v["plain"].clone(),
        more: v["more"].clone(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Which {
    Plain,
    More,
}

#[derive(Clone)]
struct Scene {
    name: &'static str,
    group: &'static str,
    event: &'static str,
    payload: Value,
    which: Which,
    /// (method, path, answer) — first match wins, before the defaults.
    over: Vec<(&'static str, &'static str, Resp)>,
    /// `card_row` cannot be read.
    rows_dead: bool,
    /// Other events the door holds: (name, entries).
    events: Vec<(&'static str, Vec<Value>)>,
    /// `$PRESS_PARITY_MODEL` / `--model`: `reply:..`, `error:..` or none (no ctx.llm).
    model: Option<String>,
    /// Write the vault note the delegate press reads.
    note: bool,
    /// The press's text must show up in the requests (so a scene that stopped exercising anything
    /// is red), and `None` for a scene that must make no request at all.
    shows: Option<&'static str>,
    /// Rust leaves one `card_press_failed` row (and the plugin has no such row).
    failed_row: bool,
    /// The Rust reason differs on purpose, so the spool rows are not compared.
    deliberate: bool,
    /// The press is on a card this old, seconds before the pinned clock.
    age: Option<u64>,
    /// A fake Ollama on the same fake: (status, body, delay in ms) for `/api/chat`. Rust side only.
    ollama: Option<(u16, Value, u64)>,
    /// Events whose read the door refuses.
    events_dead: Vec<&'static str>,
    /// More presses started at the same moment as this one, in the same world (Rust side only).
    also: Vec<Value>,
    /// `CARD_DELEGATE_TIMEOUT` for the Rust side.
    timeout: Option<&'static str>,
    /// The Rust side's `OLLAMA_HOST` points nowhere that listens.
    ollama_dead: bool,
}

fn block_action(
    card: &Card,
    which: Which,
    action: &str,
    value: Option<Value>,
    user: &str,
) -> Value {
    let blocks = if which == Which::Plain {
        &card.plain
    } else {
        &card.more
    };
    let mut p = json!({
        "action_id": action,
        "block_id": "b",
        "user_id": user,
        "team_id": "T1",
        "channel_id": CHANNEL,
        "message_ts": card.ts,
        "trigger_id": "trig.1",
        "message_blocks": blocks["blocks"],
    });
    if let Some(v) = value {
        p["value"] = Value::String(v.to_string());
    }
    p
}

fn proposed(session: &str, note: &str, kind: &str) -> Value {
    json!({"id": 1, "observed_at": "2026-09-21T13:00:00+00:00",
        "attributes": {"session_id": session, "note": note, "kind": kind,
            "reason": "노트를 읽고 배포 절차를 바꿨다."}})
}

fn comment(id: i64, at: &str, text: &str) -> Value {
    json!({"id": id, "observed_at": at, "attributes": {"judge": "owner", "lane": "review",
        "note": "/vault/wiki/wiki-0700.md", "text": text}})
}

fn scenes(card: &Card) -> Vec<Scene> {
    let base = |name, group, event, payload, which| Scene {
        name,
        group,
        event,
        payload,
        which,
        over: Vec::new(),
        rows_dead: false,
        events: Vec::new(),
        model: None,
        note: false,
        shows: Some("card:"),
        failed_row: false,
        deliberate: false,
        age: None,
        ollama: None,
        also: Vec::new(),
        events_dead: Vec::new(),
        timeout: None,
        ollama_dead: false,
    };
    let press =
        |action: &str, value: Option<Value>| block_action(card, Which::Plain, action, value, OWNER);
    let by = |name, group, action: &str, value: Option<Value>, shows| {
        let mut s = base(
            name,
            group,
            "block_action",
            press(action, value),
            Which::Plain,
        );
        s.shows = Some(shows);
        s
    };
    let advice = Some(json!({"lane": "advice", "note": "wiki-0576"}));
    let advice2 = Some(json!({"lane": "advice", "note": "wiki-0900"}));
    let review =
        json!({"lane": "review", "session": "sess-agent-1", "note": "wiki-0700", "kind": "used"});
    let repair = Some(json!({"lane": "repair", "subject": "foodspring-front"}));
    let mut v: Vec<Scene> = Vec::new();

    // 보통 누름 — the repair and review rows are bare (read from card_row), advice rows carry the value
    v.push(by(
        "advice do",
        "ordinary",
        "card:1:do",
        advice.clone(),
        "card:1:status",
    ));
    v.push(by(
        "advice defer",
        "ordinary",
        "card:1:defer",
        advice.clone(),
        "card:1:status",
    ));
    v.push(by(
        "advice drop",
        "ordinary",
        "card:2:drop",
        advice2,
        "card:2:status",
    ));
    v.push(by(
        "review do, bare",
        "ordinary",
        "card:3:do",
        None,
        "chat.update",
    ));
    v.push(by(
        "review defer, bare",
        "ordinary",
        "card:3:defer",
        None,
        "card:3:status",
    ));
    v.push(by(
        "review drop, bare",
        "ordinary",
        "card:3:drop",
        None,
        "chat.update",
    ));
    v.push(by(
        "review do, old value",
        "ordinary",
        "card:3:do",
        Some(review.clone()),
        "chat.update",
    ));
    v.push(by(
        "repair do, old value",
        "ordinary",
        "card:0:do",
        repair.clone(),
        "card:0:status",
    ));
    v.push(by(
        "repair do, bare",
        "ordinary",
        "card:0:do",
        None,
        "card:0:status",
    ));
    v.push(by(
        "repair defer, bare",
        "ordinary",
        "card:0:defer",
        None,
        "card:0:status",
    ));
    let mut s = by(
        "repair merge answered 500 with counts",
        "ordinary",
        "card:0:do",
        None,
        "card:0:status",
    );
    s.over.push((
        "POST",
        "/repairs/split-subjects",
        Resp::Json(
            500,
            json!({"deleted_rows": 2, "reread_notes": 1, "sync": {"error": "reread failed"}}),
        ),
    ));
    v.push(s);
    let mut s = by(
        "repair merge answered 500 with no counts",
        "ordinary",
        "card:0:do",
        None,
        "card:0:status",
    );
    s.over.push((
        "POST",
        "/repairs/split-subjects",
        Resp::Json(500, json!({"error": "busy"})),
    ));
    v.push(s);
    let mut s = by(
        "repair merge door closes the socket",
        "ordinary",
        "card:0:do",
        None,
        "card:0:status",
    );
    s.deliberate = true;
    s.over
        .push(("POST", "/repairs/split-subjects", Resp::Abort));
    v.push(s);

    // 실패 — effect, card edit, card read
    let mut s = by(
        "engine refuses the consumption",
        "failure",
        "card:3:do",
        None,
        "✕ 실패",
    );
    s.over.push((
        "POST",
        "/consumption",
        Resp::Json(500, json!({"detail": "down"})),
    ));
    s.failed_row = true;
    v.push(s);
    let mut s = by(
        "chat.update refused",
        "failure",
        "card:1:do",
        advice.clone(),
        "card:1:status",
    );
    s.over.push((
        "POST",
        "/slack/chat.update",
        Resp::Json(200, json!({"ok": false, "error": "boom"})),
    ));
    v.push(s);
    let mut s = by(
        "history unreadable, the click's card stands in",
        "failure",
        "card:1:do",
        advice.clone(),
        "card:1:status",
    );
    s.over.push((
        "GET",
        "/slack/conversations.history",
        Resp::Json(200, json!({"ok": false, "error": "ratelimited"})),
    ));
    v.push(s);
    let mut s = by(
        "card_row unreadable",
        "failure",
        "card:3:do",
        None,
        "✕ 실패",
    );
    s.rows_dead = true;
    s.failed_row = true;
    v.push(s);

    // 거절 — nothing is asked of anyone
    let mut s = base(
        "not the owner",
        "refused",
        "block_action",
        block_action(card, Which::Plain, "card:1:do", advice.clone(), OTHER),
        Which::Plain,
    );
    s.shows = None;
    v.push(s);
    let mut s = by(
        "a lane with no such choice",
        "refused",
        "card:1:agree",
        advice.clone(),
        "",
    );
    s.shows = None;
    v.push(s);
    let mut s = by(
        "a card older than the answerable hours",
        "refused",
        "card:1:do",
        advice.clone(),
        "",
    );
    s.shows = None;
    s.age = Some(24 * 3600 + 60);
    v.push(s);
    let mut s = by("not a card action", "refused", "other:1:do", None, "");
    s.shows = None;
    v.push(s);

    // 모르겠음 · 💬 — on the rows card_row holds (0 repair, 3 review)
    v.push(by(
        "unclear on a review row",
        "unclear and comment",
        "card:3:unclear",
        None,
        "받았어요",
    ));
    v.push(by(
        "unclear on a repair row",
        "unclear and comment",
        "card:0:unclear",
        None,
        "받았어요",
    ));
    let mut s = by(
        "unclear on a row that cannot be read",
        "unclear and comment",
        "card:3:unclear",
        None,
        "✕ 실패",
    );
    s.rows_dead = true;
    s.failed_row = true;
    v.push(s);
    let mut s = base(
        "unclear by someone else",
        "unclear and comment",
        "block_action",
        block_action(card, Which::Plain, "card:3:unclear", None, OTHER),
        Which::Plain,
    );
    s.shows = None;
    v.push(s);
    let mut s = by(
        "comment opens the modal",
        "unclear and comment",
        "card:3:comment",
        None,
        "card:comment",
    );
    s.shows = Some("views.open");
    v.push(s);
    let mut s = by(
        "modal will not open",
        "unclear and comment",
        "card:3:comment",
        None,
        "✕ 실패",
    );
    s.over.push((
        "POST",
        "/slack/views.open",
        Resp::Json(200, json!({"ok": false, "error": "expired_trigger_id"})),
    ));
    s.failed_row = true;
    v.push(s);
    let meta = json!({"card_ts": card.ts, "channel": CHANNEL, "idx": 3}).to_string();
    let submit = |text: &str, user: &str, meta: &str| {
        json!({
            "callback_id": "card:comment", "user_id": user, "team_id": "T1", "view_id": "V1",
            "private_metadata": meta, "values": {"comment": {"text": text}},
        })
    };
    for (name, text, user, shows) in [
        (
            "comment submitted",
            "이 줄은 이미 했다",
            OWNER,
            Some("받았어요"),
        ),
        ("comment empty", "   ", OWNER, None),
        ("comment by someone else", "x", OTHER, None),
    ] {
        let mut s = base(
            name,
            "unclear and comment",
            "view_submission",
            submit(text, user, &meta),
            Which::Plain,
        );
        s.shows = shows;
        v.push(s);
    }
    let mut s = base(
        "comment on a row that cannot be read",
        "unclear and comment",
        "view_submission",
        submit("글", OWNER, &meta),
        Which::Plain,
    );
    s.rows_dead = true;
    s.shows = Some("✕ 실패");
    s.failed_row = true;
    v.push(s);

    // 더보기
    for (name, lane) in [
        ("more repair", "repair"),
        ("more advice", "advice"),
        ("more review", "review"),
        ("more samples", "sample"),
    ] {
        let mut s = base(
            name,
            "more",
            "block_action",
            block_action(card, Which::More, &format!("card:more:{lane}"), None, OWNER),
            Which::More,
        );
        s.shows = Some("chat.postMessage");
        v.push(s);
    }
    let mut s = base(
        "more, page refused by Slack",
        "more",
        "block_action",
        block_action(card, Which::More, "card:more:advice", None, OWNER),
        Which::More,
    );
    s.over.push((
        "POST",
        "/slack/chat.postMessage",
        Resp::Json(200, json!({"ok": false, "error": "channel_not_found"})),
    ));
    s.shows = Some("✕");
    s.failed_row = true;
    s.deliberate = true; // the row names slack_sdk's own error text, with the fake's port in it
    v.push(s);
    let mut s = base(
        "more, rows cannot be read",
        "more",
        "block_action",
        block_action(card, Which::More, "card:more:advice", None, OWNER),
        Which::More,
    );
    s.rows_dead = true;
    s.shows = Some("✕");
    s.failed_row = true;
    v.push(s);
    let mut s = base(
        "more by someone else",
        "more",
        "block_action",
        block_action(card, Which::More, "card:more:advice", None, OTHER),
        Which::More,
    );
    s.shows = None;
    v.push(s);

    // 맡길게요
    let delegate = |name, model: Option<&str>, note: bool, shows: &'static str| {
        let mut s = by(name, "delegate", "card:3:delegate", None, shows);
        s.model = model.map(str::to_owned);
        s.note = note;
        s.events = vec![
            (
                "verdict_proposed",
                vec![proposed("sess-agent-1", "/vault/wiki/wiki-0700.md", "used")],
            ),
            (
                "card_comment",
                vec![comment(7, "2026-09-21T13:30:00+00:00", "이 노트는 낡았다")],
            ),
        ];
        s
    };
    v.push(delegate(
        "delegate, model agrees",
        Some("reply:{\"verdict\": \"right\", \"reason\": \"맞다\"}"),
        true,
        "card:3:status",
    ));
    v.push(delegate(
        "delegate, model flips the kind",
        Some("reply:```json\n{\"verdict\": \"wrong\", \"reason\": \"틀리다\"}\n```"),
        true,
        "card:3:status",
    ));
    let mut s = delegate(
        "delegate, model call dies",
        Some("error:timeout  after 120s"),
        true,
        "✕ 실패",
    );
    s.failed_row = true;
    v.push(s);
    let mut s = delegate(
        "delegate, malformed answer",
        Some("reply:not json"),
        true,
        "✕ 실패",
    );
    s.failed_row = true;
    v.push(s);
    let mut s = delegate(
        "delegate, note missing from the vault",
        Some("reply:{}"),
        false,
        "✕ 실패",
    );
    s.failed_row = true;
    v.push(s);

    // the plugin tests the first sweep left out
    let reply_ok = "reply:{\"verdict\": \"right\", \"reason\": \"맞다\"}";
    let grouped = json!({"lane": "review", "session": "sess-agent-1",
        "sessions": ["sess-agent-1", "sess-agent-2"], "note": "wiki-0700", "kind": "used"});
    let mut s = by(
        "delegate, grouped sessions, one model call",
        "delegate",
        "card:3:delegate",
        Some(grouped),
        "card:3:status",
    );
    s.model = Some(reply_ok.to_owned());
    s.note = true;
    s.events = vec![(
        "verdict_proposed",
        vec![
            proposed("sess-agent-1", "/vault/wiki/wiki-0700.md", "used"),
            proposed("sess-agent-2", "/vault/wiki/wiki-0700.md", "used"),
        ],
    )];
    v.push(s);
    let mut s = delegate(
        "delegate, owner pressed 모르겠음 on the note",
        Some(reply_ok),
        true,
        "card:3:status",
    );
    s.events.push((
        "card_unclear",
        vec![json!({"id": 3, "observed_at": "2026-09-21T13:40:00+00:00",
            "attributes": {"judge": "owner", "lane": "review", "note": "/vault/wiki/wiki-0700.md"}})],
    ));
    v.push(s);
    for dead in ["card_comment", "card_unclear"] {
        let mut s = delegate(
            "delegate, an owner read fails",
            Some(reply_ok),
            true,
            "✕ 실패",
        );
        s.name = if dead == "card_comment" {
            "delegate, comments unreadable"
        } else {
            "delegate, 모르겠음 record unreadable"
        };
        s.events_dead = vec![dead];
        s.failed_row = true;
        s.deliberate = true; // the reason carries the fake's port, which differs per side
        v.push(s);
    }
    // a row already judged: its buttons are gone from the card the click carries
    let mut judged = block_action(card, Which::Plain, "card:3:do", None, OWNER);
    if let Some(blocks) = judged["message_blocks"].as_array_mut() {
        blocks.retain(|b| !b.to_string().contains("card:3:"));
    }
    let mut s = base(
        "a row that is already judged",
        "refused",
        "block_action",
        judged,
        Which::Plain,
    );
    s.shows = Some("card_row"); // the row is read, then the press is refused: nothing else is asked
    v.push(s);
    // the door settled another row while the owner clicked: Slack's card is not the click's
    let mut settled = card.plain["blocks"].clone();
    if let Some(blocks) = settled.as_array_mut() {
        blocks.retain(|b| !b.to_string().contains("card:0:"));
    }
    let mut s = by(
        "a row the door settled mid-press is kept",
        "ordinary",
        "card:3:do",
        None,
        "chat.update",
    );
    s.over.push((
        "GET",
        "/slack/conversations.history",
        Resp::Json(
            200,
            json!({"ok": true, "messages": [{"ts": card.ts, "blocks": settled}]}),
        ),
    ));
    v.push(s);
    v.push(by(
        "comment on a repair row",
        "unclear and comment",
        "card:0:comment",
        None,
        "card:comment",
    ));
    let meta0 = json!({"card_ts": card.ts, "channel": CHANNEL, "idx": 0}).to_string();
    v.push(base(
        "comment submitted on a repair row",
        "unclear and comment",
        "view_submission",
        submit("이름이 맞다", OWNER, &meta0),
        Which::Plain,
    ));
    let mut s = base(
        "a comment the door cannot store",
        "unclear and comment",
        "view_submission",
        submit("글", OWNER, &meta),
        Which::Plain,
    );
    s.over.push((
        "POST",
        "/events",
        Resp::Json(500, json!({"detail": "down"})),
    ));
    // the event writer swallows a dead door (one `[event-log]` line) in the plugin and here alike,
    // so a press shows 받았어요 — the plugin test that has the writer raise cannot happen for real
    s.shows = Some("받았어요");
    v.push(s);
    let mut s = by(
        "a 모르겠음 the door cannot store",
        "unclear and comment",
        "card:3:unclear",
        None,
        "받았어요",
    );
    s.over.push((
        "POST",
        "/events",
        Resp::Json(500, json!({"detail": "down"})),
    ));
    v.push(s);
    let mut s = base(
        "a comment on a card past its hours",
        "refused",
        "view_submission",
        submit("글", OWNER, &meta),
        Which::Plain,
    );
    s.age = Some(24 * 3600 + 60);
    s.shows = None;
    v.push(s);
    let mut s = base(
        "more on a card past its hours",
        "refused",
        "block_action",
        block_action(card, Which::More, "card:more:advice", None, OWNER),
        Which::More,
    );
    s.age = Some(24 * 3600 + 60);
    s.shows = None;
    v.push(s);
    v
}

// ───────────────────────── the fake ─────────────────────────

struct Seen {
    method: String,
    target: String,
    authorization: Option<String>,
    body: Vec<u8>,
}

struct World {
    scene: Scene,
    card: Card,
    current: Mutex<Option<Value>>,
    seen: Mutex<Vec<Seen>>,
}

impl World {
    fn respond(&self, method: &str, target: &str, body: &[u8]) -> Resp {
        let path = target.split('?').next().unwrap_or("");
        for (m, p, r) in &self.scene.over {
            if *m == method && *p == path {
                return r.clone();
            }
        }
        let json_body: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        match (method, path) {
            ("GET", "/events") => {
                let name = query(target, "event");
                if (name == "card_row" && self.scene.rows_dead)
                    || self.scene.events_dead.contains(&name.as_str())
                {
                    return Resp::Json(500, json!({"detail": "down"}));
                }
                let cards = if self.scene.which == Which::Plain {
                    &self.card.plain
                } else {
                    &self.card.more
                };
                let entries = if name == "card_row" {
                    cards["rows"].clone()
                } else {
                    self.scene
                        .events
                        .iter()
                        .find(|(n, _)| *n == name)
                        .map_or_else(|| json!([]), |(_, e)| Value::Array(e.clone()))
                };
                Resp::Json(200, json!({"entries": entries}))
            }
            ("POST", "/events" | "/handover" | "/consumption") => Resp::Json(200, json!({})),
            ("POST", "/api/chat") => self.scene.ollama.as_ref().map_or_else(
                || Resp::Json(404, json!({})),
                |(status, body, _)| Resp::Json(*status, body.clone()),
            ),
            ("POST", "/repairs/split-subjects") => Resp::Json(
                200,
                json!({"deleted_rows": 3, "reread_notes": 2, "owner_held": []}),
            ),
            ("POST", "/slack/chat.update") => {
                *self.current.lock().unwrap() = Some(json_body["blocks"].clone());
                Resp::Json(200, json!({"ok": true}))
            }
            ("GET", "/slack/conversations.history") => {
                let blocks = self.current.lock().unwrap().clone().unwrap_or_else(|| {
                    let cards = if self.scene.which == Which::Plain {
                        &self.card.plain
                    } else {
                        &self.card.more
                    };
                    cards["blocks"].clone()
                });
                Resp::Json(
                    200,
                    json!({"ok": true, "messages": [{"ts": query(target, "latest"), "blocks": blocks}]}),
                )
            }
            ("POST", "/slack/chat.postMessage") => {
                Resp::Json(200, json!({"ok": true, "channel": CHANNEL, "ts": PAGE_TS}))
            }
            ("POST", "/slack/views.open") => Resp::Json(200, json!({"ok": true})),
            _ => Resp::Json(404, json!({})),
        }
    }
}

fn query(target: &str, key: &str) -> String {
    let q = target.split_once('?').map_or("", |(_, q)| q);
    q.split('&')
        .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
        .unwrap_or("")
        .to_owned()
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn conn(mut stream: TcpStream, world: &Arc<World>) {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let head_end = loop {
            if let Some(i) = find(&buf, b"\r\n\r\n") {
                break i;
            }
            let mut chunk = [0u8; 8192];
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or("").split(' ');
        let method = first.next().unwrap_or("").to_owned();
        let target = first.next().unwrap_or("").to_owned();
        let (mut length, mut authorization, mut close) = (0usize, None, false);
        for line in lines {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            match k.as_str() {
                "content-length" => length = v.parse().unwrap_or(0),
                "authorization" => authorization = Some(v.to_owned()),
                "connection" => close = v.eq_ignore_ascii_case("close"),
                _ => {}
            }
        }
        let start = head_end + 4;
        while buf.len() < start + length {
            let mut chunk = [0u8; 8192];
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let body = buf[start..start + length].to_vec();
        buf.drain(..start + length);
        world.seen.lock().unwrap().push(Seen {
            method: method.clone(),
            target: target.clone(),
            authorization,
            body: body.clone(),
        });
        if target == "/api/chat"
            && let Some((_, _, delay)) = &world.scene.ollama
        {
            std::thread::sleep(std::time::Duration::from_millis(*delay));
        }
        let (status, bytes) = match world.respond(&method, &target, &body) {
            Resp::Abort => return,
            Resp::Json(s, v) => (s, v.to_string().into_bytes()),
        };
        let reason = match status {
            200 => "OK",
            404 => "Not Found",
            _ => "Internal Server Error",
        };
        let mut out = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            bytes.len()
        )
        .into_bytes();
        out.extend_from_slice(&bytes);
        if stream.write_all(&out).is_err() || close {
            return;
        }
    }
}

fn serve(world: Arc<World>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(
        !REAL_PORTS.contains(&addr.port()),
        "a fake landed on a real port"
    );
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let world = Arc::clone(&world);
            std::thread::spawn(move || conn(stream, &world));
        }
    });
    format!("http://{addr}")
}

// ───────────────────────── running a side ─────────────────────────

struct Side {
    code: i32,
    stderr: String,
    seen: Vec<(String, String, Option<String>, String)>,
    prompt: Option<String>,
}

fn run_side(python_side: bool, scene: &Scene, card: &Card, dir: &Path) -> Side {
    let world = Arc::new(World {
        scene: scene.clone(),
        card: card.clone(),
        current: Mutex::new(None),
        seen: Mutex::new(Vec::new()),
    });
    let base = serve(Arc::clone(&world));
    std::fs::create_dir_all(dir).unwrap();
    let vault = dir.join("vault");
    std::fs::create_dir_all(vault.join("wiki")).unwrap();
    if scene.note {
        std::fs::write(
            vault.join("wiki/wiki-0700.md"),
            "---\ntitle: '배포 점검표'\n---\n배포 전에 점검표를 훑는다\n",
        )
        .unwrap();
    }
    let config = dir.join("boring.json");
    std::fs::write(&config, br#"{"note_lang": "ko"}"#).unwrap();
    let spool = dir.join("events.ndjson");
    let prompt = dir.join("prompt.txt");
    let event_file = dir.join("event.json");
    std::fs::write(
        &event_file,
        json!({"event_type": scene.event, "payload": scene.payload}).to_string(),
    )
    .unwrap();
    let now = scene
        .age
        .map_or_else(|| NOW.to_owned(), |age| chrono_epoch(1_790_000_060 + age));
    let mut cmd = if python_side {
        let mut c = Command::new(python());
        py_env(&mut c)
            .arg(fixtures().join("driver.py"))
            .arg("press")
            .arg(&event_file)
            .env("PRESS_PARITY_NOW", &now);
        if let Some(m) = &scene.model {
            c.env("PRESS_PARITY_MODEL", m);
        }
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        // slack_sdk's async client reads the proxy variables and ignores NO_PROXY, so Python is
        // kept on this machine by the shim's socket guard instead; reqwest honours NO_PROXY
        c.env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HTTP_PROXY", NO_ONE)
            .env("HTTPS_PROXY", NO_ONE)
            .env("http_proxy", NO_ONE)
            .env("https_proxy", NO_ONE)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env("BORING_PRESS_STATE_DIR", dir.join("press-state"))
            .args(["card", "press"])
            .arg(&event_file)
            .args(["--now", &now]);
        if let Some(m) = &scene.model {
            c.args(["--model", m]);
        }
        c.arg("--model-prompt-out").arg(&prompt);
        if let Some(t) = scene.timeout {
            c.env("CARD_DELEGATE_TIMEOUT", t);
        }
        c
    };
    cmd.env("HOME", dir)
        .env("BORING_EVENT_LOG", &spool)
        .env("BORING_VAULT_DIR", &vault)
        .env("BORING_CONFIG", &config)
        .env("BORING_SLACK_API_URL", format!("{base}/slack"))
        .env("BORING_DOOR_URL", &base)
        .env("SLACK_BOT_TOKEN", TOKEN)
        .env("SECRETARY_OWNER_ID", OWNER)
        .env(
            "OLLAMA_HOST",
            if scene.ollama.is_some() && !python_side && !scene.ollama_dead {
                base.trim_start_matches("http://").to_owned()
            } else {
                "127.0.0.1:9".to_owned()
            },
        )
        .env("PRESS_PARITY_PROMPT_OUT", &prompt)
        .current_dir(dir)
        .stdin(Stdio::null());
    // more presses started at the same moment against the same world (Rust side only)
    let mut cmds = vec![cmd];
    for (i, payload) in scene.also.iter().enumerate() {
        let file = dir.join(format!("event-also-{i}.json"));
        std::fs::write(
            &file,
            json!({"event_type": scene.event, "payload": payload}).to_string(),
        )
        .unwrap();
        let mut c = Command::new(cmds[0].get_program());
        c.env_clear();
        for (k, v) in cmds[0].get_envs() {
            if let Some(v) = v {
                c.env(k, v);
            }
        }
        for a in cmds[0].get_args() {
            if a == event_file.as_os_str() {
                c.arg(&file);
            } else {
                c.arg(a);
            }
        }
        c.current_dir(dir).stdin(Stdio::null());
        cmds.push(c);
    }
    let children: Vec<_> = cmds
        .iter_mut()
        .map(|c| {
            c.stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("cannot start a side")
        })
        .collect();
    let outs: Vec<_> = children
        .into_iter()
        .map(|c| c.wait_with_output().unwrap())
        .collect();
    let out = std::process::Output {
        status: outs
            .iter()
            .map(|o| o.status)
            .find(|s| !s.success())
            .unwrap_or(outs[0].status),
        stdout: outs.iter().flat_map(|o| o.stdout.clone()).collect(),
        stderr: outs.iter().flat_map(|o| o.stderr.clone()).collect(),
    };
    let seen = world
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s.method.clone(),
                s.target.clone(),
                s.authorization.clone(),
                String::from_utf8_lossy(&s.body).into_owned(),
            )
        })
        .collect();
    Side {
        code: out.status.code().unwrap_or(-1),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout),
        seen,
        prompt: std::fs::read_to_string(&prompt).ok(),
    }
}

/// An RFC 3339 instant from epoch seconds (UTC), without a date library.
fn chrono_epoch(secs: u64) -> String {
    let out = Command::new("date")
        .args(["-u", "-r", &secs.to_string(), "+%Y-%m-%dT%H:%M:%S+00:00"])
        .output()
        .expect("date");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn is_failed_row(body: &str) -> bool {
    body.contains("\"event\": \"card_press_failed\"")
}

fn judge(scene: &Scene, py: &Side, rs: &Side) -> Vec<String> {
    let mut bad = Vec::new();
    if rs.code != 0 {
        bad.push(format!("rust exit {} — {}", rs.code, rs.stderr.trim()));
    }
    let rs_seen: Vec<_> = rs
        .seen
        .iter()
        .filter(|s| !is_failed_row(&s.3))
        .cloned()
        .collect();
    let failed = rs.seen.len() - rs_seen.len();
    // a scene whose wording differs on purpose (the model seat's reason, an HTTP library's own
    // error text) is held to the same requests in the same order, bodies aside
    let same = |a: &(String, String, Option<String>, String),
                b: &(String, String, Option<String>, String)| {
        a == b || (scene.deliberate && a.0 == b.0 && a.1 == b.1 && a.2 == b.2)
    };
    if py.seen.len() != rs_seen.len() || !py.seen.iter().zip(&rs_seen).all(|(a, b)| same(a, b)) {
        let n = py.seen.len().max(rs_seen.len());
        for i in 0..n {
            let eq = match (py.seen.get(i), rs_seen.get(i)) {
                (Some(a), Some(b)) => same(a, b),
                (None, None) => true,
                _ => false,
            };
            if !eq {
                let (a, b) = (py.seen.get(i), rs_seen.get(i));
                let line = |r: Option<&(String, String, Option<String>, String)>| {
                    r.map_or_else(|| "none".to_owned(), |r| format!("{} {}", r.0, r.1))
                };
                let (ba, bb) = (
                    a.map_or("", |r| r.3.as_str()),
                    b.map_or("", |r| r.3.as_str()),
                );
                let at = ba
                    .chars()
                    .zip(bb.chars())
                    .take_while(|(x, y)| x == y)
                    .count();
                let ctx = |t: &str| {
                    t.chars()
                        .skip(at.saturating_sub(40))
                        .take(160)
                        .collect::<String>()
                };
                bad.push(format!(
                    "request {i} differs\n  python: {}\n  rust:   {}\n  first body difference at char {at}:\n    python: {}\n    rust:   {}",
                    line(a),
                    line(b),
                    ctx(ba),
                    ctx(bb)
                ));
                break;
            }
        }
        bad.push(format!(
            "requests: python {} rust {}",
            py.seen.len(),
            rs_seen.len()
        ));
        bad.push(format!(
            "python said: {}",
            py.stderr
                .trim()
                .lines()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .join(" | ")
        ));
    }
    if usize::from(scene.failed_row) != failed {
        bad.push(format!(
            "card_press_failed rows: want {} got {failed}",
            usize::from(scene.failed_row)
        ));
    }
    if py.prompt != rs.prompt {
        bad.push(format!(
            "prompt differs\n  python: {:?}\n  rust:   {:?}",
            py.prompt, rs.prompt
        ));
    }
    match scene.shows {
        None => {
            if !rs.seen.is_empty() {
                bad.push(format!("a silent scene made {} requests", rs.seen.len()));
            }
        }
        Some(text) => {
            let all: String = rs
                .seen
                .iter()
                .map(|(m, t, _, b)| format!("{m} {t} {b}"))
                .collect::<Vec<_>>()
                .join("\n");
            let all = all.replace("\\u", "\u{1}");
            let decoded = rs
                .seen
                .iter()
                .map(|(m, t, _, b)| {
                    let b: Value = serde_json::from_str(b).unwrap_or(Value::Null);
                    format!("{m} {t} {b}")
                })
                .collect::<Vec<_>>()
                .join("\n");
            if !all.contains(text) && !decoded.contains(text) {
                bad.push(format!("the scene never showed {text:?}"));
            }
        }
    }
    bad
}

#[test]
fn the_card_press_does_what_the_boring_card_plugin_does() {
    let card = load_cards();
    let all = scenes(&card);
    let work = std::env::temp_dir().join(format!("card-press-parity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let mut failures = Vec::new();
    let mut by_group: Vec<(&str, usize, usize)> = Vec::new();
    for (i, scene) in all.iter().enumerate() {
        let py = run_side(true, scene, &card, &work.join(format!("{i}-py")));
        let rs = run_side(false, scene, &card, &work.join(format!("{i}-rs")));
        let bad = judge(scene, &py, &rs);
        match by_group.iter_mut().find(|(g, _, _)| *g == scene.group) {
            Some(g) => {
                g.1 += 1;
                g.2 += usize::from(bad.is_empty());
            }
            None => by_group.push((scene.group, 1, usize::from(bad.is_empty()))),
        }
        if !bad.is_empty() {
            failures.push(format!(
                "[{}] {}\n  {}",
                scene.group,
                scene.name,
                bad.join("\n  ")
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&work);
    let table: Vec<String> = by_group
        .iter()
        .map(|(g, n, ok)| format!("{g}: {ok}/{n}"))
        .collect();
    let equal = all.len() - failures.len();
    assert!(
        failures.is_empty(),
        "{equal} of {} scenes equal ({})\n\n{}",
        all.len(),
        table.join(", "),
        failures.join("\n\n")
    );
    eprintln!(
        "{equal} of {} scenes equal ({})",
        all.len(),
        table.join(", ")
    );
}

/// Presses that really run at once. Four copies of one press: one set of effects. Two different
/// rows of one card: both marks are on the card at the end. (The plugin reads the card, awaits,
/// and writes it back inside one event loop, so a second row's press can slip in between and its
/// write is lost; a press here is a process, so the card is held by a lock for read-and-write.)
#[test]
fn presses_that_run_at_once_take_effect_once_and_keep_each_others_marks() {
    let card = load_cards();
    let all = scenes(&card);
    let find = |name: &str| all.iter().find(|s| s.name == name).unwrap().clone();
    let work = std::env::temp_dir().join(format!("card-press-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let count = |s: &Side, path: &str| {
        s.seen
            .iter()
            .filter(|r| r.1 == path && !is_failed_row(&r.3))
            .count()
    };

    let one = find("advice do");
    let single = run_side(false, &one, &card, &work.join("single"));
    for round in 0..6 {
        let mut many = one.clone();
        many.also = vec![one.payload.clone(); 3];
        let side = run_side(false, &many, &card, &work.join(format!("many-{round}")));
        assert_eq!(side.code, 0, "{}", side.stderr);
        for path in ["/events", "/consumption", "/handover"] {
            assert_eq!(
                count(&side, path),
                count(&single, path),
                "round {round}: {path} ran more than once for one press"
            );
        }
    }

    let first = find("repair do, bare");
    let second = find("review do, bare");
    for round in 0..8 {
        let mut both = first.clone();
        both.also = vec![second.payload.clone()];
        let side = run_side(false, &both, &card, &work.join(format!("rows-{round}")));
        assert_eq!(side.code, 0, "{}", side.stderr);
        let last = side
            .seen
            .iter()
            .rfind(|r| r.1 == "/slack/chat.update")
            .expect("no card was written");
        let blocks: Value = serde_json::from_str(&last.3).unwrap();
        let text = blocks.to_string();
        for action in ["card:0:do", "card:3:do"] {
            assert!(
                !text.contains(action),
                "round {round}: the last write of the card still offers {action} — the other press's mark was lost"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// A click that carries no card (`message_blocks` left out, or flagged `message_blocks_oversize`
/// over 256 KiB, or a hermes without the patch's field): the card is read with
/// `conversations.history` before anything is written, the modal opens first, and a card that
/// could not be read is never written over. The plugin refuses such a press outright; here it is
/// done, and what it writes is what the same press with its card in hand writes.
#[test]
fn a_click_without_its_card_reads_the_card_and_never_writes_over_one_it_could_not_read() {
    let card = load_cards();
    let all = scenes(&card);
    let find = |name: &str| all.iter().find(|s| s.name == name).unwrap().clone();
    let work = std::env::temp_dir().join(format!("card-press-blocks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let strip = |mut s: Scene, oversize: bool| {
        let p = s.payload.as_object_mut().unwrap();
        p.remove("message_blocks");
        if oversize {
            p.insert("message_blocks_oversize".to_owned(), json!(true));
        }
        s
    };
    let history_dead = |s: &mut Scene| {
        s.over.push((
            "GET",
            "/slack/conversations.history",
            Resp::Json(200, json!({"ok": false, "error": "ratelimited"})),
        ));
    };
    let updates = |s: &Side| -> Vec<String> {
        s.seen
            .iter()
            .filter(|r| r.1 == "/slack/chat.update")
            .map(|r| r.3.clone())
            .collect()
    };
    let posts = |s: &Side, path: &str| s.seen.iter().filter(|r| r.1 == path).count();
    let mut n = 0;
    let mut run = |s: &Scene| {
        n += 1;
        run_side(false, s, &card, &work.join(n.to_string()))
    };

    for name in ["review do, bare", "more advice", "more review"] {
        let normal = run(&find(name));
        for (what, oversize) in [("left out", false), ("oversize", true)] {
            let bare = run(&strip(find(name), oversize));
            assert_eq!(bare.code, 0, "{name} {what}: {}", bare.stderr);
            assert!(
                !updates(&normal).is_empty(),
                "{name}: the control wrote nothing"
            );
            assert_eq!(
                updates(&bare),
                updates(&normal),
                "{name} {what}: a different card was written"
            );
            for path in ["/consumption", "/events", "/slack/chat.postMessage"] {
                assert_eq!(
                    posts(&bare, path),
                    posts(&normal, path),
                    "{name} {what}: {path}"
                );
            }
            // history is read before the first write
            let first_read = bare
                .seen
                .iter()
                .position(|r| r.1.starts_with("/slack/conversations.history"));
            let first_write = bare.seen.iter().position(|r| r.1 == "/slack/chat.update");
            assert!(first_read.unwrap() < first_write.unwrap(), "{name} {what}");
        }
        // history that cannot be read: no write over an unread card
        let mut dead = strip(find(name), false);
        history_dead(&mut dead);
        let side = run(&dead);
        assert_eq!(side.code, 0, "{name}: {}", side.stderr);
        assert!(
            updates(&side).is_empty(),
            "{name}: the card was overwritten from nothing: {:?}",
            updates(&side)
        );
        if name == "review do, bare" {
            assert_eq!(
                posts(&side, "/consumption"),
                0,
                "a press on a card nobody could read took effect"
            );
        }
    }

    // the modal opens first, with or without the card
    let normal = run(&find("comment opens the modal"));
    let bare = run(&strip(find("comment opens the modal"), true));
    assert_eq!(
        bare.seen.first().map(|r| &r.1),
        Some(&"/slack/views.open".to_owned())
    );
    assert_eq!(bare.seen, normal.seen);
    let _ = std::fs::remove_dir_all(&work);
}

/// 맡길게요 asks hermes's main model (`gemma4:12b`, Ollama) through drudge's Ollama client: one
/// call, one user message, no temperature or context size (the plugin passes none), under
/// `CARD_DELEGATE_TIMEOUT`. Against a fake Ollama: a good reply, an unparseable one, an error
/// status, a call that outlives its ceiling, and an Ollama nobody listens on. Whatever the model
/// does, the judge stays `agent:delegated`, and a call that never answered leaves no edge and the
/// failure on the row.
#[test]
fn a_delegate_press_asks_the_one_ollama_model_and_fails_visibly_when_it_cannot_answer() {
    let card = load_cards();
    let all = scenes(&card);
    let mut base = all
        .iter()
        .find(|s| s.name == "delegate, model agrees")
        .unwrap()
        .clone();
    base.model = None;
    base.failed_row = false;
    let chat = |text: &str| json!({"model": "gemma4:12b", "message": {"role": "assistant", "content": text}, "done": true});
    let work = std::env::temp_dir().join(format!("card-press-ollama-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let verdict_rows = |s: &Side| -> Vec<Value> {
        s.seen
            .iter()
            .filter(|r| r.1 == "/events" && r.3.contains("\"verdict_reviewed\""))
            .map(|r| serde_json::from_str(&r.3).unwrap())
            .collect()
    };
    let consumed = |s: &Side| s.seen.iter().any(|r| r.1 == "/consumption");
    let shows_failure = |s: &Side| {
        s.seen
            .iter()
            .any(|r| r.1 == "/slack/chat.update" && r.3.contains("\\u2715 \\uc2e4\\ud328"))
    };

    // a good reply: the plugin's call, edge written, judge is the delegate
    let mut s = base.clone();
    s.ollama = Some((
        200,
        chat("{\"verdict\": \"right\", \"reason\": \"맞다\"}"),
        0,
    ));
    let ok = run_side(false, &s, &card, &work.join("ok"));
    let calls: Vec<&(String, String, Option<String>, String)> =
        ok.seen.iter().filter(|r| r.1 == "/api/chat").collect();
    assert_eq!(calls.len(), 1, "the model is asked exactly once");
    let body: Value = serde_json::from_str(&calls[0].3).unwrap();
    assert_eq!(body["model"], "gemma4:12b");
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(body["messages"][0]["role"], "user");
    assert!(
        body.get("options")
            .is_none_or(|o| o.get("temperature").is_none() && o.get("num_ctx").is_none()),
        "{body}"
    );
    let rows = verdict_rows(&ok);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["judge"], "agent:delegated");
    assert!(rows[0].get("error").is_none(), "{}", rows[0]);
    assert!(consumed(&ok));

    // the cases where the model did not give a judgment: no edge, the row says so, the judge stays
    let cases: [(
        &str,
        Option<(u16, Value, u64)>,
        Option<&'static str>,
        bool,
        &str,
    ); 4] = [
        (
            "unparseable",
            Some((200, chat("not json"), 0)),
            None,
            false,
            "모델 답이 JSON 이 아니다",
        ),
        (
            "error status",
            Some((500, json!({"error": "model crashed"}), 0)),
            None,
            false,
            "모델 호출 실패",
        ),
        (
            "timeout",
            Some((200, chat("{}"), 4000)),
            Some("1"),
            false,
            "timed out after 1.0s",
        ),
        (
            "unreachable",
            Some((200, chat("{}"), 0)),
            None,
            true,
            "모델 호출 실패",
        ),
    ];
    for (name, ollama, timeout, dead, want) in cases {
        let mut s = base.clone();
        s.ollama = ollama;
        s.timeout = timeout;
        s.ollama_dead = dead;
        let started = std::time::Instant::now();
        let side = run_side(false, &s, &card, &work.join(name.replace(' ', "-")));
        assert_eq!(side.code, 0, "{name}: {}", side.stderr);
        if name == "timeout" {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(4),
                "the press outwaited its ceiling"
            );
        }
        assert!(!consumed(&side), "{name}: an edge was written");
        let rows = verdict_rows(&side);
        assert_eq!(rows.len(), 1, "{name}");
        assert_eq!(rows[0]["judge"], "agent:delegated", "{name}");
        assert!(
            rows[0]["error"].as_str().unwrap_or("").contains(want),
            "{name}: {}",
            rows[0]
        );
        assert!(shows_failure(&side), "{name}: the row never said it failed");
        let failed = side.seen.iter().filter(|r| is_failed_row(&r.3)).count();
        assert_eq!(failed, 1, "{name}: card_press_failed rows");
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// The plugin held its claims in memory; a press is a process now, so a claim is a file. The same
/// press run twice in a row (the same state directory) takes its effects once; a press whose
/// effect failed gave its claim back, and can be pressed again.
#[test]
fn a_press_takes_its_effects_once_across_processes_and_a_failed_one_can_be_pressed_again() {
    let card = load_cards();
    let all = scenes(&card);
    let find = |name: &str| all.iter().find(|s| s.name == name).unwrap().clone();
    let work = std::env::temp_dir().join(format!("card-press-claims-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);

    let once = find("advice do");
    let first = run_side(false, &once, &card, &work.join("once"));
    let again = run_side(false, &once, &card, &work.join("once"));
    let effects = |s: &Side| {
        s.seen
            .iter()
            .filter(|r| r.1 == "/consumption" || r.1 == "/events")
            .count()
    };
    assert!(
        effects(&first) > 0,
        "the first press did nothing: {:?}",
        first.stderr
    );
    assert_eq!(effects(&again), 0, "the same press ran its effects twice");
    assert!(
        again.seen.is_empty(),
        "a taken press still asked someone: {:?}",
        again.seen
    );

    // a lane is continued once: the second [더보기] press posts nothing more
    let more = find("more advice");
    let sent = run_side(false, &more, &card, &work.join("more"));
    let again = run_side(false, &more, &card, &work.join("more"));
    assert_eq!(
        sent.seen
            .iter()
            .filter(|r| r.1 == "/slack/chat.postMessage")
            .count(),
        1
    );
    assert!(
        again.seen.iter().all(|r| r.1 != "/slack/chat.postMessage"),
        "a lane was continued twice: {:?}",
        again.seen
    );

    let mut failing = find("engine refuses the consumption");
    let failed = run_side(false, &failing, &card, &work.join("retry"));
    assert!(failed.seen.iter().any(|r| r.1 == "/consumption"));
    failing.over.clear();
    failing.failed_row = false;
    let retried = run_side(false, &failing, &card, &work.join("retry"));
    assert!(
        retried.seen.iter().any(|r| r.1 == "/consumption"),
        "a press whose effect failed could not be pressed again: {:?}",
        retried.seen
    );
    let _ = std::fs::remove_dir_all(&work);
}
