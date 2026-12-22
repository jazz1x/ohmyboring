//! `drudge card morning --render-only` against `CARD_RENDER_ONLY=1 agents/slack/card.py` — same
//! door, same vault, same clock.
//!
//! Every case builds a shared world (a vault of notes, an optional `boring.json`) and starts a
//! fake door. The Python script and the Rust card run against it in turn with the clock pinned.
//! Compared: stdout bytes (the one JSON line: `card_chars`, `fit`, `left_out_rows` and every block,
//! key order and all), the exit code, every request the door saw (method, path and query,
//! content-type, body bytes, in order), stderr by its line prefixes (the tail of a transport error
//! is the HTTP library's own wording), and that neither side wrote an event. The scenes are
//! `agents/slack/test_card_graph.py`'s render-only ones plus the ways a door, a vault note, a
//! stored row or a config can go wrong that its mocks do not reach.
//!
//! Python is `$MORNING_RENDER_PARITY_PYTHON`, else the checkout's `.venv/bin/python`, else
//! `python3`; it needs the repo's dependencies. A python that cannot start or cannot import `card`
//! is a red test, naming the module, never a skip. No case talks to a real door, Ollama or Slack:
//! both sides are pointed at a fake through `BORING_DOOR_URL`, and what is not loopback goes to a
//! proxy that nobody listens on.
//!
//! Render-only has no `except`: where the posting run would refuse (exit 3) both sides die (exit 1,
//! a traceback in Python, one `[card]` line in Rust). Those scenes compare the exit code and that
//! the Rust message is the text Python's traceback carries.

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

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/morning_render_parity")
}

