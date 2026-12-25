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
//! - the remaining 7 (a carousel card's button, the same failure twice, a retry over an old
//!   failure line, page-row buttons, an advice page row judged against the page's own session, a
//!   page that overflows again, a page whose rows are gone): S, in
//!   `pages_cards_and_token_lists_match_the_plugin`, on the larger cards the fixture's driver
//!   builds (`extra`: a big card, its pages, a carousel, a concept merge).
//!
//! Rust-only tests besides the scenes: a press that cannot start (claims folder, a setting that
//! does not parse, a card nobody can read) leaves its 사건 and marks the row where it can; a
//! malformed `card_comment` row is named and never printed; `BORING_OWNER_TOKEN` rides on the
//! owner's ordinary presses and not on 맡길게요; a failed 맡길게요 can be pressed again; copies of
//! one 더보기 or one 맡길게요 take effect once; a press waits on a card lock the test holds (and a
//! lock nobody lets go ends in `card_press_failed` stage `card_lock`, the 모르겠음 and mark paths
//! wait too); every press ends with one closing record (`card_press_done`, or `card_press_failed`
//! with its stage: `redraw`, `card_lock`, `panic`, `state_dir`, `killed` for a press an earlier one
//! found dead); a state folder that is relative, `/` or home is refused; tidy removes only
//! the press's own names, never through a symlink, never for a stranger's press; a refused redraw
//! is retried and a second press settles the row without repeating the effect; a dead press's row
//! left at 「진행 중」 is given back by the next press; `CARD_DELEGATE_TIMEOUT=inf` and a full disk
//! do not panic or run an effect twice. The one scene that differs on purpose from the plugin
//! besides the earlier ones: a merge answered 200 without counts shows 「합침 응답 없음」.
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
    extra: Value,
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
        extra: v["extra"].clone(),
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
    /// The cards the fake serves (the press's own `card_row` rows and `conversations.history`),
    /// where the scene is not on the fixture's plain or more card.
    cards: Option<Value>,
    /// `SLACK_BOT_TOKEN` of both sides, where the scene is about the token itself.
    token: Option<&'static str>,
    /// More environment for the Rust side (a setting that does not parse).
    env: Vec<(&'static str, &'static str)>,
    /// The test holds the card's lock file until the press has stopped on it (Rust side only).
    hold_lock: bool,
    /// The test holds the card's lock until the press has ended (a lock nobody lets go).
    hold_forever: bool,
    /// Where the event file is, under the run's folder (Rust side only).
    event_at: Option<&'static str>,
    /// Under `hold_lock`: this claim file (in the claims folder) is replaced by another press's
    /// live one just before the card's lock is let go.
    swap_done: Option<&'static str>,
    /// The door takes this long (ms) to answer a write to `/events`.
    events_delay_ms: u64,
    /// The card read takes this long (ms) to answer.
    history_delay_ms: u64,
    /// The extra presses (`also`) start this long (ms) after the first.
    also_delay_ms: u64,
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
        cards: None,
        token: None,
        env: Vec::new(),
        hold_lock: false,
        hold_forever: false,
        event_at: None,
        swap_done: None,
        events_delay_ms: 0,
        history_delay_ms: 0,
        also_delay_ms: 0,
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
    // The plugin raises on a 200 without counts and shows ✕ 실패 with the button back. The merge
    // may well be committed, so Rust shows 「합침 응답 없음」 (unknown) and takes the claim.
    let mut s = by(
        "repair merge answered 200 with no counts",
        "ordinary",
        "card:0:do",
        None,
        "card:0:status",
    );
    s.deliberate = true;
    s.over.push((
        "POST",
        "/repairs/split-subjects",
        Resp::Json(200, json!({"status": "ok"})),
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
    // Rust's closing record says the effect is done and the card was not redrawn
    s.failed_row = true;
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
                let cards = if let Some(c) = &self.scene.cards {
                    c
                } else if self.scene.which == Which::Plain {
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
                    let cards = if let Some(c) = &self.scene.cards {
                        c
                    } else if self.scene.which == Which::Plain {
                        &self.card.plain
                    } else {
                        &self.card.more
                    };
                    cards["blocks"].clone()
                });
                // Slack's docs: a re-read message gives emoji back in colon form. The fake does the
                // same for every press scene, so nothing may rest on a spelling it wrote itself.
                let blocks = colon_form(blocks);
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
                "x-boring-owner-token" => authorization = Some(format!("OWNER {v}")),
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
        if target.starts_with("/slack/conversations.history") && world.scene.history_delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(
                world.scene.history_delay_ms,
            ));
        }
        if target == "/events" && world.scene.events_delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(
                world.scene.events_delay_ms,
            ));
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