fn python() -> String {
    if let Ok(p) = std::env::var("MORNING_RENDER_PARITY_PYTHON") {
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
                "import sys; sys.path.insert(0, sys.argv[1]); import card, sitecustomize; print(sitecustomize.__file__)",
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

/// What the fake door answers.
#[derive(Clone)]
enum Resp {
    Json(u16, Value),
    Raw(u16, Vec<u8>),
    /// Read the request and close the socket without a word.
    Abort,
}

/// A door answer that goes before the defaults: the first whose method and path match and whose
/// target-plus-body contains `needle` wins.
#[derive(Clone)]
struct Over {
    method: &'static str,
    path: &'static str,
    needle: String,
    resp: Resp,
}

#[derive(Clone, Copy, PartialEq)]
enum Vault {
    Notes,
    Missing,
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

/// What a scene claims about the card the Rust side drew (so a world that stopped exercising the
/// scene is a red test, not two sides agreeing on nothing).
#[derive(Clone)]
enum Expect {
    Has(&'static str),
    Lacks(&'static str),
    Fit(&'static str, i64),
    LeftOut(usize),
    Blocks(usize),
    Stderr(&'static str),
}

#[derive(Clone)]
struct Case {
    name: String,
    over: Vec<Over>,
    projects: Vec<&'static str>,
    /// (project, register name, the door's answer)
    registers: Vec<(&'static str, &'static str, Value)>,
    claims: Vec<(String, String)>,
    approved: Vec<Value>,
    /// (event name, entries)
    events: Vec<(&'static str, Vec<Value>)>,
    split: Value,
    concept: Value,
    vault_kind: Vault,
    notes: Vec<(String, String)>,
    config: Option<Vec<u8>>,
    door_env: DoorEnv,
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
const R1: &str = "/vault/wiki/wiki-00000000101.md";
const R2: &str = "/vault/wiki/wiki-00000000102.md";
const R3: &str = "/vault/wiki/wiki-00000000103.md";
const R4: &str = "/vault/wiki/wiki-00000000104.md";
const R5: &str = "/vault/wiki/wiki-00000000105.md";
/// Today in KST (the pinned clock reads 2026-10-06 12:00 there).
const TODAY_AT: &str = "2026-10-06T01:00:00+00:00";
const YESTERDAY_AT: &str = "2026-10-05T01:00:00+00:00";
const CARD_TS: &str = "1790000000.000100";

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

/// The card the world draws: every lane has rows, every extra the card carries is there.
fn base() -> Case {
    let held_off = ev(TODAY_AT, &json!({"subject": "일정", "kind": "subject"}));
    let _ = held_off;
    Case {
        name: String::new(),
        over: Vec::new(),
        projects: vec!["alpha"],
        registers: vec![(
            "alpha",
            "risks",
            json!({"answer": "위험 목록", "sources": [SUBJECT_A]}),
        )],
        claims: vec![(SUBJECT_A.to_owned(), NOTE_A.to_owned())],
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
                vec![
                    posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT),
                    posted("1780000000.000100", 0, NOTE_C, "alpha", YESTERDAY_AT),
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
        vault_kind: Vault::Notes,
        notes: default_notes(),
        config: Some(br#"{"note_lang": "ko"}"#.to_vec()),
        door_env: DoorEnv::Set,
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

/// A run both sides die in (render-only has no `except`): exit 1.
fn dies(name: &str, how: Crash, tweak: impl FnOnce(&mut Case)) -> Case {
    sc(name, |c| {
        c.exit = 1;
        c.crash = how;
        tweak(c);
    })
}

fn with(name: &str, expect: Vec<Expect>, tweak: impl FnOnce(&mut Case)) -> Case {
    sc(name, |c| {
        c.expect = expect;
        tweak(c);
    })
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

/// The world with nothing in it: no registers, no approvals, no events, no repairs.
fn empty(c: &mut Case) {
    c.registers.clear();
    c.claims.clear();
    c.approved.clear();
    c.events.clear();
    c.split = json!({"groups": [], "total_groups": 0});
    c.concept = json!({"groups": [], "total_groups": 0});
}

fn config(c: &mut Case, text: &str) {
    c.config = Some(text.as_bytes().to_vec());
}

// ───────────────────────── the scenes ─────────────────────────

fn scenes() -> Vec<Case> {
    let mut cases = Vec::new();
    cases.extend(environment_scenes());
    cases.extend(empty_scenes());
    cases.extend(repair_scenes());
    cases.extend(repair_failure_scenes());
    cases.extend(review_scenes());
    cases.extend(vault_scenes());
    cases.extend(score_scenes());
    cases.extend(posted_scenes());
    cases.extend(link_scenes());
    cases.extend(quote_scenes());
    cases.extend(polish_scenes());
    cases.extend(fit_scenes());
    cases.extend(door_scenes());
    cases
}

fn environment_scenes() -> Vec<Case> {
    vec![
        with(
            "rich-card-ko",
            vec![
                Expect::Has("오늘 할 일"),
                Expect::Has("배포 점검"),
                Expect::Has("어제 7건을 합쳤어요"),
                Expect::LeftOut(0),
            ],
            |_| {},
        ),
        with("lang-en", vec![Expect::Has("Today's picks")], |c| {
            config(c, r#"{"note_lang": "en"}"#);
        }),
        with("lang-ja", vec![Expect::Has("今日")], |c| {
            config(c, r#"{"note_lang": "ja"}"#);
        }),
        with(
            "lang-default-is-english",
            vec![Expect::Has("Today's picks")],
            |c| {
                c.config = None;
            },
        ),
        with(
            "lang-unknown-reads-as-english",
            vec![Expect::Has("Today's picks")],
            |c| {
                config(c, r#"{"note_lang": "fr"}"#);
            },
        ),
        with(
            "lang-not-text-reads-as-english",
            vec![Expect::Has("Today's picks")],
            |c| {
                config(c, r#"{"note_lang": 5}"#);
            },
        ),
        with(
            "lang-empty-reads-as-english",
            vec![Expect::Has("Today's picks")],
            |c| {
                config(c, r#"{"note_lang": ""}"#);
            },
        ),
        with(
            "config-not-json",
            vec![
                Expect::Has("Today's picks"),
                Expect::Stderr("[boring_config]"),
            ],
            |c| config(c, "{\"note_lang\": "),
        ),
        sc("door-env-missing", |c| {
            c.door_env = DoorEnv::Missing;
            c.exit = 2;
        }),
        sc("door-env-empty", |c| {
            c.door_env = DoorEnv::Empty;
            c.exit = 2;
        }),
        dies("door-trailing-slash", Crash::With("//events"), |c| {
            c.door_env = DoorEnv::Slash;
        }),
        dies("door-dead", Crash::With("event=repair_reviewed"), |c| {
            c.door_env = DoorEnv::Dead;
        }),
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
            "float-env-repair-timeout",
            Crash::With("could not convert string to float: 'y'"),
            |c| c.env.push(("CARD_REPAIR_TIMEOUT", "y".to_owned())),
        ),
        dies(
            "float-env-is-read-before-the-door-check",
            Crash::With("could not convert string to float: 'abc'"),
            |c| {
                c.door_env = DoorEnv::Missing;
                c.env.push(("CARD_ENGINE_TIMEOUT", "abc".to_owned()));
            },
        ),
        sc("float-env-valid", |c| {
            c.env.push(("CARD_ANSWERABLE_HOURS", " 30 ".to_owned()));
            c.env.push(("CARD_ENGINE_TIMEOUT", "12.5".to_owned()));
        }),
    ]
}

fn empty_scenes() -> Vec<Case> {
    vec![
        with(
            "all-lanes-empty",
            vec![Expect::Blocks(2), Expect::LeftOut(0)],
            empty,
        ),
        with(
            "only-merged-yesterday-shows-the-lanes",
            vec![Expect::Has("어제 5건을 합쳤어요")],
            |c| {
                empty(c);
                put(
                    c,
                    "subject_merged",
                    vec![ev(TODAY_AT, &json!({"deleted_rows": 5}))],
                );
            },
        ),
        with(
            "merged-zero-rows-is-not-absent",
            vec![Expect::Has("어제 0건을 합쳤어요")],
            |c| {
                empty(c);
                put(
                    c,
                    "subject_merged",
                    vec![ev(TODAY_AT, &json!({"deleted_rows": 0}))],
                );
            },
        ),
        with(
            "merged-entry-without-attributes-counts-zero",
            vec![Expect::Has("어제 0건을 합쳤어요")],
            |c| {
                empty(c);
                put(
                    c,
                    "subject_merged",
                    vec![
                        json!({"id": 1, "observed_at": TODAY_AT}),
                        ev(TODAY_AT, &json!(null)),
                    ],
                );
            },
        ),
        with(
            "merged-yesterday-absent",
            vec![Expect::Lacks("어제 합친"), Expect::LeftOut(0)],
            |c| {
                put(c, "subject_merged", vec![]);
            },
        ),
        with(
            "merged-deleted-rows-as-float",
            vec![Expect::Has("어제 7건을 합쳤어요")],
            |c| {
                put(
                    c,
                    "subject_merged",
                    vec![
                        ev(TODAY_AT, &json!({"deleted_rows": 3.9})),
                        ev(TODAY_AT, &json!({"deleted_rows": true})),
                        ev(TODAY_AT, &json!({"deleted_rows": 3})),
                    ],
                );
            },
        ),
        dies("merged-deleted-rows-not-a-number", Crash::Same, |c| {
            put(
                c,
                "subject_merged",
                vec![ev(TODAY_AT, &json!({"deleted_rows": "many"}))],
            );
        }),
        with(
            "repairs-total-only",
            vec![Expect::Has("철자가 갈린 이름 9개가 남았어요")],
            |c| {
                empty(c);
                c.split = json!({"groups": [], "total_groups": 9});
            },
        ),
    ]
}

/// The door's concept answer once it offers the one-press batch: `(name, plural_only)` groups
/// plus `plural_batch`.
fn batch_payload(groups: &[(&str, bool)]) -> Value {
    let groups: Vec<Value> = groups
        .iter()
        .map(|(name, plural_only)| {
            json!({"subject": name, "variants": [name, format!("{name}s")], "rows": 4, "notes": 3,
                "canonical": name, "members": [name, format!("{name}s")], "plural_only": plural_only})
        })
        .collect();
    json!({"groups": groups, "total_groups": groups.len(),
        "plural_batch": {"bundles": 192, "notes": 640, "examples": [
            {"to": "handoff", "from": ["handoffs"]},
            {"to": "test", "from": ["tests", "testes"]}]}})
}

fn judged_groups(n: usize) -> (Value, Vec<Value>) {
    let mut groups = Vec::new();
    let mut judgments = Vec::new();
    for i in 0..n {
        let subject = format!("주제 {i}");
        let variants = [subject.clone(), format!("주제{i}")];
        groups.push(group(
            &subject,
            &[&variants[0], &variants[1]],
            100 + i as i64,
            2,
        ));
        judgments.push(judged(&subject, &[&variants[0], &variants[1]], "same_name"));
    }
    (json!({"groups": groups, "total_groups": n}), judgments)
}

fn repair_scenes() -> Vec<Case> {
    vec![
        with(
            "repairs-over-limit-with-concept-takes-two-plus-one",
            vec![
                Expect::Has("주제 0"),
                Expect::Has("주제 1"),
                Expect::Lacks("주제 2"),
                Expect::Has("deploy"),
            ],
            |c| {
                let (split, judgments) = judged_groups(5);
                c.split = split;
                put(c, "repair_judged", judgments);
            },
        ),
        with(
            "repairs-over-limit-without-concept-takes-three",
            vec![Expect::Has("주제 2"), Expect::Lacks("주제 3")],
            |c| {
                let (split, judgments) = judged_groups(5);
                c.split = split;
                c.concept = json!({"groups": [], "total_groups": 0});
                put(c, "repair_judged", judgments);
            },
        ),
        with(
            "concept-repair-alone",
            vec![Expect::Has("deploy"), Expect::Has("`deploys`, `deploying`")],
            |c| {
                c.split = json!({"groups": [], "total_groups": 0});
            },
        ),
        with(
            "concept-groups-only-the-first-rides",
            vec![Expect::Has("alpha-name"), Expect::Lacks("beta-name")],
            |c| {
                c.concept = json!({"groups": [
                    {"subject": "alpha-name", "variants": ["alpha-name", "alpha-names"], "rows": 0, "notes": 2},
                    {"subject": "beta-name", "variants": ["beta-name", "beta-names"], "rows": 0, "notes": 9}],
                    "total_groups": 2});
            },
        ),
        // C-MERGE-BATCH1: a door that offers the one-press batch. The batch row stands first, the
        // plural-only bundles are never rows of their own, and three of the others ride under it.
        with(
            "batch-row-first-then-three-of-the-rest",
            vec![
                Expect::Has("복수형만 다른 개념 이름 한꺼번에 합치기"),
                Expect::Has("복수형만 다른 192묶음을 단수형 이름으로"),
                Expect::Has("노트 640개"),
                Expect::Has("`handoffs → handoff`"),
                Expect::Has("`tests, testes → test`"),
                Expect::Has("`rest-a`"),
                Expect::Has("`rest-c`"),
                Expect::Lacks("rest-d"),
                Expect::Lacks("plural-only-name"),
            ],
            |c| {
                c.split = json!({"groups": [], "total_groups": 0});
                c.concept = batch_payload(&[
                    ("plural-only-name", true),
                    ("rest-a", false),
                    ("rest-b", false),
                    ("rest-c", false),
                    ("rest-d", false),
                ]);
            },
        ),
        with(
            "batch-row-alone",
            vec![Expect::Has("복수형만 다른 개념 이름 한꺼번에 합치기")],
            |c| {
                c.split = json!({"groups": [], "total_groups": 0});
                c.concept = batch_payload(&[("plural-only-name", true)]);
            },
        ),
        with(
            "batch-with-split-subjects-keeps-one-slot-for-the-concept-lane",
            vec![
                Expect::Has("주제 0"),
                Expect::Has("주제 1"),
                Expect::Lacks("주제 2"),
                Expect::Has("복수형만 다른 개념 이름 한꺼번에 합치기"),
                Expect::Has("`rest-a`"),
            ],
            |c| {
                let (split, judgments) = judged_groups(5);
                c.split = split;
                c.concept = batch_payload(&[("rest-a", false), ("rest-b", false)]);
                put(c, "repair_judged", judgments);
            },
        ),
        with(
            "no-plural-bundle-left-means-no-batch-row",
            vec![Expect::Lacks("한꺼번에"), Expect::Has("`rest-a`")],
            |c| {
                c.split = json!({"groups": [], "total_groups": 0});
                let mut payload = batch_payload(&[("rest-a", false)]);
                payload["plural_batch"]["bundles"] = json!(0);
                c.concept = payload;
            },
        ),
        with(
            "a-held-batch-stays-off",
            vec![Expect::Lacks("한꺼번에"), Expect::Has("`rest-a`")],
            |c| {
                c.split = json!({"groups": [], "total_groups": 0});
                c.concept = batch_payload(&[("rest-a", false)]);
                put(
                    c,
                    "repair_reviewed",
                    vec![ev(
                        TODAY_AT,
                        &json!({"subject": "concept-plural-batch", "kind": "concept-plural"}),
                    )],
                );
            },
        ),
        with(
            "a-door-with-the-batch-key-null-is-an-old-door",
            vec![Expect::Lacks("한꺼번에"), Expect::Has("alpha-name")],
            |c| {
                c.split = json!({"groups": [], "total_groups": 0});
                c.concept = json!({"groups": [
                    {"subject": "alpha-name", "variants": ["alpha-name", "alpha-names"], "rows": 0, "notes": 2}],
                    "total_groups": 1, "plural_batch": null});
            },
        ),
        with(
            "held-claim-subject-is-skipped",
            vec![Expect::Lacks("배포점검")],
            |c| {
                put(
                    c,
                    "repair_reviewed",
                    vec![ev(TODAY_AT, &json!({"subject": "배포 점검"}))],
                );
            },
        ),
        // C-CARD-POLISH1 W7: the owner's comment on a repair row rests the group too.
        with(
            "polish-an-owner-comment-rests-the-group",
            vec![Expect::Lacks("배포점검")],
            |c| {
                put(
                    c,
                    "card_comment",
                    vec![ev(
                        TODAY_AT,
                        &json!({"judge": "owner", "lane": "repair", "subject": "배포 점검",
                            "text": "합치지 마세요"}),
                    )],
                );
            },
        ),
        with(
            "polish-a-comment-from-another-hand-or-lane-does-not-rest-the-group",
            vec![Expect::Has("배포점검")],
            |c| {
                put(
                    c,
                    "card_comment",
                    vec![
                        ev(
                            TODAY_AT,
                            &json!({"judge": "agent:x", "lane": "repair", "subject": "배포 점검",
                                "text": "x"}),
                        ),
                        ev(
                            TODAY_AT,
                            &json!({"judge": "owner", "lane": "review", "subject": "배포 점검",
                                "text": "x"}),
                        ),
                    ],
                );
            },
        ),
        dies(
            "polish-a-repair-comment-without-a-subject",
            Crash::Same,
            |c| {
                put(
                    c,
                    "card_comment",
                    vec![ev(
                        TODAY_AT,
                        &json!({"judge": "owner", "lane": "repair", "text": "x"}),
                    )],
                );
            },
        ),
        // the group is named by its most-used spelling; a hold written under the folded name
        // still rests it, and without a hold the row is named by that spelling.
        with(
            "polish-a-group-named-by-its-spelling-shows-that-spelling",
            vec![Expect::Has("`Deploy_Check`")],
            |c| {
                c.split = json!({"groups": [group("Deploy_Check", &["Deploy_Check", "deploy check"], 9, 2)],
                    "total_groups": 1});
                put(
                    c,
                    "repair_judged",
                    vec![judged(
                        "Deploy_Check",
                        &["Deploy_Check", "deploy check"],
                        "same_name",
                    )],
                );
            },
        ),
        with(
            "polish-a-hold-under-the-folded-name-rests-the-group",
            vec![Expect::Lacks("Deploy_Check")],
            |c| {
                c.split = json!({"groups": [group("Deploy_Check", &["Deploy_Check", "deploy check"], 9, 2)],
                    "total_groups": 1});
                put(
                    c,
                    "repair_judged",
                    vec![judged(
                        "Deploy_Check",
                        &["Deploy_Check", "deploy check"],
                        "same_name",
                    )],
                );
                put(
                    c,
                    "repair_reviewed",
                    vec![ev(TODAY_AT, &json!({"subject": "deploy-check"}))],
                );
            },
        ),
        // C-CARD-POLISH1 W7 (owner 12-17): a dot counts like `-`, `_` and a space, so the three
        // spellings are one group named by the most-used one, and the merge writes that spelling.
        with(
            "polish-a-dotted-group-says-the-spelling-it-merges-into",
            vec![Expect::Has("`claude.md`"), Expect::Has("`claude md`")],
            |c| {
                c.split = json!({"groups": [group("claude.md", &["claude md", "claude-md", "claude.md"], 9, 3)],
                    "total_groups": 1});
                put(
                    c,
                    "repair_judged",
                    vec![judged(
                        "claude.md",
                        &["claude md", "claude-md", "claude.md"],
                        "same_name",
                    )],
                );
            },
        ),
        with(
            "polish-a-hold-under-the-dashed-name-rests-the-dotted-group",
            vec![Expect::Lacks("claude.md")],
            |c| {
                c.split = json!({"groups": [group("claude.md", &["claude md", "claude-md", "claude.md"], 9, 3)],
                    "total_groups": 1});
                put(
                    c,
                    "repair_judged",
                    vec![judged(
                        "claude.md",
                        &["claude md", "claude-md", "claude.md"],
                        "same_name",
                    )],
                );
                put(
                    c,
                    "repair_reviewed",
                    vec![ev(TODAY_AT, &json!({"subject": "claude-md"}))],
                );
            },
        ),
        with(
            "polish-the-spelling-that-changes-is-never-the-one-merged-into",
            vec![Expect::Has("`claude md`")],
            |c| {
                c.split = json!({"groups": [group("Claude_MD", &["Claude_MD", "claude md"], 9, 2)],
                    "total_groups": 1});
                put(
                    c,
                    "repair_judged",
                    vec![judged(
                        "Claude_MD",
                        &["Claude_MD", "claude md"],
                        "same_name",
                    )],
                );
            },
        ),
        with(
            "held-concept-is-skipped",
            vec![Expect::Lacks("deploying")],
            |c| {
                put(
                    c,
                    "repair_reviewed",
                    vec![ev(
                        TODAY_AT,
                        &json!({"subject": "deploy", "kind": "concept"}),
                    )],
                );
            },
        ),
        with(
            "a-held-concept-does-not-hide-a-claim-subject-of-the-same-spelling",
            vec![Expect::Has("배포점검")],
            |c| {
                put(
                    c,
                    "repair_reviewed",
                    vec![ev(
                        TODAY_AT,
                        &json!({"subject": "배포 점검", "kind": "concept"}),
                    )],
                );
            },
        ),
        with(
            "a-held-claim-subject-does-not-hide-a-concept",
            vec![Expect::Has("deploying")],
            |c| {
                put(
                    c,
                    "repair_reviewed",
                    vec![ev(
                        TODAY_AT,
                        &json!({"subject": "deploy", "kind": "subject"}),
                    )],
                );
            },
        ),
        with(
            "merged-yesterday-present",
            vec![Expect::Has("어제 7건을 합쳤어요")],
            |_| {},
        ),
        with(
            "judgment-with-an-older-prompt-version-does-not-count",
            vec![Expect::Lacks("배포점검")],
            |c| {
                put(
                    c,
                    "repair_judged",
                    vec![ev(
                        TODAY_AT,
                        &json!({"prompt_version": 1, "subject": "배포 점검", "variants": ["배포 점검", "배포점검"],
                            "verdict": "same_name", "reason": "예전 질문의 답"}),
                    )],
                );
            },
        ),
        with(
            "judgment-newest-wins-when-the-newer-is-generic",
            vec![Expect::Lacks("배포점검")],
            |c| {
                let older = ev(
                    YESTERDAY_AT,
                    &json!({"prompt_version": 2, "subject": "배포 점검",
                    "variants": ["배포 점검", "배포점검"], "verdict": "same_name", "reason": "예전 판정"}),
                );
                let newer = ev(
                    TODAY_AT,
                    &json!({"prompt_version": 2, "subject": "배포 점검",
                    "variants": ["배포 점검", "배포점검"], "verdict": "generic", "reason": "새 판정"}),
                );
                put(c, "repair_judged", vec![older, newer]);
            },
        ),
        with(
            "judgment-newest-wins-when-the-older-comes-last",
            vec![Expect::Has("배포점검"), Expect::Has("새 판정")],
            |c| {
                let older = ev(
                    YESTERDAY_AT,
                    &json!({"prompt_version": 2, "subject": "배포 점검",
                    "variants": ["배포 점검", "배포점검"], "verdict": "generic", "reason": "예전 판정"}),
                );
                let newer = ev(
                    TODAY_AT,
                    &json!({"prompt_version": 2, "subject": "배포 점검",
                    "variants": ["배포 점검", "배포점검"], "verdict": "same_name", "reason": "새 판정"}),
                );
                put(c, "repair_judged", vec![newer, older]);
            },
        ),
        with(
            "judgment-variants-in-another-order-still-match",
            vec![Expect::Has("배포점검")],
            |c| {
                put(
                    c,
                    "repair_judged",
                    vec![ev(
                        TODAY_AT,
                        &json!({"prompt_version": 2.0, "subject": "배포 점검", "variants": ["배포점검", "배포 점검"],
                            "verdict": "unsure", "reason": "순서가 달라도 같은 묶음 <b>&"}),
                    )],
                );
            },
        ),
        with(
            "judgment-reason-is-escaped",
            vec![Expect::Has("&lt;b&gt;&amp;")],
            |c| {
                put(
                    c,
                    "repair_judged",
                    vec![ev(
                        TODAY_AT,
                        &json!({"prompt_version": 2, "subject": "배포 점검", "variants": ["배포 점검", "배포점검"],
                            "verdict": "same_name", "reason": "<b>&"}),
                    )],
                );
            },
        ),
        with(
            "repair-counts-read-leniently",
            vec![Expect::Has("1,234,567")],
            |c| {
                c.split = json!({"groups": [
                    {"subject": "배포 점검", "variants": ["배포 점검", "배포점검"], "rows": "7654321", "notes": 9.0, "change_rows": "1234567", "change_notes": 5.0, "extra": [1]}],
                    "total_groups": 1});
            },
        ),
        with(
            "repair-group-on-a-single-variant-spelling-list",
            vec![Expect::Has("릴리스노트")],
            |_| {},
        ),
        with("repair-total-groups-as-bool", vec![], |c| {
            c.split = json!({"groups": [], "total_groups": true});
        }),
    ]
}

fn repair_failure_scenes() -> Vec<Case> {
    vec![
        dies("judged-row-without-reason", Crash::Same, |c| {
            put(
                c,
                "repair_judged",
                vec![ev(
                    TODAY_AT,
                    &json!({"prompt_version": 2, "subject": "s", "variants": ["a", "b"], "verdict": "same_name"}),
                )],
            );
        }),
        dies("judged-row-with-an-unknown-verdict", Crash::Same, |c| {
            put(
                c,
                "repair_judged",
                vec![ev(
                    TODAY_AT,
                    &json!({"prompt_version": 2, "subject": "s", "variants": ["a", "b"], "verdict": "maybe", "reason": "r"}),
                )],
            );
        }),
        dies("judged-row-variants-not-text", Crash::Same, |c| {
            put(
                c,
                "repair_judged",
                vec![ev(
                    TODAY_AT,
                    &json!({"prompt_version": 2, "subject": "s", "variants": ["a", 2], "verdict": "same_name", "reason": "r"}),
                )],
            );
        }),
        dies("judged-row-with-one-spelling", Crash::Same, |c| {
            put(
                c,
                "repair_judged",
                vec![ev(
                    TODAY_AT,
                    &json!({"prompt_version": 2, "subject": "s", "variants": ["a"], "verdict": "same_name", "reason": "r"}),
                )],
            );
        }),
        dies("judged-row-without-observed-at", Crash::Same, |c| {
            put(
                c,
                "repair_judged",
                vec![
                    json!({"id": 1, "attributes": {"prompt_version": 2, "subject": "s", "variants": ["a", "b"], "verdict": "same_name", "reason": "r"}}),
                ],
            );
        }),
        dies(
            "judged-row-attributes-is-a-list",
            Crash::With("AttributeError"),
            |c| {
                put(
                    c,
                    "repair_judged",
                    vec![json!({"id": 1, "observed_at": TODAY_AT, "attributes": [1]})],
                );
            },
        ),
        dies("held-row-without-subject", Crash::Same, |c| {
            put(
                c,
                "repair_reviewed",
                vec![ev(TODAY_AT, &json!({"choice": "defer"}))],
            );
        }),
        dies("held-row-with-an-empty-subject", Crash::Same, |c| {
            put(
                c,
                "repair_reviewed",
                vec![ev(TODAY_AT, &json!({"subject": ""}))],
            );
        }),
        dies("repair-group-without-rows", Crash::Same, |c| {
            c.split = json!({"groups": [{"subject": "배포 점검", "variants": ["배포 점검", "배포점검"], "notes": 1}], "total_groups": 1});
        }),
        dies("repair-group-with-rows-not-a-number", Crash::Same, |c| {
            c.split = json!({"groups": [{"subject": "배포 점검", "variants": ["배포 점검", "배포점검"], "rows": "many", "notes": 1}], "total_groups": 1});
        }),
        dies("repair-group-with-rows-a-fraction", Crash::Same, |c| {
            c.split = json!({"groups": [{"subject": "배포 점검", "variants": ["배포 점검", "배포점검"], "rows": 2.5, "notes": 1}], "total_groups": 1});
        }),
        dies(
            "repair-group-with-a-judgment-key-of-its_own",
            Crash::Same,
            |c| {
                c.split = json!({"groups": [{"subject": "배포 점검", "variants": ["배포 점검", "배포점검"], "rows": 1, "notes": 1, "judgment": 1}], "total_groups": 1});
            },
        ),
        dies(
            "concept-group-with-a-kind-key-of-its-own",
            Crash::Same,
            |c| {
                c.concept = json!({"groups": [{"subject": "deploy", "variants": ["deploy", "deploys"], "rows": 0, "notes": 1, "kind": "subject"}], "total_groups": 1});
            },
        ),
        dies("concept-group-without-notes", Crash::Same, |c| {
            c.concept = json!({"groups": [{"subject": "deploy", "variants": ["deploy", "deploys"], "rows": 0}], "total_groups": 1});
        }),
        dies("concept-group-with-one-variant", Crash::Same, |c| {
            c.concept = json!({"groups": [{"subject": "deploy", "variants": ["deploy"], "rows": 0, "notes": 1}], "total_groups": 1});
        }),
        dies(
            "concept-group-without-subject",
            Crash::With("KeyError: 'subject'"),
            |c| {
                c.concept = json!({"groups": [{"variants": ["deploy", "deploys"], "rows": 0, "notes": 1}], "total_groups": 1});
            },
        ),
        dies(
            "split-groups-key-missing",
            Crash::With("KeyError: 'groups'"),
            |c| {
                c.split = json!({"total_groups": 1});
            },
        ),
        dies(
            "split-total-groups-missing",
            Crash::With("KeyError: 'total_groups'"),
            |c| {
                c.split = json!({"groups": []});
            },
        ),
        dies(
            "split-group-without-variants",
            Crash::With("KeyError: 'variants'"),
            |c| {
                c.split = json!({"groups": [{"subject": "배포 점검", "rows": 1, "notes": 1}], "total_groups": 1});
            },
        ),
        dies(
            "split-group-subject-is-a-list",
            Crash::With("unhashable type: 'list'"),
            |c| {
                c.split = json!({"groups": [{"subject": ["x"], "variants": ["a", "b"], "rows": 1, "notes": 1}], "total_groups": 1});
            },
        ),
        dies("split-body-is-a-list", Crash::With("TypeError"), |c| {
            c.split = json!([1]);
        }),
        dies("concept-body-is-a-list", Crash::With("TypeError"), |c| {
            c.concept = json!([1]);
        }),
        dies(
            "split-door-500",
            Crash::With("/repairs/split-subjects?limit=50"),
            |c| {
                c.over.push(over(
                    "GET",
                    "/repairs/split-subjects",
                    "",
                    Resp::Json(500, json!({})),
                ));
            },
        ),
        dies(
            "split-door-not-json",
            Crash::With("Expecting value: line 1 column 1"),
            |c| {
                c.over.push(over(
                    "GET",
                    "/repairs/split-subjects",
                    "",
                    Resp::Raw(200, b"<html>".to_vec()),
                ));
            },
        ),
        dies(
            "concept-door-aborts",
            Crash::With("/repairs/concept-variants?limit=50&plural=exclude"),
            |c| {
                c.over
                    .push(over("GET", "/repairs/concept-variants", "", Resp::Abort));
            },
        ),
    ]
}

/// `n` more session-end proposals, each its own session and note, newest first by their order.
fn add_proposals(c: &mut Case, n: usize, kind: &str) {
    let mut rows = c
        .events
        .iter()
        .find(|(name, _)| *name == "verdict_proposed")
        .map_or_else(Vec::new, |(_, e)| e.clone());
    for i in 0..n {
        rows.push(proposed(
            &format!("p-{i:02}"),
            &format!("/vault/wiki/wiki-000000002{i:02}.md"),
            kind,
            "노트를 읽고 값을 확인했다.",
            YESTERDAY_AT,
        ));
    }
    put(c, "verdict_proposed", rows);
}

fn review_scenes() -> Vec<Case> {
    vec![
        with(
            "reviews-over-limit-show-three-groups",
            vec![Expect::Has("첫째 노트"), Expect::Lacks("wiki-00000000104")],
            |c| add_proposals(c, 4, "used"),
        ),
        with(
            "reviews-contested-first-then-newest",
            vec![Expect::Has("wiki-00000000105")],
            |_| {},
        ),
        with(
            "review-grouped-sessions-share-one-row",
            vec![
                Expect::Has("노트: *첫째 노트*"),
                Expect::Lacks("wiki-00000000101"),
            ],
            |_| {},
        ),
        with(
            "review-four-grouped-sessions-fold-into-more",
            vec![Expect::Has("외 2건")],
            |c| {
                let mut rows: Vec<Value> = (1..=4)
                    .map(|i| {
                        proposed(
                            &format!("g-{i}"),
                            R5,
                            "contested",
                            "다섯째 노트의 값이 틀렸다.",
                            TODAY_AT,
                        )
                    })
                    .collect();
                rows.push(proposed(
                    "s-3",
                    R2,
                    "used",
                    "노트를 읽고 배포 절차를 바꿨다.",
                    YESTERDAY_AT,
                ));
                put(c, "verdict_proposed", rows);
            },
        ),
        with(
            "review-delegated-reason-replaces-the-scorer-sentence",
            vec![Expect::Has("모델이 다시 읽고")],
            |_| {},
        ),
        with(
            "review-held-pair-stays-away",
            vec![Expect::Lacks("제목 없는 노트")],
            |_| {},
        ),
        with(
            "review-hold-after-the-window-is-not-read",
            vec![Expect::Has("wiki-00000000103")],
            |c| {
                put(c, "verdict_reviewed", vec![]);
            },
        ),
        with(
            "review-note-without-frontmatter-shows-bare-id",
            vec![Expect::Has("wiki-00000000103")],
            |c| {
                put(c, "verdict_reviewed", vec![]);
            },
        ),
        with(
            "review-used-hidden-by-a-sentence-that-records-the-note",
            vec![Expect::Stderr("[card] 1 used proposal(s) hidden")],
            |c| {
                let mut rows = vec![proposed(
                    "h-1",
                    R2,
                    "used",
                    "방금 노트에 결정을 남겼다.",
                    TODAY_AT,
                )];
                rows.push(proposed(
                    "h-2",
                    R1,
                    "contested",
                    "기록한 노트가 낡았다.",
                    TODAY_AT,
                ));
                put(c, "verdict_proposed", rows);
            },
        ),
        with(
            "review-evidence-line-rides-only-a-whole-korean-sentence",
            vec![Expect::Has("근거")],
            |c| {
                put(
                    c,
                    "verdict_proposed",
                    vec![
                        proposed(
                            "e-1",
                            R1,
                            "used",
                            "이 노트의 점검표를 보고 배포를 멈췄다.",
                            TODAY_AT,
                        ),
                        proposed(
                            "e-2",
                            R2,
                            "used",
                            "점검표를 보고 멈췄다 그러나 문장이 끊긴",
                            TODAY_AT,
                        ),
                        proposed("e-3", R3, "used", "`잘린 앞부분이 있는 문장이다.", TODAY_AT),
                    ],
                );
                put(c, "verdict_reviewed", vec![]);
            },
        ),
        with("review-reason-missing-or-empty", vec![], |c| {
            put(
                c,
                "verdict_proposed",
                vec![
                    ev(
                        TODAY_AT,
                        &json!({"session_id": "r-1", "note": R1, "kind": "used"}),
                    ),
                    ev(
                        TODAY_AT,
                        &json!({"session_id": "r-2", "note": R2, "kind": "contested", "reason": null}),
                    ),
                ],
            );
        }),
        with(
            "review-note-with-a-short-wiki-number-is-padded",
            // the padded number finds the note's title; the number itself is not on the card
            vec![
                Expect::Has("노트: *첫째 노트*"),
                Expect::Lacks("wiki-00000000101"),
            ],
            |c| {
                put(
                    c,
                    "verdict_proposed",
                    vec![proposed(
                        "pad-1",
                        "/vault/wiki/wiki-101.md",
                        "contested",
                        "노트가 낡았다.",
                        TODAY_AT,
                    )],
                );
            },
        ),
        with("review-note-spelled-with-a-trailing-newline", vec![], |c| {
            put(
                c,
                "verdict_proposed",
                vec![proposed(
                    "nl-1",
                    "/vault/wiki/wiki-101.md\n",
                    "contested",
                    "노트가 낡았다.",
                    TODAY_AT,
                )],
            );
        }),
        dies("review-row-without-session", Crash::Same, |c| {
            put(
                c,
                "verdict_proposed",
                vec![ev(TODAY_AT, &json!({"note": R1, "kind": "used"}))],
            );
        }),
        dies("review-row-with-an-unknown-kind", Crash::Same, |c| {
            put(
                c,
                "verdict_proposed",
                vec![proposed("k-1", R1, "maybe", "r", TODAY_AT)],
            );
        }),
        dies("review-row-note-is-a-number", Crash::Same, |c| {
            put(
                c,
                "verdict_proposed",
                vec![ev(
                    TODAY_AT,
                    &json!({"session_id": "n-1", "note": 5, "kind": "used"}),
                )],
            );
        }),
        dies("review-row-note-is-null", Crash::Same, |c| {
            put(
                c,
                "verdict_proposed",
                vec![ev(
                    TODAY_AT,
                    &json!({"session_id": "n-1", "note": null, "kind": "used"}),
                )],
            );
        }),
        dies("review-row-session-is-a-number", Crash::Same, |c| {
            put(
                c,
                "verdict_proposed",
                vec![ev(
                    TODAY_AT,
                    &json!({"session_id": 7, "note": R1, "kind": "used"}),
                )],
            );
        }),
        dies("review-row-without-observed-at", Crash::Same, |c| {
            put(
                c,
                "verdict_proposed",
                vec![
                    json!({"id": 1, "attributes": {"session_id": "o-1", "note": R1, "kind": "used"}}),
                ],
            );
        }),
        dies("review-row-observed-at-is-garbage", Crash::Same, |c| {
            put(
                c,
                "verdict_proposed",
                vec![proposed("g-1", R1, "used", "r", "yesterday")],
            );
        }),
        dies(
            "review-row-attributes-is-a-list",
            Crash::With("malformed verdict_proposed row: [1]"),
            |c| {
                put(
                    c,
                    "verdict_proposed",
                    vec![json!({"id": 1, "observed_at": TODAY_AT, "attributes": [1]})],
                );
            },
        ),
        dies("review-note-outside-the-wiki-folder", Crash::Same, |c| {
            put(
                c,
                "verdict_proposed",
                vec![proposed(
                    "f-1",
                    "/vault/other/a.md",
                    "contested",
                    "r",
                    TODAY_AT,
                )],
            );
        }),
        dies("review-note-in-a-subfolder", Crash::Same, |c| {
            put(
                c,
                "verdict_proposed",
                vec![proposed(
                    "f-1",
                    "/vault/wiki/sub/a.md",
                    "contested",
                    "r",
                    TODAY_AT,
                )],
            );
        }),
        dies("hold-row-without-a-note", Crash::Same, |c| {
            put(
                c,
                "verdict_reviewed",
                vec![ev(
                    TODAY_AT,
                    &json!({"choice": "defer", "proposed_kind": "used"}),
                )],
            );
        }),
        dies("hold-row-with-an-unknown-kind", Crash::Same, |c| {
            put(
                c,
                "verdict_reviewed",
                vec![ev(
                    TODAY_AT,
                    &json!({"choice": "defer", "note": R1, "proposed_kind": "maybe"}),
                )],
            );
        }),
        with(
            "delegate-rows-missing-a-field-are-not-judgments",
            vec![Expect::Lacks("모델이 다시 읽고")],
            |c| {
                put(
                    c,
                    "verdict_reviewed",
                    vec![
                        ev(
                            TODAY_AT,
                            &json!({"choice": "delegate", "session_id": "s-3", "note": R2, "proposed_kind": "used"}),
                        ),
                        ev(
                            TODAY_AT,
                            &json!({"choice": "delegate", "session_id": "s-3", "note": R2, "proposed_kind": "used", "kind": "used", "reason": ""}),
                        ),
                        ev(
                            TODAY_AT,
                            &json!({"choice": "delegate", "session_id": "s-3", "note": R2, "proposed_kind": "bad", "kind": "used", "reason": "x"}),
                        ),
                        json!({"id": 1, "attributes": {"choice": "delegate", "session_id": "s-3", "note": R2, "proposed_kind": "used", "kind": "used", "reason": "x"}}),
                    ],
                );
            },
        ),
        with(
            "delegate-newest-reason-wins",
            vec![Expect::Has("나중에 다시 읽고"), Expect::Lacks("먼저 읽고")],
            |c| {
                let row = |at: &str, reason: &str| {
                    ev(
                        at,
                        &json!({"choice": "delegate", "session_id": "s-3", "note": R2,
                        "proposed_kind": "used", "kind": "used", "reason": reason}),
                    )
                };
                put(
                    c,
                    "verdict_reviewed",
                    vec![
                        row(TODAY_AT, "나중에 다시 읽고 이 노트가 쓰였다고 봤다."),
                        row(YESTERDAY_AT, "먼저 읽고 이 노트가 쓰이지 않았다고 봤다."),
                    ],
                );
            },
        ),
        dies(
            "events-truncated-verdict-proposed",
            Crash::With("maybe_truncated=true"),
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=verdict_proposed&since_hours=24",
                    Resp::Json(200, json!({"entries": [], "maybe_truncated": true})),
                ));
            },
        ),
        dies(
            "events-truncated-repair-judged",
            Crash::With("maybe_truncated=true"),
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=repair_judged",
                    Resp::Json(200, json!({"entries": [], "maybe_truncated": true})),
                ));
            },
        ),
        dies(
            "events-truncated-card-proposal-in-the-replay",
            Crash::With("maybe_truncated=true"),
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=card_proposal&since_hours=24",
                    Resp::Json(200, json!({"entries": [], "maybe_truncated": true})),
                ));
            },
        ),
        dies(
            "events-body-without-entries",
            Crash::With("KeyError: 'entries'"),
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=subject_merged",
                    Resp::Json(200, json!({})),
                ));
            },
        ),
        dies(
            "events-body-is-a-list",
            Crash::With("'list' object has no attribute 'get'"),
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=repair_reviewed",
                    Resp::Json(200, json!([])),
                ));
            },
        ),
        dies(
            "verdict-reviewed-24-aborts",
            Crash::With("event=verdict_reviewed&since_hours=24"),
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=verdict_reviewed&since_hours=24&",
                    Resp::Abort,
                ));
            },
        ),
        dies(
            "verdict-reviewed-168-500",
            Crash::With("event=verdict_reviewed&since_hours=168"),
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=verdict_reviewed&since_hours=168",
                    Resp::Json(500, json!({})),
                ));
            },
        ),
    ]
}

fn vault_scenes() -> Vec<Case> {
    vec![
        with("vault-missing-shows-ids", vec![Expect::Has("s-1")], |c| {
            c.vault_kind = Vault::Missing;
        }),
        with(
            "vault-session-note-picks-the-latest-on-or-before-the-day",
            vec![Expect::Has("릴리스 정리")],
            |c| {
                put(
                    c,
                    "verdict_proposed",
                    vec![proposed(
                        "s-2",
                        R1,
                        "contested",
                        "노트가 낡았다.",
                        "2026-10-05T01:00:00+00:00",
                    )],
                );
            },
        ),
        with(
            "vault-session-note-picks-the-latest-note-of-today",
            vec![Expect::Has("릴리스 두 번째 정리")],
            |c| {
                put(
                    c,
                    "verdict_proposed",
                    vec![proposed("s-2", R1, "contested", "노트가 낡았다.", TODAY_AT)],
                );
            },
        ),
        with(
            "vault-session-note-all-later-falls-back-to-the-first",
            vec![],
            |c| {
                put(
                    c,
                    "verdict_proposed",
                    vec![proposed(
                        "s-2",
                        R1,
                        "contested",
                        "노트가 낡았다.",
                        "2026-09-01T01:00:00+00:00",
                    )],
                );
            },
        ),
        with("vault-note-without-a-date", vec![], |c| {
            c.notes.push((
                "wiki/wiki-00000000910.md".to_owned(),
                "---\ntitle: 날짜 없음\nomb_session_id: s-nodate\n---\n본문\n".to_owned(),
            ));
            put(
                c,
                "verdict_proposed",
                vec![proposed(
                    "s-nodate",
                    R1,
                    "contested",
                    "노트가 낡았다.",
                    TODAY_AT,
                )],
            );
        }),
        with(
            "vault-note-unreadable-is-counted",
            vec![Expect::Stderr(
                "[card] 1 vault note(s) unreadable — their sessions show by id",
            )],
            |c| {
                c.notes
                    .push(("wiki/adir.md/keep".to_owned(), "x".to_owned()));
            },
        ),
        with(
            "vault-note-with-bad-utf8-reads-with-replacement",
            vec![],
            |c| {
                c.notes.push(("wiki/bad-utf8.md".to_owned(), String::new()));
                put(
                    c,
                    "verdict_proposed",
                    vec![proposed("s-1", R1, "contested", "노트가 낡았다.", TODAY_AT)],
                );
            },
        ),
        with(
            "vault-hidden-note-is-not-scanned",
            vec![Expect::Lacks("숨은 작업")],
            |c| {
                c.notes.push((
                    "wiki/.hidden.md".to_owned(),
                    session_note("s-hidden", "2026-10-05", "숨은 작업"),
                ));
                put(
                    c,
                    "verdict_proposed",
                    vec![proposed(
                        "s-hidden",
                        R1,
                        "contested",
                        "노트가 낡았다.",
                        TODAY_AT,
                    )],
                );
            },
        ),
        with(
            "vault-session-id-past-4096-characters-is-not-read",
            vec![Expect::Lacks("먼 작업")],
            |c| {
                let filler = "가".repeat(4200);
                c.notes.push((
                    "wiki/wiki-00000000920.md".to_owned(),
                    format!("---\ntitle: 먼 작업\nproject: alpha\nfiller: {filler}\nomb_session_id: s-far\n---\n"),
                ));
                put(
                    c,
                    "verdict_proposed",
                    vec![proposed(
                        "s-far",
                        R1,
                        "contested",
                        "노트가 낡았다.",
                        TODAY_AT,
                    )],
                );
            },
        ),
        with(
            "vault-head-is-4096-characters-not-bytes",
            vec![Expect::Has("긴 제목 작업")],
            |c| {
                let filler = "가".repeat(1500);
                c.notes.push((
                    "wiki/wiki-00000000921.md".to_owned(),
                    format!("---\ntitle: 긴 제목 작업\nproject: alpha\ndate: 2026-10-05\nfiller: {filler}\nomb_session_id: s-wide\n---\n"),
                ));
                put(
                    c,
                    "verdict_proposed",
                    vec![proposed(
                        "s-wide",
                        R1,
                        "contested",
                        "노트가 낡았다.",
                        TODAY_AT,
                    )],
                );
            },
        ),
        with(
            "vault-note-with-crlf-newlines",
            vec![Expect::Has("윈도 작업")],
            |c| {
                c.notes.push((
                "wiki/wiki-00000000922.md".to_owned(),
                "---\r\ntitle: 윈도 작업\r\nproject: alpha\r\ndate: 2026-10-05\r\nomb_session_id: s-crlf\r\n---\r\n본문\r\n".to_owned(),
            ));
                put(
                    c,
                    "verdict_proposed",
                    vec![proposed(
                        "s-crlf",
                        R1,
                        "contested",
                        "노트가 낡았다.",
                        TODAY_AT,
                    )],
                );
            },
        ),
        with(
            "vault-title-with-quotes-and-markup",
            vec![Expect::Has("&lt;태그&gt; &amp;")],
            |c| {
                c.notes.push((
                    "wiki/wiki-00000000101.md".to_owned(),
                    "---\ntitle: \"<태그> &\"\n---\n본문\n".to_owned(),
                ));
            },
        ),
        with(
            "vault-long-title-is-cut-on-a-word",
            vec![Expect::Has("…")],
            |c| {
                let title = "긴 제목 ".repeat(80);
                c.notes.push((
                    "wiki/wiki-00000000101.md".to_owned(),
                    format!("---\ntitle: {title}\n---\n본문\n"),
                ));
            },
        ),
        with(
            "vault-title-absent-shows-the-bare-id",
            vec![Expect::Has("wiki-00000000105")],
            |_| {},
        ),
    ]
}