/// The text of `blocks` with its emoji spelled the way Slack gives them back on a re-read.
fn colon_form(mut blocks: Value) -> Value {
    const EMOJI: [(&str, &str); 9] = [
        ("⏳", ":hourglass_flowing_sand:"),
        ("⚠️", ":warning:"),
        ("⚠", ":warning:"),
        ("💬", ":speech_balloon:"),
        ("🧩", ":jigsaw:"),
        ("☀️", ":sunny:"),
        ("🧊", ":ice_cube:"),
        ("📝", ":memo:"),
        ("🔎", ":mag:"),
    ];
    fn walk(v: &mut Value) {
        match v {
            Value::Object(o) => {
                for (k, x) in o.iter_mut() {
                    if k == "text"
                        && let Value::String(s) = x
                    {
                        for (e, c) in EMOJI {
                            *s = s.replace(e, c);
                        }
                    } else {
                        walk(x);
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(&mut blocks);
    blocks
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
    /// With `hold_lock`: the Slack requests the press made while the test held the card's lock.
    slack_while_held: Option<usize>,
    /// The bodies of the `card_press_done` rows the press wrote (Rust only, not in `seen`).
    done_rows: Vec<String>,
}

fn is_done_row(body: &str) -> bool {
    body.contains("\"event\": \"card_press_done\"")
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
    let event_file = dir.join(scene.event_at.unwrap_or("event.json"));
    std::fs::create_dir_all(event_file.parent().unwrap()).unwrap();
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
        .env("SLACK_BOT_TOKEN", scene.token.unwrap_or(TOKEN))
        .env("BORING_OWNER_TOKEN", "owner-fake")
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
    if !python_side {
        for (k, v) in &scene.env {
            cmd.env(k, v);
        }
    }
    // The test itself holds the card's lock file: the press must stop on it before it asks Slack
    // anything. Released once the press has made its first request to the door (it is then on its
    // way to the lock) and has had time to settle there; what Slack saw meanwhile is counted.
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let held = ((scene.hold_lock || scene.hold_forever) && !python_side).then(|| {
        let release = Arc::clone(&release);
        let forever = scene.hold_forever;
        let swap_done = scene.swap_done;
        let swap_dir = dir.join("press-state/boring-card-press/claims");
        let locks = dir.join("press-state/boring-card-press/cards");
        std::fs::create_dir_all(&locks).unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(locks.join(format!("card-{}.lock", card.ts)))
            .unwrap();
        file.lock().unwrap();
        let world = Arc::clone(&world);
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let door_seen = || !world.seen.lock().unwrap().is_empty();
            if forever {
                // held until the press has ended
                while !release.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            } else {
                while !door_seen() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                std::thread::sleep(std::time::Duration::from_millis(800));
            }
            let slack = world
                .seen
                .lock()
                .unwrap()
                .iter()
                .filter(|s| s.target.starts_with("/slack/"))
                .count();
            if let Some(name) = swap_done {
                // while the press waits for the card, another press takes the dead claim's place
                let at = swap_dir.join(name);
                let _ = std::fs::remove_file(&at);
                std::fs::write(&at, "live").unwrap();
                let live = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&at)
                    .unwrap();
                live.lock().unwrap();
                std::mem::forget(live);
            }
            drop(file);
            slack
        })
    });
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
        .enumerate()
        .map(|(i, c)| {
            if i == 1 {
                std::thread::sleep(std::time::Duration::from_millis(scene.also_delay_ms));
            }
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
    release.store(true, std::sync::atomic::Ordering::SeqCst);
    let held = held.map(|h| h.join().unwrap());
    let all: Vec<_> = world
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
    // the press's own closing record is Rust's: it is set aside here and checked on its own
    let (closed, seen): (Vec<_>, Vec<_>) = all.into_iter().partition(|r| is_done_row(&r.3));
    Side {
        code: out.status.code().unwrap_or(-1),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout),
        seen,
        done_rows: closed.into_iter().map(|r| r.3).collect(),
        prompt: std::fs::read_to_string(&prompt).ok(),
        slack_while_held: held,
    }
}

/// An RFC 3339 instant from epoch seconds (UTC); the same on macOS and Linux.
fn chrono_epoch(secs: u64) -> String {
    let secs = i64::try_from(secs).expect("seconds fit");
    chrono::DateTime::from_timestamp(secs, 0)
        .expect("a valid instant")
        .format("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string()
}

fn is_failed_row(body: &str) -> bool {
    body.contains("\"event\": \"card_press_failed\"")
}

fn judge(scene: &Scene, py: &Side, rs: &Side) -> Vec<String> {
    let mut bad = Vec::new();
    if rs.code != 0 {
        bad.push(format!("rust exit {} — {}", rs.code, rs.stderr.trim()));
    }
    let mut rs_seen: Vec<_> = rs
        .seen
        .iter()
        .filter(|s| !is_failed_row(&s.3))
        .cloned()
        .collect();
    let failed = rs.seen.len() - rs_seen.len();
    // Rust tries a refused card write a bounded number of times (the plugin once): in a scene
    // where Slack refuses the write, the repeats of one write are one request.
    if scene
        .over
        .iter()
        .any(|(_, p, _)| *p == "/slack/chat.update")
    {
        rs_seen.dedup_by(|b, a| a.1 == "/slack/chat.update" && a == b);
    }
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

/// What the plugin does on cards the fixture's two do not cover, each against the plugin itself:
/// a press on a 더보기 page's own rows (every lane and choice, the modal, the model seat), a page
/// that overflows again, a page whose rows are gone, a left-out row that does not rebuild, a card
/// with 되돌림 counts (`change_rows`/`change_notes` on a page's repair row), the carousel and
/// concept-merge cards, a failure repeated, and `SLACK_BOT_TOKEN` as hermes's comma list.
#[test]
fn pages_cards_and_token_lists_match_the_plugin() {
    let card = load_cards();
    let all = scenes(&card);
    let proto = all.iter().find(|s| s.name == "advice do").unwrap().clone();
    let x = &card.extra;
    let page_ts = x["page_ts"].as_str().unwrap().to_owned();
    let mk = |name: &'static str, key: &str, ts: &str, action: &str, value: Option<Value>| {
        let mut s = proto.clone();
        s.name = name;
        s.group = "pages";
        s.cards = Some(x[key].clone());
        s.payload = block_action(&card, Which::Plain, action, value, OWNER);
        s.payload["message_ts"] = json!(ts);
        s.payload["message_blocks"] = x[key]["blocks"].clone();
        s.shows = Some("card:");
        s
    };
    let ct = card.ts.clone();
    let value_of = |key: &str, action: &str| -> Option<Value> {
        fn walk(v: &Value, id: &str) -> Option<String> {
            match v {
                Value::Object(o) => {
                    if o.get("action_id").and_then(Value::as_str) == Some(id) {
                        return o.get("value").and_then(Value::as_str).map(str::to_owned);
                    }
                    o.values().find_map(|v| walk(v, id))
                }
                Value::Array(a) => a.iter().find_map(|v| walk(v, id)),
                _ => None,
            }
        }
        walk(&x[key]["blocks"], action).map(|s| serde_json::from_str(&s).unwrap())
    };
    let first_idx = |key: &str, lane: &str, shown: bool| -> i64 {
        x[key]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| {
                r["attributes"]["lane"] == lane && (r["attributes"]["shown"] == true) == shown
            })
            .map(|r| r["attributes"]["idx"].as_i64().unwrap())
            .next()
            .unwrap()
    };
    let mut v: Vec<Scene> = Vec::new();
    // pages drawn from a big card: each overflows again
    for (n, a) in [
        ("big more repair (change_rows)", "card:more:repair"),
        ("big more advice overflows", "card:more:advice"),
        ("big more review overflows", "card:more:review"),
    ] {
        v.push(mk(n, "big", &ct, a, None));
    }
    // a [더보기] on a page that itself overflowed
    v.push(mk(
        "page's own more, advice",
        "page_advice",
        &page_ts,
        "card:more:advice",
        None,
    ));
    v.push(mk(
        "page's own more, review",
        "page_review",
        &page_ts,
        "card:more:review",
        None,
    ));
    v.push(mk(
        "page's own more, repair",
        "page_repair",
        &page_ts,
        "card:more:repair",
        None,
    ));
    // a page nobody opened again: second-level rows missing
    let mut s = mk(
        "page whose rows are gone",
        "page_advice",
        &page_ts,
        "card:more:advice",
        None,
    );
    s.cards = Some(json!({"blocks": x["page_advice"]["blocks"], "rows": []}));
    s.failed_row = true;
    v.push(s);
    // rows of a page pressed
    let ri = first_idx("page_review", "review", true);
    let pi = first_idx("page_repair", "repair", true);
    for (n, c) in [
        ("page review row do", "do"),
        ("page review row drop", "drop"),
        ("page review row defer", "defer"),
        ("page review row unclear", "unclear"),
        ("page review row comment", "comment"),
    ] {
        let a = format!("card:{ri}:{c}");
        v.push(mk(n, "page_review", &page_ts, &a, None));
    }
    for (n, c) in [
        ("page repair row do", "do"),
        ("page repair row drop", "drop"),
        ("page repair row unclear", "unclear"),
    ] {
        let a = format!("card:{pi}:{c}");
        v.push(mk(n, "page_repair", &page_ts, &a, None));
    }
    // an advice row of a page carries its value
    let ai = (0..60)
        .find(|i| value_of("page_advice", &format!("card:{i}:do")).is_some())
        .unwrap();
    for (n, c) in [
        ("page advice row do", "do"),
        ("page advice row drop", "drop"),
        ("page advice row defer", "defer"),
    ] {
        let a = format!("card:{ai}:{c}");
        let val = value_of("page_advice", &a);
        assert!(val.is_some(), "{a}");
        v.push(mk(n, "page_advice", &page_ts, &a, val));
    }
    // delegate from a page row
    let mut s = mk(
        "page review row delegate",
        "page_review",
        &page_ts,
        &format!("card:{ri}:delegate"),
        None,
    );
    s.model = Some("reply:{\"verdict\": \"wrong\", \"reason\": \"틀리다\"}".to_owned());
    let row = x["page_review"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["attributes"]["idx"] == ri)
        .unwrap()["attributes"]["value"]
        .clone();
    s.events = vec![(
        "verdict_proposed",
        vec![proposed(
            row["session"].as_str().unwrap(),
            &format!("/vault/wiki/{}.md", row["note"].as_str().unwrap()),
            "used",
        )],
    )];
    s.failed_row = true; // the vault holds no such note
    v.push(s);
    // carousel
    for (n, key, ts) in [
        ("carousel drop", "carousel", ct.as_str()),
        ("page carousel drop", "page_carousel", page_ts.as_str()),
    ] {
        let a = (0..60)
            .map(|i| format!("card:{i}:drop"))
            .find(|a| value_of(key, a).is_some())
            .unwrap();
        let val = value_of(key, &a);
        v.push(mk(n, key, ts, &a, val.clone()));
        let mut s = mk(
            if n == "carousel drop" {
                "carousel drop, engine down"
            } else {
                "page carousel drop, engine down"
            },
            key,
            ts,
            &a,
            val,
        );
        s.over.push((
            "POST",
            "/consumption",
            Resp::Json(500, json!({"detail": "down"})),
        ));
        s.failed_row = true;
        v.push(s);
    }
    v.push(mk(
        "carousel more",
        "carousel",
        &ct,
        "card:more:advice",
        None,
    ));
    // concept merge
    let ok = Resp::Json(
        200,
        json!({"rewritten_notes": 4, "reread_notes": 5, "owner_held": ["/vault/wiki/a.md"]}),
    );
    let mut s = mk("concept do", "concept", &ct, "card:0:do", None);
    s.over.push(("POST", "/repairs/concept-variants", ok));
    v.push(s);
    let mut s = mk("concept do, 500", "concept", &ct, "card:0:do", None);
    s.over.push((
        "POST",
        "/repairs/concept-variants",
        Resp::Json(500, json!({"error": "busy"})),
    ));
    v.push(s);
    let mut s = mk("concept do, no counts", "concept", &ct, "card:0:do", None);
    s.over.push((
        "POST",
        "/repairs/concept-variants",
        Resp::Json(200, json!({})),
    ));
    v.push(s);
    v.push(mk("concept drop", "concept", &ct, "card:0:drop", None));
    // the same failure twice, and a retry that succeeds: the click's card already says it failed
    let mut again = card.plain["blocks"].clone();
    let at = again
        .as_array()
        .unwrap()
        .iter()
        .position(|b| b["type"] == "actions" && b.to_string().contains("card:3:do"))
        .unwrap();
    again.as_array_mut().unwrap().insert(
        at,
        json!({"type": "context", "block_id": "card:3:status", "elements": [{"type": "mrkdwn", "text": "✕ 실패 — x"}]}),
    );
    let shown = json!({"blocks": again, "rows": card.plain["rows"]});
    for down in [true, false] {
        let mut s = proto.clone();
        s.name = if down {
            "same failure twice"
        } else {
            "retry succeeds over a failure line"
        };
        s.group = "pages";
        s.cards = Some(shown.clone());
        s.payload = block_action(&card, Which::Plain, "card:3:do", None, OWNER);
        s.payload["message_blocks"] = shown["blocks"].clone();
        s.shows = Some("card:");
        if down {
            s.over.push((
                "POST",
                "/consumption",
                Resp::Json(500, json!({"detail": "down"})),
            ));
            s.failed_row = true;
        }
        v.push(s);
    }
    // a left-out row that does not rebuild
    let mut s = mk(
        "more, a row that does not rebuild",
        "big",
        &ct,
        "card:more:repair",
        None,
    );
    let mut c = x["big"].clone();
    for r in c["rows"].as_array_mut().unwrap() {
        if r["attributes"]["lane"] == "repair" && r["attributes"]["shown"] == false {
            r["attributes"]["detail"]["item"]["variants"] = json!(["only one"]);
        }
    }
    s.cards = Some(c);
    s.failed_row = true;
    v.push(s);
    // a token list, as hermes's multi-workspace setting allows
    let mut s = proto.clone();
    s.name = "SLACK_BOT_TOKEN is a list";
    s.group = "token";
    s.token = Some(" xoxb-first , xoxb-second");
    v.push(s);
    // the same list on the paths that talk to Slack with the token themselves: the modal that
    // opens (views.open), the 모르겠음 row and a submitted comment
    for (name, from) in [
        (
            "SLACK_BOT_TOKEN is a list, comment opens the modal",
            "comment opens the modal",
        ),
        (
            "SLACK_BOT_TOKEN is a list, unclear row",
            "unclear on a review row",
        ),
        (
            "SLACK_BOT_TOKEN is a list, comment submitted",
            "comment submitted on a repair row",
        ),
    ] {
        let mut s = all.iter().find(|s| s.name == from).unwrap().clone();
        s.name = name;
        s.group = "token";
        s.token = Some(" xoxb-first , xoxb-second");
        v.push(s);
    }

    let work = std::env::temp_dir().join(format!("card-press-pages-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let mut failures = Vec::new();
    for (i, scene) in v.iter().enumerate() {
        let py = run_side(true, scene, &card, &work.join(format!("{i}-py")));
        let rs = run_side(false, scene, &card, &work.join(format!("{i}-rs")));
        let bad = judge(scene, &py, &rs);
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
    assert!(
        failures.is_empty(),
        "{} of {} scenes equal\n\n{}",
        v.len() - failures.len(),
        v.len(),
        failures.join("\n\n")
    );
    eprintln!("{} of {} page/card/token scenes equal", v.len(), v.len());
}

/// The bodies of the `card_press_failed` 사건 a side wrote.
fn failed_events(side: &Side) -> Vec<&str> {
    side.seen
        .iter()
        .filter(|r| is_failed_row(&r.3))
        .map(|r| r.3.as_str())
        .collect()
}

/// A card write that carries the 「✕ 실패」 line.
fn wrote_failure_mark(side: &Side) -> bool {
    side.seen
        .iter()
        .any(|r| r.1 == "/slack/chat.update" && r.3.contains("\\u2715 \\uc2e4\\ud328"))
}

/// A press that cannot start leaves its 사건 always and a mark on the row whenever the card can be
/// read: the claims folder that cannot be made, a setting that does not parse (a press, a
/// 더보기), and a card nobody can read (no 사건 row but no card to write on either).
#[test]
fn a_press_that_cannot_start_leaves_its_event_and_marks_the_row_when_it_can() {
    let card = load_cards();
    let all = scenes(&card);
    let find = |name: &str| all.iter().find(|s| s.name == name).unwrap().clone();
    let work = std::env::temp_dir().join(format!("card-press-nostart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);

    // the claims folder cannot be made: a file stands where the state folder should be
    std::fs::create_dir_all(work.join("claims")).unwrap();
    std::fs::write(work.join("claims/press-state"), "in the way").unwrap();
    let side = run_side(false, &find("advice do"), &card, &work.join("claims"));
    assert_eq!(side.code, 0, "{}", side.stderr);
    let failed = failed_events(&side);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].contains("\"stage\": \"claim\""), "{}", failed[0]);
    assert!(wrote_failure_mark(&side), "the row was not marked");
    assert!(
        side.seen.iter().all(|r| r.1 != "/consumption"),
        "an effect ran without a claim"
    );

    // a setting that does not parse, on a press and on a 더보기
    for (name, on) in [("advice do", "a press"), ("more advice", "a 더보기")] {
        let mut s = find(name);
        s.env = vec![("CARD_ENGINE_TIMEOUT", "not-a-number")];
        let side = run_side(false, &s, &card, &work.join(format!("setting-{name}")));
        assert_eq!(side.code, 1, "{on}: {}", side.stderr);
        let failed = failed_events(&side);
        assert_eq!(failed.len(), 1, "{on}: {failed:?}");
        assert!(
            failed[0].contains("\"stage\": \"setup\""),
            "{on}: {}",
            failed[0]
        );
        assert!(wrote_failure_mark(&side), "{on}: the row was not marked");
        assert!(
            side.seen.iter().all(|r| r.1 != "/consumption"),
            "{on}: an effect ran under a refused setting"
        );
    }

    // the click carries no card and Slack cannot be read: the 사건 is all there is to leave
    let mut s = find("review do, bare");
    s.payload.as_object_mut().unwrap().remove("message_blocks");
    s.over.push((
        "GET",
        "/slack/conversations.history",
        Resp::Json(200, json!({"ok": false, "error": "ratelimited"})),
    ));
    let side = run_side(false, &s, &card, &work.join("unread"));
    assert_eq!(side.code, 0, "{}", side.stderr);
    let failed = failed_events(&side);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(
        failed[0].contains("\"stage\": \"card_unread\""),
        "{}",
        failed[0]
    );
    assert!(
        side.seen.iter().all(|r| r.1 != "/slack/chat.update"),
        "a card nobody read was written"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A 더보기 row that does not rebuild shows the owner's words, and a malformed `card_comment` row
/// never puts the comment into the log.
#[test]
fn a_comment_row_that_is_malformed_is_named_not_printed() {
    let card = load_cards();
    let all = scenes(&card);
    let mut s = all
        .iter()
        .find(|s| s.name == "delegate, model agrees")
        .unwrap()
        .clone();
    let secret = "SECRET-COMMENT-TEXT";
    s.events.retain(|(name, _)| *name != "card_comment");
    s.events.push((
        "card_comment",
        vec![
            json!({"id": "not-an-int", "observed_at": "2026-09-21T13:00:00+00:00",
            "attributes": {"judge": "owner", "lane": "review",
                "note": "/vault/wiki/wiki-0700.md", "text": secret}}),
        ],
    ));
    let work = std::env::temp_dir().join(format!("card-press-secret-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let side = run_side(false, &s, &card, &work);
    let log = work.join("press-state/boring-card-press/press.log");
    let everything = format!(
        "{}{}{}",
        side.stderr,
        std::fs::read_to_string(&log).unwrap_or_default(),
        failed_events(&side).join("\n")
    );
    assert!(
        everything.contains("malformed card_comment row: missing id"),
        "the malformed row was not named: {everything}"
    );
    assert!(
        !everything.contains(secret),
        "the owner's comment reached a log"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// `BORING_OWNER_TOKEN` rides on the owner's ordinary presses to `/consumption` and not on the
/// model seat's (the plugin's `execute`/`consume`: judge `owner` only).
#[test]
fn the_owner_token_rides_on_ordinary_presses_and_not_on_the_model_seat() {
    let card = load_cards();
    let all = scenes(&card);
    let find = |name: &str| all.iter().find(|s| s.name == name).unwrap().clone();
    let work = std::env::temp_dir().join(format!("card-press-token-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let consumption = |side: &Side| -> Vec<Option<String>> {
        side.seen
            .iter()
            .filter(|r| r.1 == "/consumption")
            .map(|r| r.2.clone())
            .collect()
    };
    let ordinary = run_side(false, &find("advice do"), &card, &work.join("ordinary"));
    let got = consumption(&ordinary);
    assert_eq!(got.len(), 1, "{:?}", ordinary.stderr);
    assert_eq!(got[0].as_deref(), Some("OWNER owner-fake"));
    let delegated = run_side(
        false,
        &find("delegate, model agrees"),
        &card,
        &work.join("delegate"),
    );
    let got = consumption(&delegated);
    assert_eq!(got.len(), 1, "{:?}", delegated.stderr);
    assert_eq!(got[0], None, "the model seat sent the owner's token");
    let _ = std::fs::remove_dir_all(&work);
}

/// A delegation that failed gave its claim back: the same press, pressed again over the same
/// state folder, runs again.
#[test]
fn a_failed_delegation_can_be_pressed_again() {
    let card = load_cards();
    let mut s = scenes(&card)
        .into_iter()
        .find(|s| s.name == "delegate, model agrees")
        .unwrap();
    s.events.clear(); // no 제안 사건: the delegation fails
    let work = std::env::temp_dir().join(format!("card-press-again-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let first = run_side(false, &s, &card, &work);
    let second = run_side(false, &s, &card, &work);
    for (n, side) in [("first", &first), ("second", &second)] {
        assert!(!failed_events(side).is_empty(), "{n} press left no failure");
        assert!(wrote_failure_mark(side), "{n} press did not mark the row");
        assert!(
            side.seen.len() > 3,
            "{n} press was refused: {}",
            side.stderr
        );
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// Copies of one 더보기 or one 맡길게요 started together: one page, one judgment.
#[test]
fn copies_of_a_more_or_a_delegate_press_started_together_take_effect_once() {
    let card = load_cards();
    let all = scenes(&card);
    let find = |name: &str| all.iter().find(|s| s.name == name).unwrap().clone();
    let work = std::env::temp_dir().join(format!("card-press-copies-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let mut more = find("more advice");
    more.also = vec![more.payload.clone(); 3];
    let side = run_side(false, &more, &card, &work.join("more"));
    let pages = side
        .seen
        .iter()
        .filter(|r| r.1 == "/slack/chat.postMessage")
        .count();
    assert_eq!(pages, 1, "a lane was continued {pages} times");
    let mut delegate = find("delegate, model agrees");
    delegate.also = vec![delegate.payload.clone(); 3];
    let side = run_side(false, &delegate, &card, &work.join("delegate"));
    let judged = side.seen.iter().filter(|r| r.1 == "/consumption").count();
    assert_eq!(judged, 1, "one 맡길게요 was judged {judged} times");
    let _ = std::fs::remove_dir_all(&work);
}

/// A press waits for the card's lock before it reads the card from Slack and writes it back. The
/// test holds the lock itself, so the order is not left to a race: nothing reaches Slack while it
/// is held, and the press finishes once it is let go.
#[test]
fn a_press_asks_slack_nothing_while_another_holds_the_cards_lock() {
    let card = load_cards();
    let all = scenes(&card);
    let mut s = all
        .iter()
        .find(|s| s.name == "repair do, bare")
        .unwrap()
        .clone();
    s.hold_lock = true;
    let work = std::env::temp_dir().join(format!("card-press-held-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let side = run_side(false, &s, &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    assert_eq!(
        side.slack_while_held,
        Some(0),
        "the press went to Slack while the card's lock was held"
    );
    assert!(
        side.seen.iter().any(|r| r.1 == "/slack/chat.update"),
        "the press never finished after the lock was let go"
    );
    let _ = std::fs::remove_dir_all(&work);
}

// ───────────────── the closing record, the state folder, the heal ─────────────────

fn find_scene(card: &Card, name: &str) -> Scene {
    scenes(card)
        .into_iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no scene {name}"))
}

fn work_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("card-press-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The press's own folder under the `BORING_PRESS_STATE_DIR` a scene run uses.
fn own_dir(work: &Path) -> PathBuf {
    work.join("press-state/boring-card-press")
}

fn aged(path: &Path, days: u64) {
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400))
        .unwrap();
}

fn put_old(path: &Path, text: &str, days: u64) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    aged(path, days);
}

fn stage_of(row: &str) -> &str {
    let from = row.find("\"stage\": \"").map_or(0, |i| i + 10);
    row[from..].split('"').next().unwrap_or("")
}

fn asked(side: &Side, target: &str) -> usize {
    side.seen.iter().filter(|r| r.1 == target).count()
}

/// Every press ends with one record: `card_press_done`, or `card_press_failed` with the stage.
#[test]
fn a_press_that_runs_to_its_end_writes_one_done_record_and_no_failure() {
    let card = load_cards();
    let work = work_dir("closing");
    let side = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    assert_eq!(side.done_rows.len(), 1, "{:?}", side.done_rows);
    assert!(
        failed_events(&side).is_empty(),
        "{:?}",
        failed_events(&side)
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A state folder that is relative, the root, or the home folder itself is refused with exit 1 and
/// an event; nothing is written there and no effect runs.
#[test]
fn a_state_dir_that_is_not_safe_to_keep_files_in_is_refused() {
    let card = load_cards();
    let work = work_dir("statedir");
    let home: &'static str = Box::leak(work.join("home").display().to_string().into_boxed_str());
    for (name, dir, at) in [
        ("relative", ".", work.join("a")),
        ("root", "/", work.join("b")),
        ("home itself", home, PathBuf::from(home)),
    ] {
        let mut s = find_scene(&card, "advice do");
        s.env = vec![("BORING_PRESS_STATE_DIR", dir)];
        let side = run_side(false, &s, &card, &at);
        assert_eq!(side.code, 1, "{name}: {}", side.stderr);
        let failed = failed_events(&side);
        assert_eq!(failed.len(), 1, "{name}: {failed:?}");
        assert_eq!(stage_of(failed[0]), "state_dir", "{name}");
        assert_eq!(asked(&side, "/consumption"), 0, "{name}: an effect ran");
        assert_eq!(
            asked(&side, "/slack/chat.update"),
            0,
            "{name}: the card was written"
        );
        assert!(side.done_rows.is_empty(), "{name}");
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// What is not the press's own is never touched: a shared folder's other files, a log that is not
/// ours, a folder that is a symlink. What is ours and old goes — but only for a press that is the
/// owner's, and claims stay as long as the answerable window needs.
#[test]
fn tidy_removes_only_what_the_press_made_and_only_for_the_owners_press() {
    let card = load_cards();
    let work = work_dir("tidy");
    let state = work.join("press-state");
    let ours = own_dir(&work);
    let foreign = [
        state.join("claims/insurance-claim.pdf"),
        state.join("cards/mom.vcf"),
        state.join("events/passport-scan.json.bak"),
    ];
    for f in &foreign {
        put_old(f, "mine", 60);
    }
    put_old(&state.join("press.log"), &"x".repeat(2 << 20), 60);
    // ours: old claims of the three kinds, an old lock, a claim 15 days old, and the log
    let old = [
        ours.join("claims/press-100.5-1"),
        ours.join("claims/more-100.5-advice"),
        ours.join("cards/card-100.5.lock"),
    ];
    for f in &old {
        put_old(f, "x", 40);
    }
    let fifteen = ours.join("claims/press-200.5-1");
    put_old(&fifteen, "x", 15);
    put_old(&ours.join("press.log"), &"y".repeat(2 << 20), 1);
    let letter = ours.join("claims/letter-from-the-bank.pdf");
    put_old(&letter, "mine", 60);

    // a press that is not the owner's tidies nothing
    let mut other = find_scene(&card, "not the owner");
    other.env = vec![];
    let _ = run_side(false, &other, &card, &work);
    for f in old.iter().chain([&fifteen, &letter]) {
        assert!(
            f.exists(),
            "{} was removed by a stranger's press",
            f.display()
        );
    }

    // the owner's press: with a window of 400 hours the 15-day claim stays
    let mut s = find_scene(&card, "advice do");
    s.env = vec![("CARD_ANSWERABLE_HOURS", "400")];
    let side = run_side(false, &s, &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    for f in &old {
        assert!(
            !f.exists(),
            "{} was not tidied (tidy never ran?)",
            f.display()
        );
    }
    assert!(
        fifteen.exists(),
        "a claim inside the answerable window was removed"
    );
    // with the default window it goes
    let _ = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert!(!fifteen.exists(), "a claim past the window stayed");
    // what is not ours stays, byte for byte
    for f in foreign.iter().chain([&letter]) {
        assert_eq!(
            std::fs::read_to_string(f).unwrap(),
            "mine",
            "{}",
            f.display()
        );
    }
    assert_eq!(
        std::fs::metadata(state.join("press.log")).unwrap().len(),
        2 << 20,
        "a log that is not ours was cut"
    );
    assert!(
        std::fs::metadata(ours.join("press.log")).unwrap().len() < (1 << 20),
        "our own log was not cut"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A claims folder that is a symlink is not walked: what is behind it stays.
#[test]
fn a_symlinked_folder_is_left_alone() {
    let card = load_cards();
    let work = work_dir("symlink");
    let docs = work.join("docs");
    let tax = docs.join("press-1.5-1");
    put_old(&tax, "tax", 90);
    std::fs::create_dir_all(own_dir(&work)).unwrap();
    std::os::unix::fs::symlink(&docs, own_dir(&work).join("claims")).unwrap();
    let _ = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(std::fs::read_to_string(&tax).unwrap(), "tax");
    let _ = std::fs::remove_dir_all(&work);
}

/// Slack refuses the card write after the effect ran: the redraw is tried a bounded number of
/// times, the record says the effect is done and the redraw failed, and pressing again does not
/// repeat the effect but draws the row in its settled state.
#[test]
fn a_refused_redraw_is_recorded_and_the_next_press_settles_the_row_without_the_effect() {
    let card = load_cards();
    let work = work_dir("redraw");
    let refused = find_scene(&card, "chat.update refused");
    let first = run_side(false, &refused, &card, &work);
    assert_eq!(asked(&first, "/consumption"), 1, "{}", first.stderr);
    let writes = asked(&first, "/slack/chat.update");
    // two rows are drawn (「진행 중」 and the final one), each tried three times and no more
    assert_eq!(writes, 6, "the redraw was tried {writes} times");
    let failed = failed_events(&first);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(stage_of(failed[0]), "redraw");
    assert!(failed[0].contains("effects done"), "{}", failed[0]);
    assert_eq!(first.done_rows.len(), 0, "{:?}", first.done_rows);
    // pressed again while Slack still refuses: no effect, one more try to draw, one more record
    let again = run_side(false, &refused, &card, &work);
    assert_eq!(asked(&again, "/consumption"), 0, "the effect ran twice");
    assert!(
        asked(&again, "/slack/chat.update") >= 1,
        "the row was not tried again"
    );
    // Slack answers: the row is drawn settled, still without the effect
    let ok = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(asked(&ok, "/consumption"), 0, "the effect ran a third time");
    assert!(
        asked(&ok, "/slack/chat.update") >= 1,
        "the row was not drawn settled"
    );
    let settled = std::fs::read_dir(own_dir(&work).join("claims"))
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().ends_with(".settled"));
    assert!(settled, "the claim does not say the row is settled");
    let _ = std::fs::remove_dir_all(&work);
}

/// A full disk (the claim's text cannot be written) must not let the same press run twice: the
/// claim's state is its name.
#[test]
fn a_full_disk_does_not_let_a_press_run_twice() {
    let card = load_cards();
    let work = work_dir("fulldisk");
    let mut s = find_scene(&card, "chat.update refused");
    s.env = vec![("PRESS_TEST_CLAIM_WRITE_FAILS", "1")];
    let first = run_side(false, &s, &card, &work);
    let second = run_side(false, &s, &card, &work);
    assert_eq!(asked(&first, "/consumption"), 1, "{}", first.stderr);
    assert_eq!(
        asked(&second, "/consumption"),
        0,
        "the same press ran twice"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A card lock nobody lets go is waited for a bounded time, then the press fails visibly and
/// asks Slack nothing.
#[test]
fn a_card_lock_nobody_lets_go_ends_the_press_with_a_failure_record() {
    let card = load_cards();
    let work = work_dir("lockwait");
    let mut s = find_scene(&card, "advice do");
    s.hold_forever = true;
    s.env = vec![("CARD_LOCK_WAIT", "0.4")];
    let side = run_side(false, &s, &card, &work);
    let failed = failed_events(&side);
    assert_eq!(failed.len(), 1, "{failed:?} / {}", side.stderr);
    assert_eq!(stage_of(failed[0]), "card_lock");
    // The 「진행 중」 line could not be drawn, but the effect still ran: the record says so.
    assert_eq!(asked(&side, "/consumption"), 1, "{}", side.stderr);
    assert!(
        failed[0].contains("effects done") && !failed[0].contains("not run"),
        "the closing record does not tell what the press did: {}",
        failed[0]
    );
    assert_eq!(
        side.slack_while_held,
        Some(0),
        "Slack was asked while the lock was held"
    );
    assert_eq!(asked(&side, "/slack/chat.update"), 0);
    assert_eq!(side.done_rows.len(), 0, "{:?}", side.done_rows);
    let _ = std::fs::remove_dir_all(&work);
}

/// A panic anywhere in a press is caught at the outer function and recorded.
#[test]
fn a_panic_in_a_press_is_caught_and_recorded() {
    let card = load_cards();
    let work = work_dir("panic");
    let mut s = find_scene(&card, "advice do");
    s.env = vec![("PRESS_TEST_PANIC", "1")];
    let side = run_side(false, &s, &card, &work);
    let failed = failed_events(&side);
    assert_eq!(failed.len(), 1, "{failed:?} / {}", side.stderr);
    assert_eq!(stage_of(failed[0]), "panic");
    assert_eq!(side.done_rows.len(), 0, "{:?}", side.done_rows);
    let _ = std::fs::remove_dir_all(&work);
}

/// `CARD_DELEGATE_TIMEOUT=inf` (or 0, or a huge number) is refused where it is read, not a panic.
#[test]
fn a_delegate_timeout_that_is_not_a_usable_number_fails_visibly_not_by_panic() {
    let card = load_cards();
    for (n, bad) in ["inf", "nan", "0", "-5", "99999999"]
        .into_iter()
        .enumerate()
    {
        let work = work_dir(&format!("timeout{n}"));
        let mut s = find_scene(&card, "delegate, model agrees");
        s.model = None;
        s.failed_row = false;
        s.ollama = Some((
            200,
            json!({"model": "gemma4:12b", "message": {"role": "assistant", "content": "{}"}, "done": true}),
            0,
        ));
        s.timeout = Some(bad);
        let side = run_side(false, &s, &card, &work);
        assert!(!side.stderr.contains("panicked"), "{bad}: {}", side.stderr);
        assert!(!failed_events(&side).is_empty(), "{bad}: no failure record");
        assert!(wrote_failure_mark(&side), "{bad}: the row was not marked");
        let _ = std::fs::remove_dir_all(&work);
    }
}

/// A number setting that parses but cannot be waited on (not finite, not above 0, past its cap)
/// is refused where it is read, like one that does not parse: an event, exit 1, no effect.
#[test]
fn a_number_setting_that_cannot_be_used_is_refused_at_the_boundary() {
    let card = load_cards();
    let mut n = 0;
    for name in [
        "CARD_ENGINE_TIMEOUT",
        "CARD_REPAIR_TIMEOUT",
        "CARD_ANSWERABLE_HOURS",
        "CARD_LOCK_WAIT",
    ] {
        for bad in ["inf", "nan", "0", "-3", "1e12"] {
            n += 1;
            let work = work_dir(&format!("bounded{n}"));
            let mut s = find_scene(&card, "advice do");
            s.env = vec![(name, bad)];
            let side = run_side(false, &s, &card, &work);
            assert_eq!(side.code, 1, "{name}={bad}: {}", side.stderr);
            let failed = failed_events(&side);
            assert_eq!(failed.len(), 1, "{name}={bad}: {failed:?}");
            assert_eq!(stage_of(failed[0]), "setup", "{name}={bad}");
            assert_eq!(
                asked(&side, "/consumption"),
                0,
                "{name}={bad}: an effect ran"
            );
            let _ = std::fs::remove_dir_all(&work);
        }
    }
}

/// A setting that does not parse refuses a comment's submission too, with its own 사건 (the modal
/// has no row to mark: the 사건 is what is left).
#[test]
fn a_bad_setting_refuses_a_submitted_comment_with_an_event() {
    let card = load_cards();
    let work = work_dir("submit-setting");
    let mut s = find_scene(&card, "comment submitted on a repair row");
    s.env = vec![("CARD_ENGINE_TIMEOUT", "not-a-number")];
    let side = run_side(false, &s, &card, &work);
    assert_eq!(side.code, 1, "{}", side.stderr);
    let failed = failed_events(&side);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(stage_of(failed[0]), "setup");
    assert_eq!(
        asked(&side, "/events"),
        1,
        "more than the one 사건 was written"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// The 모르겠음 and 💬 paths read and write the card too: they wait for its lock like the rest.
#[test]
fn the_unclear_and_comment_paths_wait_for_the_cards_lock_too() {
    let card = load_cards();
    // (the modal's views.open goes first, inside the trigger_id's three seconds: one request)
    for (n, (name, before_lock)) in [("unclear on a review row", 0), ("modal will not open", 1)]
        .into_iter()
        .enumerate()
    {
        let work = work_dir(&format!("lock-show-{n}"));
        let mut s = find_scene(&card, name);
        s.hold_lock = true;
        let side = run_side(false, &s, &card, &work);
        assert_eq!(side.code, 0, "{name}: {}", side.stderr);
        assert_eq!(
            side.slack_while_held,
            Some(before_lock),
            "{name}: Slack was asked while the card's lock was held"
        );
        assert!(
            side.seen.iter().any(|r| r.1 == "/slack/chat.update"),
            "{name}: the row was never written after the lock was let go"
        );
        let _ = std::fs::remove_dir_all(&work);
    }
}

/// A press that was killed leaves its event file locked-then-free; the next press records it as a
/// failure with the stage `killed` and clears it. A young one (maybe still running) is left.
#[test]
fn a_press_that_was_killed_is_recorded_by_the_next_press() {
    let card = load_cards();
    let work = work_dir("killed");
    let events = own_dir(&work).join("events");
    let click = json!({"event_type": "block_action", "payload": {
        "type": "block_actions", "user": {"id": OWNER}, "user_id": OWNER,
        "message_ts": card.ts, "channel_id": CHANNEL,
        "actions": [{"action_id": "card:2:drop", "value": "x"}]}})
    .to_string();
    let dead = events.join("4242-1.json");
    put_old(&dead, &click, 1);
    let young = events.join("4243-2.json");
    std::fs::write(&young, &click).unwrap();
    let side = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    let killed: Vec<_> = failed_events(&side)
        .into_iter()
        .filter(|r| stage_of(r) == "killed")
        .collect();
    assert_eq!(killed.len(), 1, "{:?}", failed_events(&side));
    assert!(killed[0].contains(&card.ts), "{}", killed[0]);
    assert!(!dead.exists(), "the dead press's event file stayed");
    assert!(
        young.exists(),
        "a young event file was taken for a dead press"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A row left at 「진행 중」 by a press that died is made pressable (or drawn settled) by the next
/// press on the same card; a press still running (lock held) is left alone.
#[test]
fn a_row_left_in_progress_by_a_dead_press_is_given_back_by_the_next_press() {
    let card = load_cards();
    let work = work_dir("heal");
    let claims = own_dir(&work).join("claims");
    let block = |t: &str| json!({"type": "section", "text": {"type": "mrkdwn", "text": t}});
    let stuck = claims.join(format!("press-{}-2", card.ts));
    let drawn = claims.join(format!("press-{}-3.done", card.ts));
    std::fs::create_dir_all(&claims).unwrap();
    std::fs::write(
        &stuck,
        claim_doc(json!({"heal": [block("HEALED-ROW")], "settled": []})),
    )
    .unwrap();
    std::fs::write(
        &drawn,
        claim_doc(json!({"heal": [], "settled": [block("SETTLED-ROW")]})),
    )
    .unwrap();
    let mut s = find_scene(&card, "advice do");
    s.cards = Some(pending_card(&card, &[2, 3]));
    let side = run_side(false, &s, &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    let writes: Vec<&str> = side
        .seen
        .iter()
        .filter(|r| r.1 == "/slack/chat.update")
        .map(|r| r.3.as_str())
        .collect();
    assert!(
        writes.iter().any(|b| b.contains("HEALED-ROW")),
        "the stuck row was not given back"
    );
    assert!(
        writes.iter().any(|b| b.contains("SETTLED-ROW")),
        "the done row was not drawn"
    );
    // a file is never cut: the heal line stays, and the row it healed is no longer in progress
    assert!(stuck.exists());
    assert!(!drawn.exists());
    assert!(
        PathBuf::from(format!(
            "{}",
            claims
                .join(format!("press-{}-3.settled", card.ts))
                .display()
        ))
        .exists()
    );
    let _ = std::fs::remove_dir_all(&work);
}

// ───────────────────────── C-PORT-S10-2c ─────────────────────────

/// F8: the row a press saves for its own death — what a dead press's row turns into — says the
/// effect may already have happened, and keeps its buttons. Read from a real press while its
/// model call is still running.
#[test]
fn the_row_a_dying_press_leaves_says_the_effect_may_have_happened() {
    let card = load_cards();
    let work = work_dir("dying-row");
    let mut s = find_scene(&card, "delegate, model agrees");
    s.model = None;
    s.failed_row = false;
    s.ollama = Some((
        200,
        json!({"model": "gemma4:12b", "message": {"role": "assistant", "content": "{}"}, "done": true}),
        3000,
    ));
    let (c2, w2) = (card.clone(), work.clone());
    let run = std::thread::spawn(move || run_side(false, &s, &c2, &w2));
    let claim = own_dir(&work)
        .join("claims")
        .join(format!("press-{}-3", card.ts));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut text = String::new();
    while std::time::Instant::now() < deadline {
        text = std::fs::read_to_string(&claim).unwrap_or_default();
        if !text.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = run.join();
    let heal = claim_rows(&text, "heal").to_string();
    assert!(
        heal.contains("이미 처리됐을 수도"),
        "the row does not say the effect may have happened: {heal}"
    );
    assert!(
        heal.contains("\"actions\""),
        "the row lost its buttons: {heal}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A claim file's text as the press writes it: a heal line, then (once the effects ran) a settled
/// line; `doc` is `{"heal": [..], "settled": [..]}` and an empty list is a line not written.
fn claim_doc(doc: Value) -> String {
    let mut text = String::new();
    for key in ["heal", "settled"] {
        if doc[key].as_array().is_some_and(|a| !a.is_empty()) {
            text.push_str(&json!({ key: doc[key] }).to_string());
            text.push('\n');
        }
    }
    text
}

/// The rows a claim file holds under `key` (the last complete line of that kind).
fn claim_rows(text: &str, key: &str) -> Value {
    text.split_inclusive('\n')
        .filter(|l| l.ends_with('\n'))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|d| d.get(key).cloned())
        .next_back()
        .unwrap_or(Value::Null)
}

/// The plain card with the rows `idx` shown as 「진행 중」, as a dead press leaves them.
fn pending_card(card: &Card, idx: &[i64]) -> Value {
    pending_card_text(card, idx, "⏳ 진행 중…")
}

/// The same, with the status line spelled `line` (another language, another emoji spelling).
fn pending_card_text(card: &Card, idx: &[i64], line: &str) -> Value {
    let mut c = card.plain.clone();
    for b in c["blocks"].as_array_mut().unwrap() {
        for i in idx {
            let prefix = format!("card:{i}:");
            let is_row = b["type"] == "actions"
                && b["elements"].as_array().is_some_and(|e| {
                    e.iter().any(|el| {
                        el["action_id"]
                            .as_str()
                            .is_some_and(|a| a.starts_with(&prefix))
                    })
                });
            if is_row {
                *b = json!({"type": "context", "block_id": format!("card:{i}:status"),
                    "elements": [{"type": "mrkdwn", "text": line}]});
            }
        }
    }
    c
}

fn sec(t: &str) -> Value {
    json!({"type": "section", "text": {"type": "mrkdwn", "text": t}})
}

fn written(side: &Side) -> Vec<&str> {
    side.seen
        .iter()
        .filter(|r| r.1 == "/slack/chat.update")
        .map(|r| r.3.as_str())
        .collect()
}

/// F1b: a stuck row of another press that cannot be given back (the card's lock is never let go)
/// is not this press's failure: the 💬 press still ends with its own done record.
#[test]
fn a_row_that_cannot_be_given_back_is_not_this_presss_failure() {
    let card = load_cards();
    let work = work_dir("heal-not-mine");
    let claims = own_dir(&work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    std::fs::write(
        claims.join(format!("press-{}-2", card.ts)),
        claim_doc(json!({"heal": [sec("HEALED-ROW")], "settled": []})),
    )
    .unwrap();
    let mut s = find_scene(&card, "comment opens the modal");
    s.cards = Some(pending_card(&card, &[2]));
    s.hold_forever = true;
    s.env = vec![("CARD_LOCK_WAIT", "0.4")];
    let side = run_side(false, &s, &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    assert_eq!(
        failed_events(&side).len(),
        0,
        "{:?} / {}",
        failed_events(&side),
        side.stderr
    );
    assert_eq!(side.done_rows.len(), 1, "{:?}", side.done_rows);
    let _ = std::fs::remove_dir_all(&work);
}

/// F2: a press removes its event file only when it is one of ours, in our own `events` folder.
#[test]
fn a_press_removes_only_its_own_event_file() {
    let card = load_cards();
    let work = work_dir("event-own");
    for (n, at) in [
        "my-notes.txt",
        "4242-1.json",
        "press-state/boring-card-press/events/passport-scan.json",
        "press-state/other-folder/4242-1.json",
    ]
    .into_iter()
    .enumerate()
    {
        let mut s = find_scene(&card, "advice do");
        s.event_at = Some(at);
        let dir = work.join(n.to_string());
        let side = run_side(false, &s, &card, &dir);
        assert!(
            dir.join(at).exists(),
            "{at}: a file that is not ours was removed ({})",
            side.stderr
        );
    }
    // and one of ours is removed
    let mut s = find_scene(&card, "advice do");
    s.event_at = Some("press-state/boring-card-press/events/4242-1.json");
    let dir = work.join("ours");
    let _ = run_side(false, &s, &card, &dir);
    assert!(
        !dir.join(s.event_at.unwrap()).exists(),
        "our own file stayed"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// F3: a stuck row is given back only when the card still shows it as 「진행 중」; a row that
/// shows something else (pressed again, settled by another press) is not drawn over.
#[test]
fn a_row_that_is_no_longer_in_progress_is_not_given_back() {
    let card = load_cards();
    let work = work_dir("heal-notpending");
    let claims = own_dir(&work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    let stuck = claims.join(format!("press-{}-2", card.ts));
    std::fs::write(
        &stuck,
        claim_doc(json!({"heal": [sec("HEALED-ROW")], "settled": []})),
    )
    .unwrap();
    let drawn = claims.join(format!("press-{}-3.done", card.ts));
    std::fs::write(
        &drawn,
        claim_doc(json!({"heal": [], "settled": [sec("SETTLED-ROW")]})),
    )
    .unwrap();
    // the plain card: rows 2 and 3 show their buttons, not 「진행 중」
    let side = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    let bodies = written(&side);
    assert!(
        bodies
            .iter()
            .all(|b| !b.contains("HEALED-ROW") && !b.contains("SETTLED-ROW")),
        "a row that was not in progress was drawn over"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// F4: one dead press is recorded once, however many presses come together and find it.
#[test]
fn one_dead_press_is_recorded_once_by_presses_that_come_together() {
    let card = load_cards();
    for round in 0..3 {
        let work = work_dir(&format!("killed-once-{round}"));
        let events = own_dir(&work).join("events");
        let click = json!({"event_type": "block_action", "payload": {
            "type": "block_actions", "user": {"id": OWNER}, "user_id": OWNER,
            "message_ts": card.ts, "channel_id": CHANNEL,
            "actions": [{"action_id": "card:2:drop", "value": "x"}]}})
        .to_string();
        put_old(&events.join("4242-1.json"), &click, 1);
        let mut s = find_scene(&card, "advice do");
        s.also = vec![s.payload.clone(); 5];
        let side = run_side(false, &s, &card, &work);
        let killed = failed_events(&side)
            .into_iter()
            .filter(|r| stage_of(r) == "killed")
            .count();
        assert_eq!(killed, 1, "round {round}: recorded {killed} times");
        let _ = std::fs::remove_dir_all(&work);
    }
}

/// F5: a 더보기 whose page was posted but never recorded is not refused in silence: the owner
/// is told on the line, and the press leaves one failure record.
#[test]
fn a_more_press_whose_page_was_never_recorded_tells_the_owner() {
    let card = load_cards();
    let work = work_dir("more-unrecorded");
    let claims = own_dir(&work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    std::fs::write(claims.join(format!("more-{}-advice.done", card.ts)), "").unwrap();
    let side = run_side(false, &find_scene(&card, "more advice"), &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    assert_eq!(asked(&side, "/slack/chat.postMessage"), 0, "a page twice");
    let failed = failed_events(&side);
    assert_eq!(failed.len(), 1, "{failed:?} / {}", side.stderr);
    assert_eq!(stage_of(failed[0]), "more_unrecorded");
    let told = written(&side).iter().any(|b| {
        serde_json::from_str::<Value>(b)
            .unwrap()
            .to_string()
            .contains("확인")
    });
    assert!(told, "the owner was not told on the line");
    // the claim is given back with the notice
    assert!(
        !claims
            .join(format!("more-{}-advice.done", card.ts))
            .exists(),
        "the claim was kept: the button is a dead end"
    );
    // the second press posts the page and records it like any other press
    let again = run_side(false, &find_scene(&card, "more advice"), &card, &work);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_eq!(
        asked(&again, "/slack/chat.postMessage"),
        1,
        "{}",
        again.stderr
    );
    assert!(
        again
            .seen
            .iter()
            .any(|r| r.1 == "/events" && r.3.contains("\"card_more\"")),
        "the page was not recorded"
    );
    assert_eq!(
        failed_events(&again).len(),
        0,
        "{:?}",
        failed_events(&again)
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// F5: two presses racing right after the notice post the page once.
#[test]
fn two_presses_racing_after_the_unrecorded_notice_post_the_page_once() {
    let card = load_cards();
    let work = work_dir("more-unrecorded-race");
    let claims = own_dir(&work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    std::fs::write(claims.join(format!("more-{}-advice.done", card.ts)), "").unwrap();
    let scene = find_scene(&card, "more advice");
    let _ = run_side(false, &scene, &card, &work);
    let mut race = scene.clone();
    race.also = vec![race.payload.clone(); 3];
    let side = run_side(false, &race, &card, &work);
    assert_eq!(
        asked(&side, "/slack/chat.postMessage"),
        1,
        "{}",
        side.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// F6: a `.done` and a `.settled` claim of one row together: the `.done` is looked at first, so
/// the row is drawn settled instead of refused in silence.
#[test]
fn a_done_and_a_settled_claim_together_draw_the_row_settled() {
    let card = load_cards();
    let work = work_dir("done-and-settled");
    let claims = own_dir(&work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    std::fs::write(
        claims.join(format!("press-{}-1.done", card.ts)),
        claim_doc(json!({"heal": [], "settled": [sec("SETTLED-ROW")]})),
    )
    .unwrap();
    std::fs::write(claims.join(format!("press-{}-1.settled", card.ts)), "").unwrap();
    let side = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(asked(&side, "/consumption"), 0, "the effect ran again");
    assert!(
        written(&side).iter().any(|b| b.contains("SETTLED-ROW")),
        "the row was not drawn settled: {}",
        side.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// F7: an own folder that is itself a link is refused, and nothing is written behind it.
#[test]
fn an_own_folder_that_is_a_link_is_refused() {
    let card = load_cards();
    let work = work_dir("own-link");
    let behind = work.join("behind");
    std::fs::create_dir_all(&behind).unwrap();
    std::fs::create_dir_all(work.join("press-state")).unwrap();
    std::os::unix::fs::symlink(&behind, work.join("press-state/boring-card-press")).unwrap();
    let side = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(side.code, 1, "{}", side.stderr);
    let failed = failed_events(&side);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(stage_of(failed[0]), "state_dir");
    assert_eq!(
        std::fs::read_dir(&behind).unwrap().count(),
        0,
        "written behind a link"
    );
    assert_eq!(asked(&side, "/consumption"), 0);
    let _ = std::fs::remove_dir_all(&work);
}

/// F7: names that only look like ours (press-release.pdf, more-notes-2024, card-photo.lock) are
/// never removed, however old.
#[test]
fn files_that_only_look_like_ours_are_kept() {
    let card = load_cards();
    let work = work_dir("lookalike");
    let own = own_dir(&work);
    let kept = [
        own.join("claims/press-release.pdf"),
        own.join("claims/more-notes-2024"),
        own.join("claims/press-2024-report"),
        own.join("cards/card-photo.lock"),
    ];
    for f in &kept {
        put_old(f, "mine", 60);
    }
    let _ = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    for f in &kept {
        assert!(f.exists(), "{} was removed", f.display());
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// F9a: a claim that was renamed to `.done` by a press that is still running is not drawn over by
/// another press: the running press holds its lock.
#[test]
fn a_done_claim_a_running_press_holds_is_left_alone() {
    let card = load_cards();
    let work = work_dir("running-done");
    let claims = own_dir(&work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    let at = claims.join(format!("press-{}-1.done", card.ts));
    std::fs::write(
        &at,
        claim_doc(json!({"heal": [], "settled": [sec("SETTLED-ROW")]})),
    )
    .unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&at)
        .unwrap();
    held.lock().unwrap();
    let side = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(asked(&side, "/consumption"), 0);
    assert!(
        written(&side).iter().all(|b| !b.contains("SETTLED-ROW")),
        "a running press's row was drawn over"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&work);
}

/// F9b: a press that failed gives its claim back empty, so nobody mistakes it for a dead press.
#[test]
fn a_press_that_failed_leaves_its_claim_empty() {
    let card = load_cards();
    let work = work_dir("failed-empty");
    let side = run_side(
        false,
        &find_scene(&card, "engine refuses the consumption"),
        &card,
        &work,
    );
    assert_eq!(failed_events(&side).len(), 1, "{}", side.stderr);
    let claim = own_dir(&work)
        .join("claims")
        .join(format!("press-{}-3", card.ts));
    let text = std::fs::read_to_string(&claim).unwrap();
    assert!(
        claim_rows(&text, "settled").is_null(),
        "the failed press says its effects ran: {text}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// F9c, F9d: the next press does not draw over a row whose press is running (its claim is held)
/// or already settled (`.settled`), even when the card still shows 「진행 중」.
#[test]
fn a_held_claim_and_a_settled_claim_are_skipped_by_the_next_press() {
    let card = load_cards();
    let work = work_dir("heal-skips");
    let claims = own_dir(&work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    let held_at = claims.join(format!("press-{}-2", card.ts));
    std::fs::write(
        &held_at,
        claim_doc(json!({"heal": [sec("HEALED-ROW")], "settled": []})),
    )
    .unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&held_at)
        .unwrap();
    held.lock().unwrap();
    std::fs::write(
        claims.join(format!("press-{}-3.settled", card.ts)),
        claim_doc(json!({"heal": [sec("HEALED-ROW")], "settled": [sec("SETTLED-ROW")]})),
    )
    .unwrap();
    let mut s = find_scene(&card, "advice do");
    s.cards = Some(pending_card(&card, &[2, 3]));
    let side = run_side(false, &s, &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    let bodies = written(&side);
    assert!(
        bodies.iter().all(|b| !b.contains("HEALED-ROW")),
        "a held claim was healed"
    );
    assert!(
        bodies.iter().all(|b| !b.contains("SETTLED-ROW")),
        "a settled claim was drawn again"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&work);
}

// ───────────────── after the independent verification of #596 ─────────────────

fn stuck_claim(card: &Card, work: &Path, idx: i64) -> PathBuf {
    let claims = own_dir(work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    let at = claims.join(format!("press-{}-{idx}", card.ts));
    std::fs::write(
        &at,
        claim_doc(json!({"heal": [sec("HEALED-ROW")], "settled": []})),
    )
    .unwrap();
    at
}

/// A stuck row is recognised whatever the emoji's spelling (Slack gives colon form on a
/// re-read) and whatever language it was drawn in.
#[test]
fn a_stuck_row_is_recognised_in_every_spelling_and_language() {
    let card = load_cards();
    for (n, line) in [
        "⏳ 진행 중…",
        ":hourglass_flowing_sand: 진행 중…",
        "⏳ In progress…",
        ":hourglass_flowing_sand: In progress…",
        "⏳ 処理中…",
        ":hourglass_flowing_sand: 処理中…",
        "⏳진행 중…",
        "⏳ 진행 중...",
        ":hourglass_flowing_sand:진행 중...",
        "⏳\u{fe0f} In progress...",
    ]
    .into_iter()
    .enumerate()
    {
        let work = work_dir(&format!("spelling-{n}"));
        let at = stuck_claim(&card, &work, 2);
        let mut s = find_scene(&card, "advice do");
        s.cards = Some(pending_card_text(&card, &[2], line));
        let side = run_side(false, &s, &card, &work);
        assert!(
            written(&side).iter().any(|b| b.contains("HEALED-ROW")),
            "{line}: the stuck row was not given back ({})",
            side.stderr
        );
        assert!(at.exists(), "{line}: the claim file was removed");
        let _ = std::fs::remove_dir_all(&work);
    }
}

/// A saved row is never emptied or deleted because the card's state was not recognised.
#[test]
fn a_saved_row_is_never_emptied_for_a_state_that_was_not_recognised() {
    let card = load_cards();
    let work = work_dir("unrecognised");
    let at = stuck_claim(&card, &work, 2);
    let before = std::fs::read_to_string(&at).unwrap();
    let mut s = find_scene(&card, "advice do");
    s.cards = Some(pending_card_text(&card, &[2], "🤷 something nobody wrote"));
    let side = run_side(false, &s, &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    assert_eq!(std::fs::read_to_string(&at).unwrap(), before);
    assert!(written(&side).iter().all(|b| !b.contains("HEALED-ROW")));
    let _ = std::fs::remove_dir_all(&work);
}

/// Another row's pending line is not this row's: the row number counts.
#[test]
fn another_rows_pending_line_does_not_heal_this_row() {
    let card = load_cards();
    let work = work_dir("row-number");
    let at = stuck_claim(&card, &work, 2);
    let mut s = find_scene(&card, "advice do");
    s.cards = Some(pending_card(&card, &[3]));
    let side = run_side(false, &s, &card, &work);
    assert!(written(&side).iter().all(|b| !b.contains("HEALED-ROW")));
    assert!(std::fs::metadata(&at).unwrap().len() > 0);
    let _ = std::fs::remove_dir_all(&work);
}

/// A card that cannot be read is not drawn over, and the log says why.
#[test]
fn a_card_that_cannot_be_read_is_not_healed() {
    let card = load_cards();
    let work = work_dir("unreadable-heal");
    let at = stuck_claim(&card, &work, 2);
    let mut s = find_scene(&card, "advice do");
    s.cards = Some(pending_card(&card, &[2]));
    s.over.push((
        "GET",
        "/slack/conversations.history",
        Resp::Json(200, json!({"ok": false, "error": "ratelimited"})),
    ));
    let side = run_side(false, &s, &card, &work);
    assert!(
        side.stderr.contains("card unreadable"),
        "the log does not say the card was unreadable: {}",
        side.stderr
    );
    assert!(written(&side).iter().all(|b| !b.contains("HEALED-ROW")));
    assert!(std::fs::metadata(&at).unwrap().len() > 0);
    let _ = std::fs::remove_dir_all(&work);
}

/// An effect ran but its row was never drawn (the card's lock was not given): pressing another
/// row does not turn that `.done` into `.settled`; pressing the row again draws it settled. No
/// press is refused in silence.
#[test]
fn a_row_whose_effect_ran_but_was_never_drawn_is_drawn_by_its_next_press() {
    let card = load_cards();
    let work = work_dir("done-never-drawn");
    let mut first = find_scene(&card, "advice do");
    first.hold_forever = true;
    first.env = vec![("CARD_LOCK_WAIT", "0.4")];
    let one = run_side(false, &first, &card, &work);
    assert_eq!(asked(&one, "/consumption"), 1, "{}", one.stderr);
    assert_eq!(asked(&one, "/slack/chat.update"), 0);
    let other = run_side(false, &find_scene(&card, "review do, bare"), &card, &work);
    assert_eq!(other.code, 0, "{}", other.stderr);
    let claims = own_dir(&work).join("claims");
    assert!(
        claims.join(format!("press-{}-1.done", card.ts)).exists(),
        "the undrawn row's claim was turned into settled"
    );
    let again = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(asked(&again, "/consumption"), 0, "the effect ran again");
    assert!(
        asked(&again, "/slack/chat.update") >= 1,
        "the row was never drawn: {}",
        again.stderr
    );
    assert!(claims.join(format!("press-{}-1.settled", card.ts)).exists());
    let _ = std::fs::remove_dir_all(&work);
}

/// F8: the row a dead press leaves does not call itself a failure.
#[test]
fn the_row_a_dying_press_leaves_does_not_claim_a_failure() {
    let card = load_cards();
    let work = work_dir("dying-prefix");
    let mut s = find_scene(&card, "delegate, model agrees");
    s.model = None;
    s.failed_row = false;
    s.ollama = Some((
        200,
        json!({"model": "gemma4:12b", "message": {"role": "assistant", "content": "{}"}, "done": true}),
        3000,
    ));
    let (c2, w2) = (card.clone(), work.clone());
    let run = std::thread::spawn(move || run_side(false, &s, &c2, &w2));
    let claim = own_dir(&work)
        .join("claims")
        .join(format!("press-{}-3", card.ts));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut text = String::new();
    while std::time::Instant::now() < deadline {
        text = std::fs::read_to_string(&claim).unwrap_or_default();
        if !text.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = run.join();
    let heal = claim_rows(&text, "heal").to_string();
    assert!(!heal.contains('✕') && !heal.contains("실패"), "{heal}");
    assert!(heal.contains("이미 처리됐을 수도"), "{heal}");
    let _ = std::fs::remove_dir_all(&work);
}

/// F1: after `card_comment` / `card_unclear` is stored and the card's lock is not given, the end
/// record says the effect ran.
#[test]
fn a_stored_comment_or_unclear_is_not_called_not_run_when_the_lock_fails() {
    let card = load_cards();
    for name in [
        "comment submitted on a repair row",
        "unclear on a review row",
    ] {
        let work = work_dir("stored-lock");
        let mut s = find_scene(&card, name);
        s.hold_forever = true;
        s.env = vec![("CARD_LOCK_WAIT", "0.4")];
        let side = run_side(false, &s, &card, &work);
        let failed = failed_events(&side);
        assert_eq!(failed.len(), 1, "{name}: {failed:?} / {}", side.stderr);
        assert_eq!(stage_of(failed[0]), "card_lock", "{name}");
        assert!(
            failed[0].contains("effects done") && !failed[0].contains("not run"),
            "{name}: {}",
            failed[0]
        );
        let _ = std::fs::remove_dir_all(&work);
    }
}

/// A late press's notice must not take away the claim of a live [더보기] that took the dead
/// claim's place meanwhile.
#[test]
fn a_late_notice_leaves_the_claim_of_a_live_more_press() {
    let card = load_cards();
    let work = work_dir("late-notice");
    let claims = own_dir(&work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    let name = format!("more-{}-advice.done", card.ts);
    std::fs::write(claims.join(&name), "").unwrap();
    let mut s = find_scene(&card, "more advice");
    s.hold_lock = true;
    let swapped: &'static str = Box::leak(name.clone().into_boxed_str());
    s.swap_done = Some(swapped);
    let side = run_side(false, &s, &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    assert_eq!(
        std::fs::read_to_string(claims.join(&name)).ok().as_deref(),
        Some("live"),
        "the live press's claim was taken away"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// The notice is drawn before the claim is given back: a notice that could not be drawn keeps it.
#[test]
fn a_notice_that_could_not_be_drawn_keeps_the_claim() {
    let card = load_cards();
    let work = work_dir("notice-undrawn");
    let claims = own_dir(&work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    let at = claims.join(format!("more-{}-advice.done", card.ts));
    std::fs::write(&at, "").unwrap();
    let mut s = find_scene(&card, "more advice");
    s.over.push((
        "POST",
        "/slack/chat.update",
        Resp::Json(200, json!({"ok": false, "error": "boom"})),
    ));
    let _ = run_side(false, &s, &card, &work);
    assert!(at.exists(), "the claim was given back without a notice");
    let _ = std::fs::remove_dir_all(&work);
}

/// One dead press is recorded once even when the door is slow to take the record: the finder keeps
/// the file locked until the record is in and the file is gone.
#[test]
fn a_dead_press_is_recorded_once_while_the_door_is_slow() {
    let card = load_cards();
    let work = work_dir("killed-slow-door");
    let events = own_dir(&work).join("events");
    let click = json!({"event_type": "block_action", "payload": {
        "type": "block_actions", "user": {"id": OWNER}, "user_id": OWNER,
        "message_ts": card.ts, "channel_id": CHANNEL,
        "actions": [{"action_id": "card:2:drop", "value": "x"}]}})
    .to_string();
    put_old(&events.join("4242-1.json"), &click, 1);
    let mut s = find_scene(&card, "advice do");
    s.events_delay_ms = 700;
    s.also = vec![s.payload.clone(); 3];
    let side = run_side(false, &s, &card, &work);
    let killed = failed_events(&side)
        .into_iter()
        .filter(|r| stage_of(r) == "killed")
        .count();
    assert_eq!(killed, 1, "recorded {killed} times");
    let _ = std::fs::remove_dir_all(&work);
}

/// The default state folder (no `BORING_PRESS_STATE_DIR`) is refused when it is a link, like the
/// configured one.
#[test]
fn a_default_state_folder_that_is_a_link_is_refused() {
    let card = load_cards();
    let work = work_dir("default-link");
    let behind = work.join("behind");
    std::fs::create_dir_all(&behind).unwrap();
    std::fs::create_dir_all(work.join(".cache/oh-my-boring")).unwrap();
    std::os::unix::fs::symlink(&behind, work.join(".cache/oh-my-boring/card-press")).unwrap();
    let mut s = find_scene(&card, "advice do");
    s.env = vec![("BORING_PRESS_STATE_DIR", "")];
    let side = run_side(false, &s, &card, &work);
    assert_eq!(side.code, 1, "{}", side.stderr);
    assert_eq!(std::fs::read_dir(&behind).unwrap().count(), 0);
    assert_eq!(asked(&side, "/consumption"), 0);
    let _ = std::fs::remove_dir_all(&work);
}

// ───────────── the claim file is only appended to: a kill at each step of its writes ─────────────

/// What the press does next, after a press on row 1 was killed at `step` of its claim's writes.
/// Returns (the claim files left, the effect count of the killed press, the other-row press's
/// redraws as text, the effect count of a second press on row 1 afterwards).
fn after_kill(step: &str) -> (Vec<String>, usize, String, usize, String) {
    let card = load_cards();
    let work = work_dir(&format!("kill-{step}"));
    let mut dying = find_scene(&card, "advice do");
    dying.env = vec![(
        "PRESS_TEST_KILL_AT",
        Box::leak(step.to_owned().into_boxed_str()),
    )];
    let killed = run_side(false, &dying, &card, &work);
    assert_ne!(killed.code, 0, "{step}: the press was not killed");
    let claims = own_dir(&work).join("claims");
    let listed = |dir: &Path| {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    };
    let left = listed(&claims);
    let first_effects = asked(&killed, "/consumption");
    // another row is pressed; the card shows row 1 as the dead press left it: in progress
    let mut other = find_scene(&card, "review do, bare");
    other.cards = Some(pending_card(&card, &[1]));
    let o = run_side(false, &other, &card, &work);
    assert_eq!(o.code, 0, "{step}: {}", o.stderr);
    // (the bodies are escaped text: read them as JSON to compare words)
    let drawn = written(&o)
        .iter()
        .map(|b| {
            serde_json::from_str::<Value>(b).map_or_else(|_| (*b).to_owned(), |v| v.to_string())
        })
        .collect::<Vec<_>>()
        .join("\n");
    // the same row is pressed again
    let again = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    let after = listed(&claims);
    (
        left,
        first_effects,
        drawn,
        asked(&again, "/consumption"),
        after.join(" "),
    )
}

#[test]
fn a_kill_before_the_effect_leaves_a_heal_line_and_the_effect_runs_once() {
    let (left, first, drawn, again, _) = after_kill("heal");
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(first, 0);
    // the card never showed the row in progress in the dead press's world: nothing to give back
    let _ = drawn;
    assert_eq!(again, 1, "the row's press was refused or run twice");
}

/// The one window that cannot be closed: the effect ran, the settled line was not yet written.
/// The row is given back with the line that says so; a press on the row itself runs it again.
#[test]
fn a_kill_between_the_effect_and_the_settled_line_is_told_to_the_owner() {
    let (left, first, drawn, again, _) = after_kill("effect");
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(!left[0].contains(".done"), "{left:?}");
    assert_eq!(first, 1);
    assert!(drawn.contains("이미 처리됐을 수도"), "{drawn}");
    assert_eq!(again, 1, "a press on the row was refused");
}

#[test]
fn a_kill_after_the_settled_line_is_an_effect_that_ran() {
    for step in ["line", "rename"] {
        let (left, first, drawn, again, after) = after_kill(step);
        assert_eq!(left.len(), 1, "{step}: {left:?}");
        assert_eq!(first, 1, "{step}");
        assert!(
            !drawn.contains("이미 처리됐을 수도") && drawn.contains("✓ 채택"),
            "{step}: the settled row was not drawn: {drawn}"
        );
        assert_eq!(again, 0, "{step}: the effect ran twice");
        assert!(after.ends_with(".settled"), "{step}: {after}");
    }
}

#[test]
fn a_half_written_settled_line_is_not_there() {
    let (left, first, drawn, again, _) = after_kill("torn");
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(first, 1);
    assert!(drawn.contains("이미 처리됐을 수도"), "{drawn}");
    assert_eq!(again, 1);
}

/// The file is never cut: a press that ends without its effects leaves its heal line, and a second
/// press on the same row appends to it.
#[test]
fn a_claim_file_is_only_ever_appended_to() {
    let card = load_cards();
    let work = work_dir("append-only");
    let claim = own_dir(&work)
        .join("claims")
        .join(format!("press-{}-1", card.ts));
    let mut s = find_scene(&card, "advice do");
    s.env = vec![("PRESS_TEST_KILL_AT", "effect")];
    let _ = run_side(false, &s, &card, &work);
    let first = std::fs::read_to_string(&claim).unwrap();
    // the press that finds the dead one draws the notice and writes `ended`; the next one runs
    let _ = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    let second = std::fs::read_to_string(&claim).unwrap();
    assert!(second.starts_with(&first) && second.len() > first.len());
    let _ = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    let renamed = format!("{}.settled", claim.display());
    let last = std::fs::read_to_string(&renamed)
        .or_else(|_| std::fs::read_to_string(format!("{}.done", claim.display())))
        .unwrap();
    assert!(
        last.starts_with(&second),
        "the file was rewritten: {second:?} -> {last:?}"
    );
    assert!(last.len() > second.len());
    let _ = std::fs::remove_dir_all(&work);
}

/// A full disk: the settled line cannot be written, the rename to `.done` still says "ran".
#[test]
fn a_full_disk_leaves_the_rename_to_say_the_effect_ran() {
    let card = load_cards();
    let work = work_dir("full-disk-rename");
    let mut s = find_scene(&card, "advice do");
    s.env = vec![("PRESS_TEST_CLAIM_WRITE_FAILS", "1")];
    let first = run_side(false, &s, &card, &work);
    assert_eq!(asked(&first, "/consumption"), 1, "{}", first.stderr);
    let again = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(asked(&again, "/consumption"), 0, "the effect ran twice");
    let _ = std::fs::remove_dir_all(&work);
}

// ───────────── the `ended` line, the notice before a second run, the file as bytes ─────────────

fn plain_bodies(side: &Side) -> String {
    written(side)
        .iter()
        .map(|b| {
            serde_json::from_str::<Value>(b).map_or_else(|_| (*b).to_owned(), |v| v.to_string())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn kill_row_one_at(card: &Card, work: &Path, step: &'static str) {
    let mut dying = find_scene(card, "advice do");
    dying.env = vec![("PRESS_TEST_KILL_AT", step)];
    let killed = run_side(false, &dying, card, work);
    assert_ne!(killed.code, 0, "{step}: the press was not killed");
}

/// A press that finds a press that died half way on its row says so and does not run; the press
/// after that runs. So a second run always comes after a notice.
#[test]
fn a_press_that_finds_a_dead_press_draws_the_notice_and_the_next_one_runs() {
    let card = load_cards();
    for step in ["effect", "heal", "torn"] {
        let work = work_dir(&format!("notice-first-{step}"));
        kill_row_one_at(&card, &work, step);
        let meet = run_side(false, &find_scene(&card, "advice do"), &card, &work);
        assert_eq!(
            asked(&meet, "/consumption"),
            0,
            "{step}: ran before the notice"
        );
        assert!(
            plain_bodies(&meet).contains("이미 처리됐을 수도"),
            "{step}: no notice: {}",
            meet.stderr
        );
        let next = run_side(false, &find_scene(&card, "advice do"), &card, &work);
        assert_eq!(asked(&next, "/consumption"), 1, "{step}: {}", next.stderr);
        let _ = std::fs::remove_dir_all(&work);
    }
}

/// Several presses of the row at once, after a death: none runs before the notice is drawn.
#[test]
fn presses_that_come_together_after_a_death_run_only_after_the_notice() {
    let card = load_cards();
    let work = work_dir("notice-together");
    kill_row_one_at(&card, &work, "effect");
    let mut s = find_scene(&card, "advice do");
    s.also = vec![s.payload.clone(); 3];
    let side = run_side(false, &s, &card, &work);
    let first_run = side.seen.iter().position(|r| r.1 == "/consumption");
    let first_notice = side.seen.iter().position(|r| {
        r.1 == "/slack/chat.update" && {
            let t = serde_json::from_str::<Value>(&r.3)
                .map(|v| v.to_string())
                .unwrap_or_default();
            t.contains("이미 처리됐을 수도")
        }
    });
    assert!(first_notice.is_some(), "no notice drawn: {}", side.stderr);
    if let Some(run) = first_run {
        assert!(first_notice < Some(run), "an effect ran before the notice");
    }
    assert!(asked(&side, "/consumption") <= 1, "{}", side.stderr);
    let _ = std::fs::remove_dir_all(&work);
}

/// The notice cannot be followed by `ended` (a full disk): the file goes instead, so the next press
/// runs. It does not draw the notice again and again.
#[test]
fn a_full_disk_does_not_keep_the_notice_for_ever() {
    let card = load_cards();
    let work = work_dir("notice-full-disk");
    kill_row_one_at(&card, &work, "effect");
    let mut s = find_scene(&card, "advice do");
    s.env = vec![("PRESS_TEST_ENDED_FAILS", "1")];
    let meet = run_side(false, &s, &card, &work);
    assert_eq!(asked(&meet, "/consumption"), 0);
    let next = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(
        asked(&next, "/consumption"),
        1,
        "the notice came again: {}",
        next.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A press that ended without its effects leaves `ended`: the press of another row does not read
/// the card for it nor hold it.
#[test]
fn an_ended_claim_is_not_read_for_in_another_presss_heal() {
    let card = load_cards();
    // 0: no claim of row 3 · 1: row 3's press failed and ended · 2: the same file without its
    // `ended` line (a press that died half way)
    let reads = |claim: u8| {
        let work = work_dir("ended-no-read");
        if claim > 0 {
            let failed = run_side(
                false,
                &find_scene(&card, "engine refuses the consumption"),
                &card,
                &work,
            );
            assert_eq!(failed_events(&failed).len(), 1);
            let at = own_dir(&work)
                .join("claims")
                .join(format!("press-{}-3", card.ts));
            let text = std::fs::read_to_string(&at).unwrap();
            assert!(text.contains("\"ended\""), "{text}");
            if claim == 2 {
                let kept = text
                    .lines()
                    .filter(|l| !l.contains("\"ended\""))
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n";
                assert!(kept.len() < text.len());
                std::fs::write(&at, kept).unwrap();
            }
        }
        let mut s = find_scene(&card, "advice do");
        s.cards = Some(pending_card(&card, &[3]));
        let side = run_side(false, &s, &card, &work);
        // (the read carries a query string: `asked` matches whole paths only, and counted 0)
        let n = side
            .seen
            .iter()
            .filter(|r| r.1.starts_with("/slack/conversations.history"))
            .count();
        let _ = std::fs::remove_dir_all(&work);
        n
    };
    let (none, ended, dead) = (reads(0), reads(1), reads(2));
    assert!(
        dead > ended,
        "the control reads no more than the ended one: none {none}, ended {ended}, dead {dead}"
    );
    assert_eq!(ended, none, "a Slack read for a claim that had ended");
}

/// A press whose effect failed and whose failure row could not be drawn either leaves the row in
/// progress on the card: its claim is not ended, so the next press draws the notice (and does not
/// run), instead of the row staying "in progress" for good.
#[test]
fn a_failure_that_could_not_be_drawn_is_not_ended_and_the_next_press_draws_the_notice() {
    let card = load_cards();
    let work = work_dir("failed-undrawn");
    let mut s = find_scene(&card, "engine refuses the consumption");
    s.over.push((
        "POST",
        "/slack/chat.update",
        Resp::Json(200, json!({"ok": false, "error": "boom"})),
    ));
    let first = run_side(false, &s, &card, &work);
    assert_eq!(asked(&first, "/consumption"), 1, "{}", first.stderr);
    let claim = own_dir(&work)
        .join("claims")
        .join(format!("press-{}-3", card.ts));
    let text = std::fs::read_to_string(&claim).unwrap();
    assert!(
        !text.contains("\"ended\""),
        "ended after a failure nobody saw: {text}"
    );
    let next = run_side(
        false,
        &find_scene(&card, "engine refuses the consumption"),
        &card,
        &work,
    );
    assert_eq!(
        asked(&next, "/consumption"),
        0,
        "ran before the notice: {}",
        next.stderr
    );
    assert!(
        plain_bodies(&next).contains("이미 처리됐을 수도"),
        "no notice: {}",
        next.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// How many times a press wrote a row of this event (`/events` posts whose body names it).
fn wrote_event(side: &Side, event: &str) -> usize {
    side.seen
        .iter()
        .filter(|r| r.0 == "POST" && r.1 == "/events" && r.3.contains(event))
        .count()
}

/// A press whose first effect was applied and whose second failed (an advice press writes its
/// `card_verdict` row, then the consumption) does not end its claim: the effect that ran must not
/// run again. The next press draws the notice and runs no effect.
#[test]
fn a_press_that_failed_after_an_effect_ran_is_not_ended_and_the_next_press_draws_the_notice() {
    let card = load_cards();
    let work = work_dir("failed-partial");
    let mut s = find_scene(&card, "advice do");
    s.over.push((
        "POST",
        "/consumption",
        Resp::Json(500, json!({"detail": "down"})),
    ));
    let first = run_side(false, &s, &card, &work);
    assert_eq!(asked(&first, "/consumption"), 1, "{}", first.stderr);
    assert_eq!(wrote_event(&first, "card_verdict"), 1, "{}", first.stderr);
    let claim = own_dir(&work)
        .join("claims")
        .join(format!("press-{}-1", card.ts));
    let text = std::fs::read_to_string(&claim).unwrap();
    assert!(
        !text.contains("\"ended\""),
        "ended after an effect had run: {text}"
    );
    let next = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(
        asked(&next, "/consumption"),
        0,
        "ran again: {}",
        next.stderr
    );
    assert_eq!(
        wrote_event(&next, "card_verdict"),
        0,
        "the effect that ran was written twice: {}",
        next.stderr
    );
    assert!(
        plain_bodies(&next).contains("이미 처리됐을 수도"),
        "no notice: {}",
        next.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// The control: the first effect fails, nothing was applied, so the claim ends and the next press
/// runs the effects again.
#[test]
fn a_press_whose_first_effect_failed_is_ended_and_the_next_press_runs_again() {
    let card = load_cards();
    let work = work_dir("failed-first");
    let s = find_scene(&card, "engine refuses the consumption");
    let first = run_side(false, &s, &card, &work);
    assert_eq!(asked(&first, "/consumption"), 1, "{}", first.stderr);
    let claim = own_dir(&work)
        .join("claims")
        .join(format!("press-{}-3", card.ts));
    let text = std::fs::read_to_string(&claim).unwrap();
    assert!(text.contains("\"ended\""), "not ended: {text}");
    let next = run_side(false, &s, &card, &work);
    assert_eq!(
        asked(&next, "/consumption"),
        1,
        "did not run again: {}",
        next.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A delegate press whose model could not answer, and whose failure row could not be drawn, is not
/// ended either: the row stays "in progress", the next press draws the notice.
#[test]
fn a_delegation_failure_that_could_not_be_drawn_is_not_ended() {
    let card = load_cards();
    let work = work_dir("delegation-undrawn");
    let mut s = find_scene(&card, "delegate, model agrees");
    s.events.clear(); // no 제안 사건: the delegation fails
    s.over.push((
        "POST",
        "/slack/chat.update",
        Resp::Json(200, json!({"ok": false, "error": "boom"})),
    ));
    let first = run_side(false, &s, &card, &work);
    assert!(!failed_events(&first).is_empty(), "{}", first.stderr);
    let claims = own_dir(&work).join("claims");
    let mut seen = 0;
    for entry in std::fs::read_dir(&claims).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        seen += 1;
        assert!(
            !text.contains("\"ended\""),
            "ended after a failure nobody saw: {text}"
        );
    }
    assert_eq!(seen, 1, "one claim expected in {claims:?}");
    let _ = std::fs::remove_dir_all(&work);
}

/// A press that finds a dead press while the card cannot be read still draws the notice, on the
/// card the click carried, and does not run. It does not end silently.
#[test]
fn a_dead_press_is_told_even_when_the_card_cannot_be_read() {
    let card = load_cards();
    let work = work_dir("dead-unreadable");
    kill_row_one_at(&card, &work, "effect");
    let mut s = find_scene(&card, "advice do");
    s.over.push((
        "GET",
        "/slack/conversations.history",
        Resp::Json(200, json!({"ok": false, "error": "ratelimited"})),
    ));
    let meet = run_side(false, &s, &card, &work);
    assert_eq!(asked(&meet, "/consumption"), 0, "{}", meet.stderr);
    assert!(
        plain_bodies(&meet).contains("이미 처리됐을 수도"),
        "ended without a word: {}",
        meet.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// Probe 1 of the verification as a scene: a row whose press failed, then a press of another row
/// whose card read is slow, and the failed row pressed meanwhile. It is not dropped.
#[test]
fn a_press_on_a_failed_row_is_not_dropped_while_another_rows_press_reads_the_card() {
    let card = load_cards();
    let work = work_dir("probe-one");
    let failed = run_side(
        false,
        &find_scene(&card, "engine refuses the consumption"),
        &card,
        &work,
    );
    assert_eq!(failed_events(&failed).len(), 1);
    let mut s = find_scene(&card, "advice do");
    s.history_delay_ms = 600;
    // row 3 is pressed while row 1's press is in its closing card read (its first read takes 600 ms,
    // then the effect, then this one: it is under way from about 1250 ms on, with the fake)
    s.also_delay_ms = 1500;
    s.also = vec![find_scene(&card, "review do, bare").payload];
    let side = run_side(false, &s, &card, &work);
    assert_eq!(
        asked(&side, "/consumption"),
        2,
        "a press was dropped: {}",
        side.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// `heal` keeps the claim it draws for until it is done: a press that reads the card meanwhile
/// finds the file locked.
#[test]
fn heal_holds_the_claim_of_the_row_it_draws_for() {
    let card = load_cards();
    let work = work_dir("heal-holds");
    kill_row_one_at(&card, &work, "effect");
    let claim = own_dir(&work)
        .join("claims")
        .join(format!("press-{}-1", card.ts));
    let held = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let poller = {
        let (held, stop, claim) = (held.clone(), stop.clone(), claim.clone());
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                if let Ok(f) = std::fs::File::open(&claim)
                    && f.try_lock_shared().is_err()
                {
                    held.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        })
    };
    let mut s = find_scene(&card, "review do, bare");
    s.cards = Some(pending_card(&card, &[1]));
    s.history_delay_ms = 700;
    let side = run_side(false, &s, &card, &work);
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = poller.join();
    assert_eq!(side.code, 0, "{}", side.stderr);
    assert!(
        held.load(std::sync::atomic::Ordering::SeqCst),
        "the claim was not held while the card was read"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A `.done` file nobody may write to is still read: the row is drawn (it was in a92d53a).
#[test]
fn a_read_only_done_claim_still_draws_the_row() {
    use std::os::unix::fs::PermissionsExt as _;
    let card = load_cards();
    let work = work_dir("read-only-done");
    let claims = own_dir(&work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    let at = claims.join(format!("press-{}-1.done", card.ts));
    std::fs::write(
        &at,
        claim_doc(json!({"heal": [], "settled": [sec("SETTLED-ROW")]})),
    )
    .unwrap();
    std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o444)).unwrap();
    let side = run_side(false, &find_scene(&card, "advice do"), &card, &work);
    assert_eq!(asked(&side, "/consumption"), 0, "the effect ran again");
    assert!(
        written(&side).iter().any(|b| b.contains("SETTLED-ROW")),
        "the row was refused without a word: {}",
        side.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A merge whose row the door settles itself is `.settled` at once, not left at `.done`.
#[test]
fn a_merge_row_the_door_settles_is_not_left_at_done() {
    let card = load_cards();
    let work = work_dir("merge-settled");
    let side = run_side(false, &find_scene(&card, "repair do, bare"), &card, &work);
    assert_eq!(side.code, 0, "{}", side.stderr);
    let claims = std::fs::read_dir(own_dir(&work).join("claims"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(
        claims.iter().all(|c| !c.contains(".done")),
        "left at .done: {claims:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A [더보기] whose page was recorded as sent is drawn from the `.done` it took over, and that
/// claim is then `.settled`.
#[test]
fn a_more_press_that_took_over_a_done_claim_settles_it() {
    let card = load_cards();
    let work = work_dir("more-takeover-settled");
    let claims = own_dir(&work).join("claims");
    std::fs::create_dir_all(&claims).unwrap();
    let at = claims.join(format!("more-{}-advice.done", card.ts));
    std::fs::write(&at, "").unwrap();
    let mut s = find_scene(&card, "more advice");
    s.events = vec![(
        "card_more",
        vec![
            json!({"id": 1, "observed_at": "2026-09-21T13:00:00+00:00", "attributes": {
            "card_ts": card.ts, "lane": "advice", "n": 2, "ts": "1790000100.000200"}}),
        ],
    )];
    let side = run_side(false, &s, &card, &work);
    assert_eq!(
        asked(&side, "/slack/chat.postMessage"),
        0,
        "{}",
        side.stderr
    );
    assert!(
        claims
            .join(format!("more-{}-advice.settled", card.ts))
            .exists()
            && !at.exists(),
        "not settled: {}",
        side.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}