/// `n` agree presses on pairs nothing else names; `agreed` of them agree, the rest flip.
fn presses(c: &mut Case, n: usize, agreed: usize) {
    let rows: Vec<Value> = (0..n)
        .map(|i| {
            reviewed(
                if i < agreed { "agree" } else { "flip" },
                &format!("x-{i:03}"),
                &format!("/vault/wiki/x-{i:03}.md"),
                YESTERDAY_AT,
            )
        })
        .collect();
    put(c, "verdict_reviewed", rows);
}

fn score_scenes() -> Vec<Case> {
    vec![
        with(
            "score-compared-19-draws-samples",
            vec![Expect::Fit("samples_asked", 2)],
            |c| {
                presses(c, 19, 12);
            },
        ),
        with(
            "score-compared-20-is-a-rate-and-draws-nothing",
            vec![Expect::Fit("samples_asked", 0), Expect::Has("60%")],
            |c| presses(c, 20, 12),
        ),
        with(
            "score-rate-ties-round-to-the-even-percent-12-5",
            vec![Expect::Has("12%")],
            |c| {
                presses(c, 40, 5);
            },
        ),
        with(
            "score-rate-ties-round-to-the-even-percent-22-5",
            vec![Expect::Has("22%")],
            |c| {
                presses(c, 40, 9);
            },
        ),
        with(
            "score-rate-rounds-up-from-80-95",
            vec![Expect::Has("81%")],
            |c| {
                presses(c, 21, 17);
            },
        ),
        with("score-no-presses-at-all", vec![Expect::Has("0")], |c| {
            put(c, "verdict_reviewed", vec![]);
        }),
        with("score-the-last-press-of-a-pair-wins", vec![], |c| {
            put(
                c,
                "verdict_reviewed",
                vec![
                    reviewed("flip", "x-1", "/vault/wiki/x-1.md", YESTERDAY_AT),
                    reviewed("agree", "x-1", "/vault/wiki/x-1.md", TODAY_AT),
                    reviewed("agree", "x-2", "/vault/wiki/x-2.md", TODAY_AT),
                    reviewed("flip", "x-2", "/vault/wiki/x-2.md", YESTERDAY_AT),
                ],
            );
        }),
        with(
            "score-a-press-naming-one-session-in-a-list-counts",
            vec![Expect::Has("아직 건수가 모자라요 (3/20)")],
            |c| {
                put(
                    c,
                    "verdict_reviewed",
                    vec![
                        reviewed("agree", "x-1", "/vault/wiki/x-1.md", YESTERDAY_AT),
                        reviewed("flip", "x-3", "/vault/wiki/x-3.md", YESTERDAY_AT),
                        ev(
                            TODAY_AT,
                            &json!({"choice": "agree", "sessions": ["s-5"], "note": R4, "proposed_kind": "used"}),
                        ),
                    ],
                );
            },
        ),
        with(
            "score-malformed-press-is-an-unreadable-line-not-a-number",
            vec![Expect::Fit("samples_asked", 0)],
            |c| {
                put(
                    c,
                    "verdict_reviewed",
                    vec![ev(
                        TODAY_AT,
                        &json!({"choice": "agree", "note": "/vault/wiki/x.md"}),
                    )],
                );
            },
        ),
        with(
            "score-press-with-two-sessions-is-unreadable",
            vec![Expect::Fit("samples_asked", 0)],
            |c| {
                put(
                    c,
                    "verdict_reviewed",
                    vec![ev(
                        TODAY_AT,
                        &json!({"choice": "flip", "sessions": ["a", "b"], "note": "/vault/wiki/x.md"}),
                    )],
                );
            },
        ),
        with(
            "score-press-without-observed-at-is-unreadable",
            vec![Expect::Fit("samples_asked", 0)],
            |c| {
                put(
                    c,
                    "verdict_reviewed",
                    vec![
                        json!({"id": 1, "attributes": {"choice": "agree", "session_id": "a", "note": "/vault/wiki/x.md"}}),
                    ],
                );
            },
        ),
        with(
            "score-window-truncated-is-unreadable",
            vec![Expect::Fit("samples_asked", 0)],
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=verdict_reviewed&since_hours=2160",
                    Resp::Json(200, json!({"entries": [], "maybe_truncated": true})),
                ));
            },
        ),
        with(
            "score-window-500-is-unreadable",
            vec![Expect::Fit("samples_asked", 0)],
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=verdict_reviewed&since_hours=2160",
                    Resp::Json(500, json!({})),
                ));
            },
        ),
        with(
            "score-window-aborts-is-unreadable",
            vec![Expect::Fit("samples_asked", 0)],
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=verdict_reviewed&since_hours=2160",
                    Resp::Abort,
                ));
            },
        ),
        dies(
            "score-window-without-entries-is-a-crash",
            Crash::With("KeyError: 'entries'"),
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=verdict_reviewed&since_hours=2160",
                    Resp::Json(200, json!({})),
                ));
            },
        ),
        dies(
            "score-press-attributes-is-a-list",
            Crash::With("AttributeError"),
            |c| {
                put(
                    c,
                    "verdict_reviewed",
                    vec![json!({"id": 1, "observed_at": TODAY_AT, "attributes": [1]})],
                );
            },
        ),
        dies(
            "score-press-sessions-is-a-number",
            Crash::With("TypeError"),
            |c| {
                put(
                    c,
                    "verdict_reviewed",
                    vec![ev(
                        TODAY_AT,
                        &json!({"choice": "agree", "sessions": 5, "note": "/vault/wiki/x.md"}),
                    )],
                );
            },
        ),
        with(
            "sample-pool-read-fails-says-why-and-keeps-the-score",
            vec![
                Expect::Fit("samples_asked", 0),
                Expect::Stderr("[card] 확인 표본을 못 뽑았다"),
            ],
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=verdict_proposed&since_hours=72",
                    Resp::Json(200, json!({"entries": [], "maybe_truncated": true})),
                ));
            },
        ),
        with(
            "sample-shown-read-fails-says-why",
            vec![Expect::Stderr("[card] 확인 표본을 못 뽑았다")],
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=verdict_sample_shown",
                    Resp::Json(500, json!({})),
                ));
            },
        ),
        with(
            "sample-pool-row-malformed-says-why",
            vec![Expect::Stderr("[card] 확인 표본을 못 뽑았다")],
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=verdict_proposed&since_hours=72",
                    Resp::Json(
                        200,
                        json!({"entries": [ev(TODAY_AT, &json!({"note": R1, "kind": "used"}))]}),
                    ),
                ));
            },
        ),
        with(
            "sample-already-shown-is-left-out",
            vec![Expect::Fit("samples_asked", 0)],
            |c| {
                put(
                    c,
                    "verdict_sample_shown",
                    vec![ev(
                        TODAY_AT,
                        &json!({"session_id": "s-5", "note": R4, "proposed_kind": "used"}),
                    )],
                );
            },
        ),
        with(
            "sample-pool-of-one",
            vec![Expect::Fit("samples_asked", 1)],
            |c| {
                put(
                    c,
                    "verdict_proposed",
                    vec![
                        proposed("s-1", R1, "contested", "노트가 낡았다.", TODAY_AT),
                        proposed("s-6", R5, "contested", "다섯째 노트가 낡았다.", TODAY_AT),
                        proposed("s-3", R2, "used", "노트를 읽고 절차를 바꿨다.", TODAY_AT),
                        proposed("s-5", R4, "used", "노트를 읽었다.", TODAY_AT),
                    ],
                );
            },
        ),
        with(
            "sample-pool-empty",
            vec![Expect::Fit("samples_asked", 0)],
            |c| {
                put(c, "verdict_proposed", vec![]);
            },
        ),
        with(
            "sample-pool-of-twelve-seed-2026-10-06",
            vec![Expect::Fit("samples_asked", 2)],
            |c| {
                add_proposals(c, 12, "used");
            },
        ),
        with(
            "sample-pool-of-twelve-seed-2026-10-07",
            vec![Expect::Fit("samples_asked", 2)],
            |c| {
                add_proposals(c, 12, "used");
                "2026-10-07T03:00:00+00:00".clone_into(&mut c.now);
            },
        ),
        with(
            "sample-pool-of-forty-seed-2026-12-17",
            vec![Expect::Fit("samples_asked", 2)],
            |c| {
                add_proposals(c, 40, "contested");
                "2026-12-17T03:00:00+00:00".clone_into(&mut c.now);
            },
        ),
        with(
            "sample-pool-of-thirty-seed-2027-01-01",
            vec![Expect::Fit("samples_asked", 2)],
            |c| {
                add_proposals(c, 30, "used");
                "2027-01-01T03:00:00+00:00".clone_into(&mut c.now);
            },
        ),
        with(
            "sample-seed-is-the-kst-date-not-the-utc-one",
            vec![Expect::Fit("samples_asked", 2)],
            |c| {
                add_proposals(c, 25, "used");
                "2026-10-06T16:30:00+00:00".clone_into(&mut c.now);
            },
        ),
        dies("sample-note-is-not-a-flat-wiki-note", Crash::Same, |c| {
            put(
                c,
                "verdict_proposed",
                vec![
                    proposed("s-1", R1, "contested", "노트가 낡았다.", TODAY_AT),
                    proposed(
                        "far-1",
                        "/vault/elsewhere/a.md",
                        "used",
                        "노트를 읽었다.",
                        TODAY_AT,
                    ),
                ],
            );
            put(c, "verdict_reviewed", vec![]);
        }),
    ]
}

/// `n` posted proposals as short as the schema allows; `pad` ASCII characters on the first one's
/// bottleneck (a field no `text_max` cuts) move the card's size without moving its block count.
fn tiny_advice(n: usize, at: &str, pad: usize) -> Vec<Value> {
    (0..n)
        .map(|i| {
            let bottleneck = if i == 0 {
                format!("0123456789{}", "x".repeat(pad))
            } else {
                "0123456789".to_owned()
            };
            ev(
                at,
                &json!({"card_ts": CARD_TS, "idx": i, "note": format!("/vault/wiki/w{i}.md"),
                    "register": "risks", "project": "", "subject": format!("s{i}"),
                    "bottleneck": bottleneck, "advice": "0123456789",
                    "evidence": [{"note": format!("/vault/wiki/w{i}.md"), "quote": "q", "line": 1}]}),
            )
        })
        .collect()
}

fn posted_scenes() -> Vec<Case> {
    let tiny = |n: usize, at: &str| tiny_advice(n, at, 0);
    vec![
        with(
            "posted-none-today",
            vec![Expect::Lacks("배포 전에 점검표")],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![posted(
                        "1780000000.000100",
                        0,
                        NOTE_C,
                        "alpha",
                        YESTERDAY_AT,
                    )],
                );
            },
        ),
        with(
            "posted-no-events-at-all",
            vec![Expect::Lacks("배포 전에 점검표")],
            |c| {
                put(c, "card_proposal", vec![]);
            },
        ),
        with(
            "posted-rows-come-back-in-idx-order",
            vec![
                Expect::Has("*위험* · alpha · 1/2"),
                Expect::Has("*위험* · 2/2"),
                Expect::Lacks("`wiki-0100`"),
                Expect::Lacks("`wiki-0200`"),
            ],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![
                        posted(CARD_TS, 1, NOTE_B, "", TODAY_AT),
                        posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT),
                    ],
                );
            },
        ),
        with(
            "posted-more-page-rows-are-not-the-card",
            vec![Expect::Has("배포 전에 점검표를 훑지")],
            |c| {
                let mut rows = vec![
                    posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT),
                    posted(CARD_TS, 1, NOTE_B, "", TODAY_AT),
                ];
                let mut more = posted(
                    "1790000000.000900",
                    0,
                    NOTE_C,
                    "alpha",
                    "2026-10-06T02:00:00+00:00",
                );
                more["attributes"]["more_of"] = json!(CARD_TS);
                rows.push(more);
                put(c, "card_proposal", rows);
            },
        ),
        with(
            "posted-newest-card-of-the-day-wins",
            vec![Expect::Has("wiki-0300")],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![
                        posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT),
                        posted(
                            "1790000500.000100",
                            0,
                            NOTE_C,
                            "alpha",
                            "2026-10-06T02:00:00+00:00",
                        ),
                    ],
                );
            },
        ),
        with(
            "posted-same-observed-at-keeps-the-first-card",
            vec![Expect::Has("wiki-0100")],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![
                        posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT),
                        posted("1790000500.000100", 0, NOTE_C, "alpha", TODAY_AT),
                    ],
                );
            },
        ),
        with(
            "posted-kst-midnight-edges",
            vec![
                Expect::Has("note\\\":\\\"wiki-0300\\\""),
                Expect::Lacks("note\\\":\\\"wiki-0100\\\""),
            ],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![
                        posted(
                            "1790000000.000100",
                            0,
                            NOTE_A,
                            "alpha",
                            "2026-10-05T14:59:59+00:00",
                        ),
                        posted(
                            "1790000100.000100",
                            0,
                            NOTE_B,
                            "alpha",
                            "2026-10-05T15:00:00+00:00",
                        ),
                        posted(
                            "1790000200.000100",
                            1,
                            NOTE_C,
                            "alpha",
                            "2026-10-05T15:00:00Z",
                        ),
                    ],
                );
            },
        ),
        with("posted-naive-timestamp", vec![], |c| {
            put(
                c,
                "card_proposal",
                vec![posted(CARD_TS, 0, NOTE_A, "alpha", "2026-10-06T10:00:00")],
            );
        }),
        with("posted-date-only-timestamp", vec![], |c| {
            put(
                c,
                "card_proposal",
                vec![posted(CARD_TS, 0, NOTE_A, "alpha", "2026-10-06")],
            );
        }),
        with(
            "posted-advice-grouped-by-project",
            vec![Expect::Has("2/3")],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![
                        posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT),
                        posted(CARD_TS, 1, NOTE_B, "beta", TODAY_AT),
                        posted(CARD_TS, 2, NOTE_C, "alpha", TODAY_AT),
                    ],
                );
            },
        ),
        dies("posted-row-without-advice", Crash::Same, |c| {
            let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
            row["attributes"].as_object_mut().unwrap().remove("advice");
            put(c, "card_proposal", vec![row]);
        }),
        dies("posted-row-with-a-short-advice", Crash::Same, |c| {
            let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
            row["attributes"]["advice"] = json!("짧다");
            put(c, "card_proposal", vec![row]);
        }),
        dies("posted-row-with-an-empty-subject", Crash::Same, |c| {
            let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
            row["attributes"]["subject"] = json!("");
            put(c, "card_proposal", vec![row]);
        }),
        dies("posted-row-with-an-unknown-register", Crash::Same, |c| {
            let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
            row["attributes"]["register"] = json!("hopes");
            put(c, "card_proposal", vec![row]);
        }),
        dies("posted-row-with-empty-evidence", Crash::Same, |c| {
            let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
            row["attributes"]["evidence"] = json!([]);
            put(c, "card_proposal", vec![row]);
        }),
        dies("posted-row-with-evidence-not-a-list", Crash::Same, |c| {
            let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
            row["attributes"]["evidence"] = json!("x");
            put(c, "card_proposal", vec![row]);
        }),
        dies("posted-row-with-evidence-item-a-string", Crash::Same, |c| {
            let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
            row["attributes"]["evidence"] = json!(["x"]);
            put(c, "card_proposal", vec![row]);
        }),
        dies(
            "posted-row-with-evidence-line-not-a-number",
            Crash::Same,
            |c| {
                let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
                row["attributes"]["evidence"] =
                    json!([{"note": NOTE_A, "quote": "q", "line": "x"}]);
                put(c, "card_proposal", vec![row]);
            },
        ),
        dies(
            "posted-row-with-evidence-missing-the-note",
            Crash::Same,
            |c| {
                let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
                row["attributes"]["evidence"] = json!([{"quote": "q", "line": 1}]);
                put(c, "card_proposal", vec![row]);
            },
        ),
        dies("posted-row-with-two-bad-fields", Crash::Same, |c| {
            let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
            row["attributes"]["bottleneck"] = json!("짧다");
            row["attributes"]["project"] = json!(5);
            put(c, "card_proposal", vec![row]);
        }),
        dies("posted-row-observed-at-is-garbage", Crash::Same, |c| {
            put(
                c,
                "card_proposal",
                vec![posted(CARD_TS, 0, NOTE_A, "alpha", "soon")],
            );
        }),
        dies(
            "posted-row-without-observed-at",
            Crash::With("was recorded with no evidence"),
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![json!({"id": 1, "attributes": {"card_ts": CARD_TS, "idx": 0}})],
                );
            },
        ),
        dies(
            "posted-row-without-attributes",
            Crash::With("KeyError: 'attributes'"),
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![json!({"id": 1, "observed_at": TODAY_AT})],
                );
            },
        ),
        dies(
            "posted-row-attributes-is-null",
            Crash::With("TypeError"),
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![json!({"id": 1, "observed_at": TODAY_AT, "attributes": null})],
                );
            },
        ),
        dies(
            "posted-row-without-card-ts",
            Crash::With("KeyError: 'card_ts'"),
            |c| {
                put(c, "card_proposal", vec![ev(TODAY_AT, &json!({"idx": 0}))]);
            },
        ),
        dies(
            "posted-rows-without-idx",
            Crash::With("KeyError: 'idx'"),
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![ev(TODAY_AT, &json!({"card_ts": CARD_TS}))],
                );
            },
        ),
        dies(
            "posted-rows-idx-of-two-kinds",
            Crash::With("TypeError"),
            |c| {
                let mut a = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
                a["attributes"]["idx"] = json!("a");
                put(
                    c,
                    "card_proposal",
                    vec![a, posted(CARD_TS, 1, NOTE_B, "", TODAY_AT)],
                );
            },
        ),
        dies("posted-note-is-not-a-flat-wiki-note", Crash::Same, |c| {
            put(
                c,
                "card_proposal",
                vec![posted(
                    CARD_TS,
                    0,
                    "/vault/elsewhere/a.md",
                    "alpha",
                    TODAY_AT,
                )],
            );
        }),
        with(
            "block-cap-ten-tiny-rows-leave-one-out",
            vec![Expect::LeftOut(1)],
            |c| {
                empty(c);
                put(c, "card_proposal", tiny(10, TODAY_AT));
            },
        ),
        with(
            "block-cap-nine-tiny-rows-all-fit",
            vec![Expect::LeftOut(0)],
            |c| {
                empty(c);
                put(c, "card_proposal", tiny(9, TODAY_AT));
            },
        ),
        with(
            "block-cap-twelve-tiny-rows-leave-three-out",
            vec![Expect::LeftOut(3)],
            |c| {
                empty(c);
                put(c, "card_proposal", tiny(12, TODAY_AT));
            },
        ),
        with(
            "block-cap-with-the-other-lanes-reserving-their-tails",
            vec![],
            |c| {
                put(c, "card_proposal", tiny(9, TODAY_AT));
            },
        ),
    ]
}

/// One posted proposal whose cited quote is `quote`.
fn quoted(quote: &str) -> Value {
    let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
    row["attributes"]["evidence"][0]["quote"] = json!(quote);
    row
}

/// C-CARD-POLISH1 W2: a long quote is cut on a sentence or a word, never mid-word.
fn quote_scenes() -> Vec<Case> {
    vec![
        with(
            "polish-quote-cut-on-a-sentence",
            vec![
                Expect::Has("되풀이되었다."),
                Expect::Lacks("그래서 다음 배포부터는"),
            ],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![quoted(
                        "배포 전에 점검표를 훑지 않아 사고가 두 번 났고 같은 실수가 석 달 동안 세 번이나 되풀이되었다. \
                         그래서 다음 배포부터는 점검표를 소리 내어 읽고 나서 시작하기로 팀이 합의했다.",
                    )],
                );
            },
        ),
        with(
            "polish-quote-cut-on-a-word",
            vec![Expect::Has("절대 경로로…"), Expect::Lacks("고정한다")],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![quoted(
                        "CARGO_TARGET_DIR 가 상대 경로면 워크트리마다 다른 폴더를 가리켜서 빌드가 매번 처음부터 다시 돌고 \
                         디스크도 같이 불어난다 그래서 절대 경로로 고정한다",
                    )],
                );
            },
        ),
        with(
            "polish-quote-stored-cut-off",
            vec![Expect::Has("끝에 합친…")],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![quoted("여러 PR 을 연달아 머지하면, 끝에 합친")],
                );
            },
        ),
    ]
}

/// One claim-subject repair row whose first spelling and name end in the given sounds; the card
/// must pick 이라고/라고 and 으로/로 from them.
fn particle_scene(
    name: &str,
    subject: &'static str,
    first: &'static str,
    changing: Option<(i64, i64)>,
    has: Vec<&'static str>,
) -> Case {
    with(name, has.into_iter().map(Expect::Has).collect(), move |c| {
        let mut g = group(subject, &[first, subject], 9, 2);
        if let Some((rows, notes)) = changing {
            g["change_rows"] = json!(rows);
            g["change_notes"] = json!(notes);
        }
        c.split = json!({"groups": [g], "total_groups": 1});
        put(
            c,
            "repair_judged",
            vec![judged(subject, &[first, subject], "same_name")],
        );
    })
}

/// C-CARD-POLISH1 W3 · W4 · W5: no note number on the card, a 「근거」 link instead; the work line
/// names a project and a day once; the guide lines are plain words.
fn polish_scenes() -> Vec<Case> {
    let obsidian = r#"{"note_lang": "ko", "card": {"note_links": {"obsidian": {"vault": "내 볼트", "folder": "wiki"}}}}"#;
    vec![
        // same meaning, same word: the accept / reject pair reads 채택 / 거절 on every lane
        with(
            "polish-the-same-meaning-wears-the-same-button-word",
            vec![
                Expect::Has("\"text\":\"채택\""),
                Expect::Has("\"text\":\"거절\""),
                Expect::Lacks("\"text\":\"실행\""),
                Expect::Lacks("\"text\":\"맞아요\""),
                Expect::Lacks("\"text\":\"아니에요\""),
            ],
            |_| {},
        ),
        // 「`변종` → `대표`」: no particle after a name, so no name is read by a rule that gets
        // English wrong (「oh-my-boring 로」); the counts are what changes.
        particle_scene(
            "polish-an-english-name-takes-no-particle",
            "oh-my-boring",
            "Oh My Boring",
            Some((4, 2)),
            vec![
                "`Oh My Boring` → `oh-my-boring`",
                "기록 4건(노트 2개)의 철자를 바꿉니다",
            ],
        ),
        particle_scene(
            "polish-a-korean-name-takes-no-particle",
            "배포점",
            "배포 점검",
            Some((1_200, 7)),
            vec![
                "`배포 점검` → `배포점`",
                "기록 1,200건(노트 7개)의 철자를 바꿉니다",
            ],
        ),
        // an older engine sends no counts: the total would count rows that stay, so none is said
        particle_scene(
            "polish-an-older-engine-without-the-counts-says-no-count",
            "deploy",
            "Main-N",
            None,
            vec!["`Main-N` → `deploy`", "철자를 바꿉니다"],
        ),
        with(
            "polish-a-group-with-many-spellings-lists-all-that-change",
            vec![
                Expect::Has("`claude md`, `claude-md` → `claude.md`"),
                Expect::Has("기록 2건(노트 2개)의 철자를 바꿉니다"),
                Expect::Lacks("158건"),
            ],
            |c| {
                let mut g = group(
                    "claude.md",
                    &["claude md", "claude-md", "claude.md"],
                    158,
                    40,
                );
                g["change_rows"] = json!(2);
                g["change_notes"] = json!(2);
                c.split = json!({"groups": [g], "total_groups": 1});
                put(
                    c,
                    "repair_judged",
                    vec![judged(
                        "claude.md",
                        &["claude md", "claude-md", "claude.md"],
                        "same_name",
                    )],
                );
            },
        ),
        // the 7-day rest and the old button still find a group whose name is not the folded name
        with(
            "polish-a-hold-under-the-folded-name-rests-a-group-named-by-a-tie-leader",
            vec![Expect::Lacks("Claude_MD")],
            |c| {
                let mut g = group("Claude_MD", &["Claude_MD", "claude md"], 2, 2);
                g["change_rows"] = json!(1);
                g["change_notes"] = json!(1);
                c.split = json!({"groups": [g], "total_groups": 1});
                put(
                    c,
                    "repair_judged",
                    vec![judged(
                        "Claude_MD",
                        &["Claude_MD", "claude md"],
                        "same_name",
                    )],
                );
                put(
                    c,
                    "repair_reviewed",
                    vec![ev(TODAY_AT, &json!({"subject": "claude-md"}))],
                );
            },
        ),
        with(
            "polish-evidence-is-a-link-when-a-note-link-is-configured",
            vec![
                Expect::Has("|근거> · 1/1"),
                Expect::Has("\"type\":\"link\""),
                Expect::Lacks("`wiki-0100`"),
                Expect::Lacks("wiki-0100 L1"),
            ],
            |c| {
                config(c, obsidian);
                put(
                    c,
                    "card_proposal",
                    vec![posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT)],
                );
            },
        ),
        with(
            "polish-evidence-without-a-link-spells-no-number",
            vec![
                Expect::Has("근거 · 1번째 줄"),
                Expect::Lacks("wiki-0100 L1"),
                Expect::Lacks("`wiki-0100`"),
            ],
            |c| {
                put(
                    c,
                    "card_proposal",
                    vec![posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT)],
                );
            },
        ),
        with(
            "polish-a-replaced-note-says-so-without-its-number",
            vec![
                Expect::Has("더 새 노트로 대체됨"),
                Expect::Lacks("wiki-0602"),
            ],
            |c| {
                let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
                row["attributes"]["evidence"][0]["superseded_by"] = json!(["wiki-0602"]);
                put(c, "card_proposal", vec![row]);
            },
        ),
        with(
            "polish-a-per-note-lead-in-is-taken-out-of-the-reason",
            vec![
                Expect::Has("근거: 「인계 노트대로 이어갑니다.」"),
                Expect::Lacks("wiki-00000048617"),
            ],
            |c| {
                put(
                    c,
                    "verdict_proposed",
                    vec![proposed(
                        "pw-1",
                        R1,
                        "used",
                        "Per wiki-00000048617 인계 노트대로 이어갑니다.",
                        TODAY_AT,
                    )],
                );
            },
        ),
        with(
            "polish-a-reason-that-is-only-a-number-shows-no-quote",
            vec![
                Expect::Lacks("wiki-00000049012"),
                Expect::Lacks("근거: 「근거 노트는"),
            ],
            |c| {
                put(
                    c,
                    "verdict_proposed",
                    vec![proposed(
                        "pw-2",
                        R1,
                        "used",
                        "근거 노트는 wiki-00000049012 입니다.",
                        TODAY_AT,
                    )],
                );
            },
        ),
        with(
            "polish-a-judgment-reason-that-is-only-a-number-keeps-the-verdict",
            vec![
                Expect::Has("*같은 이름*\\n이렇게 적혀 있어요"),
                Expect::Lacks("wiki-00000049012"),
            ],
            |c| {
                put(
                    c,
                    "repair_judged",
                    vec![ev(
                        TODAY_AT,
                        &json!({"prompt_version": 2, "subject": "배포 점검",
                            "variants": ["배포 점검", "배포점검"], "verdict": "same_name",
                            "reason": "근거 노트는 wiki-00000049012 입니다."}),
                    )],
                );
            },
        ),
        with(
            "polish-a-work-line-names-the-project-and-day-once",
            vec![
                Expect::Has("작업: 배포 점검 정리 (alpha, 2026-10-05)"),
                Expect::Lacks("alpha · 10-05 · 배포 점검 정리"),
            ],
            |c| {
                for (path, text) in &mut c.notes {
                    if path == "wiki/wiki-00000000900.md" {
                        *text =
                            session_note("s-1", "2026-10-05", "배포 점검 정리 (alpha, 2026-10-05)");
                    }
                }
            },
        ),
    ]
}

fn link_scenes() -> Vec<Case> {
    vec![
        with(
            "note-links-obsidian-and-file",
            vec![Expect::Has("obsidian://open?vault=")],
            |c| {
                config(
                    c,
                    r#"{"note_lang": "ko", "card": {"note_links": {"obsidian": {"vault": "내 볼트", "folder": "wiki"},
                    "file": {"folder": "/Users/me/vault dir", "editor": "cursor"}}}}"#,
                );
            },
        ),
        with(
            "note-links-obsidian-without-folder",
            vec![Expect::Has("file=wiki-0100")],
            |c| {
                config(
                    c,
                    r#"{"card": {"note_links": {"obsidian": {"vault": "v"}}}}"#,
                );
            },
        ),
        with(
            "note-links-file-default-editor",
            vec![Expect::Has("vscode://file")],
            |c| {
                config(
                    c,
                    r#"{"card": {"note_links": {"file": {"folder": "/abs"}}}}"#,
                );
            },
        ),
        with(
            "note-links-english-words",
            vec![Expect::Has("Open in Obsidian")],
            |c| {
                config(
                    c,
                    r#"{"note_lang": "en", "card": {"note_links": {"obsidian": {"vault": "v", "folder": ""}, "file": {"folder": "/abs"}}}}"#,
                );
            },
        ),
        with("note-links-japanese-words", vec![], |c| {
            config(
                c,
                r#"{"note_lang": "ja", "card": {"note_links": {"obsidian": {"vault": "v"}, "file": {"folder": "/abs", "editor": "zed"}}}}"#,
            );
        }),
        with(
            "note-links-ignored-entries-say-why",
            vec![Expect::Stderr("[boring_config] card.note_links.")],
            |c| {
                config(
                    c,
                    r#"{"card": {"note_links": {"obsidian": {"vault": ""}, "file": {"folder": "~/x"}, "other": {}, "bad": 5}}}"#,
                );
            },
        ),
        with(
            "note-links-card-not-an-object",
            vec![Expect::Stderr("[boring_config] card must be an object")],
            |c| {
                config(c, r#"{"card": 5}"#);
            },
        ),
        with(
            "note-links-not-an-object",
            vec![Expect::Stderr("[boring_config]")],
            |c| {
                config(c, r#"{"card": {"note_links": []}}"#);
            },
        ),
        with("note-links-null", vec![], |c| {
            config(c, r#"{"card": {"note_links": null}}"#);
        }),
        with(
            "note-links-on-the-review-rows-too",
            vec![Expect::Has("wiki-00000000101")],
            |c| {
                config(
                    c,
                    r#"{"card": {"note_links": {"obsidian": {"vault": "v", "folder": "w"}}}}"#,
                );
            },
        ),
    ]
}

fn door_scenes() -> Vec<Case> {
    vec![
        dies("registers-500", Crash::With("HTTP Error 500"), |c| {
            c.over
                .push(over("POST", "/risks", "", Resp::Json(500, json!({}))));
        }),
        dies(
            "projects-500",
            Crash::With("/projects?active_days=14"),
            |c| {
                c.over
                    .push(over("GET", "/projects", "", Resp::Json(500, json!({}))));
            },
        ),
        dies("approved-500", Crash::With("/approved"), |c| {
            c.over
                .push(over("GET", "/approved", "", Resp::Json(500, json!({}))));
        }),
        dies(
            "history-card-proposal-500",
            Crash::With("event=card_proposal&since_hours=191"),
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "event=card_proposal&since_hours=191",
                    Resp::Json(500, json!({})),
                ));
            },
        ),
        dies("history-verdict-without-a-proposal", Crash::Same, |c| {
            put(
                c,
                "card_verdict",
                vec![ev(
                    TODAY_AT,
                    &json!({"card_ts": "no-such-card", "idx": 3, "choice": "do"}),
                )],
            );
        }),
        with(
            "approved-note-gone-from-the-registers-counts-done",
            vec![Expect::Has("지난번에 승인한 1건 · 끝남 1 · 아직 0")],
            |c| {
                c.approved = vec![json!({"session": "s-9", "note": NOTE_B, "at": YESTERDAY_AT})];
            },
        ),
        with(
            "approved-note-still-in-the-registers-is-pending",
            vec![Expect::Has("지난번에 승인한 1건 · 끝남 0 · 아직 1")],
            |_| {},
        ),
        with(
            "claim-source-500-with-approvals-leaves-it-unknown",
            vec![],
            |c| {
                c.over
                    .push(over("GET", "/claim-source", "", Resp::Json(500, json!({}))));
            },
        ),
        with(
            "no-approvals-no-confirmation-line",
            vec![Expect::Lacks("지난번에 승인한")],
            |c| {
                c.approved.clear();
            },
        ),
        with("two-projects", vec![], |c| {
            c.projects = vec!["alpha", "beta"];
            c.registers.push((
                "beta",
                "stalled",
                json!({"answer": "정체", "sources": ["릴리스 노트 정체"]}),
            ));
            c.claims
                .push(("릴리스 노트 정체".to_owned(), NOTE_B.to_owned()));
        }),
    ]
}

// ───────────────────────── the fake door ─────────────────────────

#[derive(Clone, PartialEq, Debug)]
struct Seen {
    method: String,
    target: String,
    content_type: Option<String>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct DoorFake {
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

impl DoorFake {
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
async fn door_conn(mut stream: tokio::net::TcpStream, fake: DoorFake) {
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
        let mut close = false;
        for line in lines {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            match k.as_str() {
                "content-length" => length = v.parse().unwrap_or(0),
                "content-type" => content_type = Some(v.to_owned()),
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

async fn serve_door(fake: DoorFake) -> String {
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
            tokio::spawn(door_conn(stream, fake.clone()));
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
    door: Vec<Seen>,
    spool: Option<Vec<u8>>,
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
        if rel.ends_with("bad-utf8.md") {
            std::fs::write(
                &path,
                [
                    b"---\ntitle: x\nomb_session_id: s-1\n---\n".as_slice(),
                    b"\xff\xfe\n",
                ]
                .concat(),
            )
            .unwrap();
        } else {
            std::fs::write(&path, text).unwrap();
        }
    }
}

fn build_shared(dir: &Path, case: &Case) -> Shared {
    let vault = dir.join("vault");
    let config = dir.join("boring.json");
    if case.vault_kind == Vault::Notes {
        write_notes(&vault, &case.notes);
    }
    if let Some(bytes) = &case.config {
        std::fs::write(&config, bytes).unwrap();
    }
    Shared { vault, config }
}

fn spool_path(world: &Path) -> PathBuf {
    world.join("events.ndjson")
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

fn run_side(python_side: bool, case: &Case, world: &Path, door: &str, shared: &Shared) -> Out {
    assert_fake("the door", door);
    let mut cmd = if python_side {
        let mut c = Command::new(python());
        c.arg(root().join("agents/slack/card.py"));
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.args(["card", "morning", "--render-only", "--now", &case.now]);
        c
    };
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", world)
        .env("BORING_EVENT_LOG", spool_path(world))
        .env("BORING_VAULT_DIR", &shared.vault)
        // reqwest and urllib send what is not loopback to the proxy; the fake is loopback
        .env("HTTP_PROXY", &case.proxy)
        .env("HTTPS_PROXY", &case.proxy)
        .env("http_proxy", &case.proxy)
        .env("https_proxy", &case.proxy)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        // the render-only card calls no model; a call would find nothing here
        .env("OLLAMA_HOST", "127.0.0.1:9")
        .current_dir(world)
        .stdin(Stdio::null());
    if case.config.is_some() {
        cmd.env("BORING_CONFIG", &shared.config);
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
        cmd.env("CARD_RENDER_ONLY", "1")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("NO_COLOR", "1")
            .env("PYTHONPATH", fixtures())
            .env("MORNING_RENDER_PARITY_NOW", &case.now);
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
/// the card itself says stays whole.
fn stderr_lines(text: &str) -> Vec<String> {
    const LIBRARY: [&str; 6] = [
        "urlopen error",
        "Connection refused",
        "Remote end closed",
        "RemoteDisconnected",
        "IncompleteRead",
        "error sending request",
    ];
    text.lines()
        .map(|line| {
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

/// The end of a traceback: langgraph adds a note line (`During task with name ...`) after the
/// exception's own line, so the message is looked for in the last few lines.
fn last_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join("\n")
}

struct Verdict {
    name: String,
    diffs: Vec<String>,
    rust: (i32, String),
}

/// The Rust side's one JSON line, as a tree.
fn drawn(stdout: &[u8]) -> Option<Value> {
    serde_json::from_slice(stdout).ok()
}

fn blocks_text(card: &Value) -> String {
    card["blocks"].to_string()
}

fn check(card: &Value, stderr: &str, expect: &Expect) -> Option<String> {
    let text = blocks_text(card);
    match expect {
        Expect::Has(needle) if !text.contains(needle) => Some(format!("the card lacks {needle:?}")),
        Expect::Lacks(needle) if text.contains(needle) => Some(format!("the card has {needle:?}")),
        Expect::Fit(key, want) if card["fit"][key].as_i64() != Some(*want) => {
            Some(format!("fit.{key} is {}, wanted {want}", card["fit"][key]))
        }
        Expect::LeftOut(n) if card["left_out_rows"].as_array().map(Vec::len) != Some(*n) => {
            Some(format!(
                "left_out_rows is {}, wanted {n} rows",
                card["left_out_rows"]
            ))
        }
        Expect::Blocks(n) if card["blocks"].as_array().map(Vec::len) != Some(*n) => Some(format!(
            "the card has {:?} blocks, wanted {n}",
            card["blocks"].as_array().map(Vec::len)
        )),
        Expect::Stderr(needle) if !stderr.contains(needle) => {
            Some(format!("stderr lacks {needle:?}: {stderr:?}"))
        }
        _ => None,
    }
}

async fn run_case(case: Case, work: PathBuf) -> Verdict {
    let door_seen = Arc::new(Mutex::new(Vec::new()));
    let door_fake = DoorFake {
        case: Arc::new(case.clone()),
        seen: Arc::clone(&door_seen),
    };
    let door = Arc::new(serve_door(door_fake).await);

    let dir = work.join(case.name.replace([' ', '/'], "_"));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let shared = Arc::new(build_shared(&dir, &case));
    let mut sides = Vec::new();
    for python_side in [true, false] {
        let world = dir.join(if python_side { "py" } else { "rs" });
        std::fs::create_dir_all(&world).unwrap();
        door_seen.lock().unwrap().clear();
        let (c, w, d, s) = (
            case.clone(),
            world.clone(),
            Arc::clone(&door),
            Arc::clone(&shared),
        );
        let out = tokio::task::spawn_blocking(move || run_side(python_side, &c, &w, &d, &s))
            .await
            .unwrap();
        sides.push(Side {
            out,
            door: door_seen.lock().unwrap().clone(),
            spool: std::fs::read(spool_path(&world)).ok(),
        });
    }
    let (py, rs) = (&sides[0], &sides[1]);
    if std::env::var_os("MORNING_RENDER_PARITY_DUMP").is_some() {
        println!(
            "DUMP {} {}",
            case.name,
            String::from_utf8_lossy(&rs.out.stdout)
        );
    }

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
    if py.door != rs.door {
        let show = |seen: &[Seen]| {
            seen.iter()
                .map(|s| {
                    format!(
                        "\n    {} {} ct={:?} body={}",
                        s.method,
                        s.target,
                        s.content_type,
                        text(&s.body)
                    )
                })
                .collect::<String>()
        };
        diffs.push(format!(
            "door requests\n  py:{}\n  rs:{}",
            show(&py.door),
            show(&rs.door)
        ));
    }
    if py.spool.is_some() || rs.spool.is_some() {
        diffs.push(format!(
            "a render-only run wrote an event: py {:?} rs {:?}",
            py.spool.as_deref().map(text),
            rs.spool.as_deref().map(text)
        ));
    }
    if rs
        .door
        .iter()
        .any(|s| s.method != "GET" && s.method != "POST")
        || rs
            .door
            .iter()
            .any(|s| s.method == "POST" && s.target == "/events")
    {
        diffs.push("the Rust side wrote to the door".to_owned());
    }
    if rs.out.code != case.exit {
        diffs.push(format!(
            "expected exit {}, rust gave {}: Python and Rust agree on a result nobody expects",
            case.exit, rs.out.code
        ));
    }
    let card = drawn(&rs.out.stdout);
    if case.exit == 0 && card.is_none() {
        diffs.push(format!(
            "rust's stdout is not one JSON line: {:?}",
            text(&rs.out.stdout)
        ));
    }
    if let Some(card) = &card {
        for expect in &case.expect {
            if let Some(why) = check(card, &rs.out.stderr, expect) {
                diffs.push(why);
            }
        }
    }
    let shown = card.as_ref().map_or_else(
        || last_lines(&rs.out.stderr).replace('\n', " | "),
        |c| {
            format!(
                "chars {} text_max {} blocks {} left out {} samples {}",
                c["card_chars"],
                c["fit"]["text_max"],
                c["blocks"].as_array().map_or(0, Vec::len),
                c["left_out_rows"].as_array().map_or(0, Vec::len),
                c["fit"]["samples_shown"]
            )
        },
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
            println!("PASS {:60} exit {} | {}", v.name, v.rust.0, v.rust.1);
        } else {
            failures.push(format!("FAIL {}\n{}", v.name, v.diffs.join("\n")));
        }
    }
    let matched = verdicts.len() - failures.len();
    println!("PARITY {matched} of {} cases match", verdicts.len());
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_morning_card_draws_like_card_py_render_only() {
    let mut cases = scenes();
    let names: std::collections::HashSet<_> = cases.iter().map(|c| c.name.clone()).collect();
    assert_eq!(names.len(), cases.len(), "two scenes share a name");
    // For iterating by hand only: MORNING_RENDER_PARITY_ONLY=<part of a case name>.
    if let Ok(only) = std::env::var("MORNING_RENDER_PARITY_ONLY") {
        cases.retain(|c| c.name.contains(&only));
        assert!(!cases.is_empty(), "no case name contains {only:?}");
    }
    let verdicts = run_all(cases).await;
    report(&verdicts);
}

/// The guard under every case: an address that is not on this machine goes to the proxy the
/// harness names and nowhere else. The door's address is a name that cannot resolve (`.invalid`)
/// and the proxy hangs up, so each side must try the proxy (a connection counted there), reach no
/// fake, and give up in seconds with the same exit code.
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
            run_side(python_side, &c, &w, "http://door.invalid:5555", &s)
        })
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
        assert_eq!(out.code, 1, "{side}: stderr {}", out.stderr);
        assert!(out.stdout.is_empty(), "{side}: drew a card with no door");
    }
}

/// The confirmation line: one approved note the registers still carry.
fn confirm(c: &mut Case) {
    c.registers = vec![(
        "alpha",
        "risks",
        json!({"answer": "위험 목록", "sources": [SUBJECT_A]}),
    )];
    c.claims = vec![(SUBJECT_A.to_owned(), NOTE_A.to_owned())];
    c.approved = vec![json!({"session": "s-9", "note": NOTE_A, "at": YESTERDAY_AT})];
}

const LONG_TITLE_NOTE: &str = "/vault/wiki/wiki-00000000300.md";

/// Three advice rows, one review row whose note title is long enough for `text_max` to cut.
fn text_world(c: &mut Case, pad: usize) {
    empty(c);
    confirm(c);
    put(c, "card_proposal", tiny_advice(3, TODAY_AT, pad));
    let words: Vec<String> = (0..160).map(|i| format!("w{}", i % 10)).collect();
    c.notes.push((
        "wiki/wiki-00000000300.md".to_owned(),
        note_text(&words.join(" "), &["본문"]),
    ));
    put(
        c,
        "verdict_proposed",
        vec![proposed(
            "t-1",
            LONG_TITLE_NOTE,
            "contested",
            "노트가 낡았다.",
            YESTERDAY_AT,
        )],
    );
}

/// Two repairs, three review rows and two samples, two advice rows: every lane the fit can drop.
fn full_world(c: &mut Case, pad: usize) {
    empty(c);
    confirm(c);
    let (split, judgments) = judged_groups(2);
    c.split = split;
    put(c, "repair_judged", judgments);
    add_proposals(c, 5, "used");
    put(c, "card_proposal", tiny_advice(2, TODAY_AT, pad));
}

/// A scene on [`text_world`]. Its size, with `pad` ASCII characters on one field `text_max` does
/// not cut: 4136 chars at `text_max` 200 (the text is no longer shortened to fit, so that is the
/// only size); the pads below land the first attempt on exactly 9000 or 9001.
fn text_scene(name: &str, pad: usize, expect: Vec<Expect>) -> Case {
    with(name, expect, |c| text_world(c, pad))
}

/// A scene on [`full_world`]: 8775 chars as drawn, 8267 with the second sample out, then each row
/// the fit gives up (reviews 7557 / 6618 / 5679, repairs 4928 / 3948, advice 3288 / 2399); a pad
/// of `9000 - size` makes that step fit on the character.
fn full_scene(name: &str, pad: usize, expect: Vec<Expect>) -> Case {
    with(name, expect, |c| full_world(c, pad))
}

/// One posted proposal whose note is `n` Korean characters (three bytes each, so the button value
/// is far over 2000 bytes while `{"lane":"advice","note":"…"}` is 27 + `n` characters).
fn korean_advice_note(c: &mut Case, n: usize) {
    empty(c);
    let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
    row["attributes"]["note"] = json!(format!("/vault/wiki/{}.md", "가".repeat(n)));
    put(c, "card_proposal", vec![row]);
}

/// Two cards recorded either side of KST midnight (14:59:59Z and 15:00:00Z on the 5th); the run's
/// clock decides which of them is "today".
fn clock_scene(name: &str, now: &str, has: &'static str, lacks: &'static str) -> Case {
    with(name, vec![Expect::Has(has), Expect::Lacks(lacks)], |c| {
        now.clone_into(&mut c.now);
        put(
            c,
            "card_proposal",
            vec![
                posted(
                    "1790000000.000100",
                    0,
                    NOTE_A,
                    "alpha",
                    "2026-10-05T14:59:59+00:00",
                ),
                posted(
                    "1790000100.000100",
                    0,
                    NOTE_B,
                    "alpha",
                    "2026-10-05T15:00:00+00:00",
                ),
            ],
        );
    })
}

fn korean_value_scene(name: &str, n: usize, shed: usize) -> Case {
    with(
        name,
        vec![Expect::Fit("left_out_advice", shed as i64)],
        |c| {
            korean_advice_note(c, n);
        },
    )
}

/// Three review rows and one sample whose session id is `n` Korean characters: the sample's
/// buttons carry that id in their value.
fn korean_sample_session(c: &mut Case, n: usize) {
    empty(c);
    let mut rows: Vec<Value> = (0..3)
        .map(|i| {
            proposed(
                &format!("c-{i}"),
                &format!("/vault/wiki/wiki-00000000{}.md", 400 + i),
                "contested",
                "노트가 낡았다.",
                TODAY_AT,
            )
        })
        .collect();
    rows.push(proposed(
        &"가".repeat(n),
        "/vault/wiki/wiki-00000000500.md",
        "used",
        "노트를 읽었다.",
        YESTERDAY_AT,
    ));
    put(c, "verdict_proposed", rows);
}

fn fit_scenes() -> Vec<Case> {
    vec![
        text_scene(
            "fit-first-attempt-exactly-9000",
            4867,
            vec![
                Expect::Fit("chars", 9000),
                Expect::Fit("text_max", 200),
                Expect::LeftOut(0),
            ],
        ),
        // C-CARD-POLISH1 W4: one char over no longer shrinks the prose to 120 and then 70 — the
        // text stays at 200 and the review row goes to 더보기.
        text_scene(
            "fit-9001-keeps-the-text-at-200-and-gives-up-the-review-row",
            4868,
            vec![
                Expect::Fit("chars", 8132),
                Expect::Fit("text_max", 200),
                Expect::LeftOut(1),
                Expect::Has("1건 더 있어요"),
                Expect::Lacks("카드 상한"),
            ],
        ),
        full_scene(
            "fit-whole-card-with-every-lane",
            0,
            vec![
                Expect::Fit("chars", 8712),
                Expect::Fit("samples_shown", 2),
                Expect::LeftOut(0),
            ],
        ),
        full_scene(
            "fit-second-sample-goes-first",
            289,
            vec![
                Expect::Fit("chars", 8496),
                Expect::Fit("text_max", 200),
                Expect::Fit("samples_asked", 2),
                Expect::Fit("samples_shown", 1),
            ],
        ),
        full_scene(
            "fit-one-review-row-goes-next-exactly-9000",
            1500,
            vec![
                Expect::Fit("chars", 9000),
                Expect::Fit("left_out_reviews", 1),
                Expect::Fit("samples_shown", 1),
            ],
        ),
        full_scene(
            "fit-one-char-more-and-a-second-review-row-goes",
            1501,
            vec![
                Expect::Fit("chars", 8065),
                Expect::Fit("left_out_reviews", 2),
            ],
        ),
        full_scene(
            "fit-two-review-rows-exactly-9000",
            2436,
            vec![
                Expect::Fit("chars", 9000),
                Expect::Fit("left_out_reviews", 2),
            ],
        ),
        full_scene(
            "fit-every-review-row-exactly-9000",
            3372,
            vec![
                Expect::Fit("chars", 9000),
                Expect::Fit("left_out_reviews", 3),
                Expect::Fit("left_out_repairs", 0),
            ],
        ),
        full_scene(
            "fit-one-repair-row-exactly-9000",
            4099,
            vec![
                Expect::Fit("chars", 9000),
                Expect::Fit("left_out_repairs", 1),
                Expect::Fit("left_out_reviews", 3),
            ],
        ),
        full_scene(
            "fit-every-repair-row-exactly-9000",
            5055,
            vec![
                Expect::Fit("chars", 9000),
                Expect::Fit("left_out_repairs", 2),
                Expect::Fit("left_out_advice", 0),
            ],
        ),
        full_scene(
            "fit-one-advice-row-exactly-9000",
            5715,
            vec![
                Expect::Fit("chars", 9000),
                Expect::Fit("left_out_advice", 1),
            ],
        ),
        full_scene(
            "fit-every-advice-row-goes-last",
            5716,
            vec![
                Expect::Fit("chars", 2396),
                Expect::Fit("left_out_advice", 2),
            ],
        ),
        with(
            "blocks-exactly-fifty-fit",
            vec![
                Expect::Blocks(50),
                Expect::LeftOut(0),
                Expect::Fit("chars", 8510),
            ],
            |c| {
                empty(c);
                put(c, "card_proposal", tiny_advice(8, TODAY_AT, 0));
                let (split, judgments) = judged_groups(1);
                c.split = split;
                put(c, "repair_judged", judgments);
            },
        ),
        with(
            "blocks-fifty-one-leave-a-row-out-though-the-chars-fit",
            vec![
                Expect::Blocks(47),
                Expect::LeftOut(1),
                Expect::Fit("chars", 7942),
            ],
            |c| {
                empty(c);
                confirm(c);
                put(c, "card_proposal", tiny_advice(8, TODAY_AT, 0));
                let (split, judgments) = judged_groups(1);
                c.split = split;
                put(c, "repair_judged", judgments);
            },
        ),
        with(
            "blocks-fifty-and-chars-exactly-9000",
            vec![
                Expect::Blocks(50),
                Expect::LeftOut(0),
                Expect::Fit("chars", 9000),
            ],
            |c| {
                empty(c);
                confirm(c);
                put(c, "card_proposal", tiny_advice(5, TODAY_AT, 128));
                let (split, judgments) = judged_groups(3);
                c.split = split;
                put(c, "repair_judged", judgments);
                add_proposals(c, 1, "used");
            },
        ),
        with(
            "blocks-fifty-and-chars-9001-gives-up-the-review-row",
            vec![Expect::LeftOut(1), Expect::Fit("left_out_reviews", 1)],
            |c| {
                empty(c);
                confirm(c);
                put(c, "card_proposal", tiny_advice(5, TODAY_AT, 129));
                let (split, judgments) = judged_groups(3);
                c.split = split;
                put(c, "repair_judged", judgments);
                add_proposals(c, 1, "used");
            },
        ),
        dies(
            "nothing-fits-a-sample-reason-over-the-budget",
            Crash::With("every row left out, over 9000"),
            |c| {
                empty(c);
                let sentence = "이 노트를 읽고 배포 절차를 바꿨다. ".repeat(600);
                let mut rows: Vec<Value> = (0..3)
                    .map(|i| {
                        proposed(
                            &format!("c-{i}"),
                            &format!("/vault/wiki/wiki-00000000{}.md", 400 + i),
                            "contested",
                            "노트가 낡았다.",
                            TODAY_AT,
                        )
                    })
                    .collect();
                rows.push(proposed(
                    "long-1",
                    "/vault/wiki/wiki-00000000500.md",
                    "used",
                    &sentence,
                    YESTERDAY_AT,
                ));
                put(c, "verdict_proposed", rows);
            },
        ),
        with(
            "button-value-exactly-2000-passes",
            vec![Expect::Fit("left_out_advice", 0)],
            |c| {
                empty(c);
                let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
                row["attributes"]["note"] = json!(format!("/vault/wiki/{}.md", "n".repeat(1973)));
                put(c, "card_proposal", vec![row]);
            },
        ),
        dies(
            "button-value-2001-is-refused",
            Crash::With("button value over 2000 chars"),
            |c| {
                empty(c);
                let mut row = posted(CARD_TS, 0, NOTE_A, "alpha", TODAY_AT);
                row["attributes"]["note"] = json!(format!("/vault/wiki/{}.md", "n".repeat(1974)));
                put(c, "card_proposal", vec![row]);
            },
        ),
        korean_value_scene("button-value-korean-1999-passes", 1972, 0),
        korean_value_scene("button-value-korean-2000-passes", 1973, 0),
        dies(
            "button-value-korean-2001-is-refused",
            Crash::With("button value over 2000 chars"),
            |c| korean_advice_note(c, 1974),
        ),
        with(
            "button-value-korean-sample-1999-passes",
            vec![Expect::Fit("samples_shown", 1)],
            |c| korean_sample_session(c, 1910),
        ),
        with(
            "button-value-korean-sample-2000-passes",
            vec![Expect::Fit("samples_shown", 1)],
            |c| korean_sample_session(c, 1911),
        ),
        dies(
            "button-value-korean-sample-2001-is-refused",
            Crash::With("button value over 2000 chars"),
            |c| korean_sample_session(c, 1912),
        ),
        clock_scene(
            "clock-one-second-before-kst-midnight-is-still-yesterday",
            "2026-10-05T14:59:59+00:00",
            "note\\\":\\\"wiki-0100\\\"",
            "note\\\":\\\"wiki-0200\\\"",
        ),
        clock_scene(
            "clock-at-kst-midnight-is-the-new-day",
            "2026-10-05T15:00:00+00:00",
            "note\\\":\\\"wiki-0200\\\"",
            "note\\\":\\\"wiki-0100\\\"",
        ),
    ]
}
