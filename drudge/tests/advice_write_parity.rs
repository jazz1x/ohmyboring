//! `drudge card advice-write` against `agents/slack/card_advice_write.py` — same door, same model,
//! same vault.
//!
//! Every case builds a shared world (a vault of notes, an optional `boring.json`) and starts two
//! fakes: the door and Ollama (`/api/chat`). The Python script and the Rust card run against them in
//! turn with the clock pinned. Compared: stdout bytes, exit code, every request the door saw
//! (method, path and query, content-type, body bytes — the events it was sent included, field order
//! and all), the event spool, stderr by its line prefixes (the tail of a transport error is the HTTP
//! library's own wording), and what each side asked Ollama: model, messages, format, temperature,
//! num_ctx, think (the wire around them is langchain's, not ours). The scenes are
//! `agents/slack/test_card_advice_write.py`'s (Invoker, InternalNames, Revise, MainTests) plus the
//! ways a door, a model, a note or a history row can go wrong that its mocks do not reach.
//! `WrittenProposals` is the card's read side of the stored rows (S9-4) and is not ported here.
//!
//! Python is `$ADVICE_WRITE_PARITY_PYTHON`, else the checkout's `.venv/bin/python`, else `python3`;
//! it needs the repo's dependencies (pydantic, langchain_ollama, langgraph, ollama, httpx). A python
//! that cannot start or import them is a red test, naming the module, never a skip. No case talks to
//! a real Ollama or door: both sides are pointed at fakes through `OLLAMA_HOST` and
//! `BORING_DOOR_URL`, and what is not loopback goes to a proxy that nobody listens on.
//!
//! Where Python dies with a traceback (an exception nothing catches) the Rust side prints one line
//! and exits 1 as well: those scenes compare the exit code and the last line's message, not the
//! traceback around it.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::format_collect,
    clippy::format_push_string,
    clippy::panic,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    clippy::too_many_arguments
)]

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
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
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/advice_write_parity")
}

fn python() -> String {
    if let Ok(p) = std::env::var("ADVICE_WRITE_PARITY_PYTHON") {
        return p;
    }
    let venv = root().join(".venv/bin/python");
    if venv.exists() {
        return venv.to_string_lossy().into_owned();
    }
    "python3".to_owned()
}

/// The Python side needs the repo's dependencies; checked once so a missing one is one clear
/// failure and not a hundred diffs.
fn python_ready() {
    static CHECKED: OnceLock<()> = OnceLock::new();
    CHECKED.get_or_init(|| {
        let out = Command::new(python())
            .args([
                "-c",
                "import pydantic, httpx, ollama, langchain_core, langchain_ollama, langgraph, sitecustomize; print(sitecustomize.__file__)",
            ])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("PYTHONPATH", fixtures())
            .output()
            .unwrap_or_else(|e| panic!("cannot start python ({}): {e}", python()));
        assert!(
            out.status.success(),
            "python ({}) cannot import what card_advice_write needs: {}",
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

/// One answer of the fake Ollama; a case lists them per call and the last one repeats.
#[derive(Clone)]
enum Ollama {
    /// NDJSON chunks, one per piece of text, then the closing `done: true` chunk.
    Stream(Vec<String>),
    /// A status and a body, whatever they are.
    Raw(u16, Vec<u8>),
}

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
    Empty,
    /// Only a directory whose name ends in `.md`.
    MdDir,
    /// The notes sit under `$HOME/oh-my-boring/vault` and `BORING_VAULT_DIR` is not set.
    Home,
}

#[derive(Clone, Copy)]
enum DoorEnv {
    Set,
    Slash,
    Missing,
    Empty,
}

#[derive(Clone, Copy)]
enum Crash {
    No,
    /// Python dies with a traceback and so does Rust (exit 1); only the exit code is compared.
    Any,
    /// ... and the last line of both carries this text.
    With(&'static str),
}

#[derive(Clone)]
struct Case {
    name: String,
    over: Vec<Over>,
    projects: Vec<&'static str>,
    /// (project, register name, the door's answer)
    registers: Vec<(&'static str, &'static str, Value)>,
    claims: Vec<(String, String)>,
    /// (query, hits)
    searches: Vec<(String, Vec<Value>)>,
    /// (project, the door's `/decisions` answer)
    decisions: Vec<(&'static str, Value)>,
    approved: Vec<Value>,
    /// (event name, entries)
    events: Vec<(&'static str, Vec<Value>)>,
    vault_kind: Vault,
    notes: Vec<(String, String)>,
    config: Option<Vec<u8>>,
    ollama: Vec<Ollama>,
    door_env: DoorEnv,
    host_scheme: bool,
    env: Vec<(&'static str, String)>,
    spool_blocked: bool,
    proxy: String,
    /// What both sides must agree on besides each other: exit code, calls to Ollama, crash.
    exit: i32,
    model_calls: usize,
    /// The pinned clock of both sides (an RFC 3339 instant with an offset).
    now: String,
    crash: Crash,
}

const NOTE_A: &str = "/vault/wiki/wiki-0100.md";
const NOTE_B: &str = "/vault/wiki/wiki-0200.md";
const NOTE_C: &str = "/vault/wiki/wiki-0300.md";
const QUOTE_A: &str = "배포 전에 점검표를 훑지 않아 사고가 두 번 났다";
const QUOTE_B: &str = "릴리스 노트는 금요일마다 한 번에 몰아서 쓴다";
const QUOTE_C: &str = "회의록은 담당자가 정해지지 않아 늘 밀린다";
const CROWD_QUOTE: &str = "근거가 되는 줄이 여기에 있다 정말로";
const SUBJECT_A: &str = "배포 점검 누락";
const SUBJECT_B: &str = "릴리스 노트 정체";
const SUBJECT_C: &str = "회의록 담당 공백";

fn note_text(title: &str, lines: &[&str]) -> String {
    format!("---\ntitle: '{title}'\n---\n{}\n", lines.join("\n"))
}

fn default_notes() -> Vec<(String, String)> {
    vec![
        (
            "wiki/wiki-0100.md".to_owned(),
            note_text("배포 점검표", &[QUOTE_A, "점검표는 세 줄이면 충분하다"]),
        ),
        (
            "wiki/wiki-0200.md".to_owned(),
            note_text("릴리스 노트", &[QUOTE_B, "12건이 밀려 있다"]),
        ),
        (
            "wiki/wiki-0300.md".to_owned(),
            note_text("회의록", &[QUOTE_C]),
        ),
    ]
}

fn hit(path: &str, snippet: &str) -> Value {
    json!({
        "id": path, "snippet": snippet, "source_path": path, "project": "alpha",
        "origin": "vault", "used_count": 0, "contested_count": 0, "said_by_owner": false
    })
}

fn hit_a() -> Value {
    hit(NOTE_A, QUOTE_A)
}

fn proposal_json(bottleneck: &str, advice: &str, note: &str, quote: &str) -> String {
    json!({"result": {"kind": "proposal", "bottleneck": bottleneck, "advice": advice,
        "evidence": [{"note": note, "quote": quote}]}})
    .to_string()
}

fn std_proposal() -> String {
    proposal_json(
        "배포 전에 점검표를 훑지 않아 같은 사고가 반복된다",
        "오늘 배포 전에 점검표를 한 번 소리 내어 읽는다",
        NOTE_A,
        QUOTE_A,
    )
}

fn proposal_for(note: &str, quote: &str) -> String {
    proposal_json(
        "이 항목은 담당자 없이 흘러가 같은 문제가 반복된다",
        "오늘 담당자를 한 명 정해 이름을 적어 둔다",
        note,
        quote,
    )
}

fn not_worth(reason: &str) -> String {
    json!({"result": {"kind": "not_worth", "reason": reason}}).to_string()
}

fn clean_revision() -> String {
    json!({"bottleneck": "배포 전에 점검표를 건너뛰어 사고가 되풀이된다",
        "advice": "오늘 배포 전에 점검표를 소리 내어 한 번 읽는다"})
    .to_string()
}

fn stream(answer: &str) -> Ollama {
    let (a, b) = answer.split_at(answer.char_indices().nth(12).map_or(0, |(i, _)| i));
    Ollama::Stream(vec![a.to_owned(), b.to_owned()])
}

fn base() -> Case {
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
        searches: vec![(SUBJECT_A.to_owned(), vec![hit_a()])],
        decisions: Vec::new(),
        approved: Vec::new(),
        events: Vec::new(),
        vault_kind: Vault::Notes,
        notes: default_notes(),
        config: None,
        ollama: vec![stream(&std_proposal()), stream(&clean_revision())],
        door_env: DoorEnv::Set,
        host_scheme: false,
        env: Vec::new(),
        spool_blocked: false,
        proxy: NO_ONE.to_owned(),
        exit: 0,
        model_calls: 2,
        now: NOW.to_owned(),
        crash: Crash::No,
    }
}

fn sc(name: &str, tweak: impl FnOnce(&mut Case)) -> Case {
    let mut case = base();
    name.clone_into(&mut case.name);
    tweak(&mut case);
    case
}

/// A case that stops before the model: the exit code is the whole expectation.
fn stops(name: &str, exit: i32, tweak: impl FnOnce(&mut Case)) -> Case {
    sc(name, |c| {
        c.exit = exit;
        c.model_calls = 0;
        tweak(c);
    })
}

fn crashes(name: &str, why: Crash, calls: usize, tweak: impl FnOnce(&mut Case)) -> Case {
    sc(name, |c| {
        c.exit = 1;
        c.model_calls = calls;
        c.crash = why;
        tweak(c);
    })
}

/// A run that ends 0 with this many model calls and these answers.
fn says(name: &str, answers: &[String], tweak: impl FnOnce(&mut Case)) -> Case {
    sc(name, |c| {
        c.ollama = answers.iter().map(|a| stream(a)).collect();
        c.model_calls = answers.len();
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

/// `n` risk subjects, each with a claim, a search hit and a note of its own.
fn crowd(c: &mut Case, n: usize) {
    let subjects: Vec<String> = (0..n).map(|i| format!("후보 {i:02}")).collect();
    c.registers = vec![(
        "alpha",
        "risks",
        json!({"answer": "위험", "sources": subjects}),
    )];
    c.claims.clear();
    c.searches.clear();
    for (i, s) in subjects.iter().enumerate() {
        let note = format!("/vault/wiki/crowd-{i:02}.md");
        c.claims.push((s.clone(), note.clone()));
        c.searches.push((s.clone(), vec![hit(&note, CROWD_QUOTE)]));
        c.notes.push((
            format!("wiki/crowd-{i:02}.md"),
            note_text("c", &[CROWD_QUOTE]),
        ));
    }
}

fn past_proposal(
    card_ts: &str,
    idx: i64,
    note: &str,
    evidence_note: &str,
    line: i64,
    at: &str,
) -> Value {
    json!({"id": 1, "observed_at": at, "attributes": {
        "card_ts": card_ts, "idx": idx, "note": note, "register": "risks", "project": "alpha",
        "subject": "s", "bottleneck": "b", "advice": "a", "lang": "ko",
        "evidence": [{"note": evidence_note, "quote": "q", "line": line}]}})
}

fn past_verdict(card_ts: &str, idx: i64, choice: &str, at: &str) -> Value {
    json!({"id": 2, "observed_at": at, "attributes":
        {"card_ts": card_ts, "idx": idx, "choice": choice}})
}

// ───────────────────────── the scenes ─────────────────────────

fn scenes() -> Vec<Case> {
    let mut cases = Vec::new();
    cases.extend(environment_scenes());
    cases.extend(register_scenes());
    cases.extend(cross_check_scenes());
    cases.extend(history_scenes());
    cases.extend(advise_scenes());
    cases.extend(answer_scenes());
    cases.extend(resolve_scenes());
    cases.extend(revise_scenes());
    cases.extend(record_scenes());
    cases.extend(ollama_scenes());
    cases
}

fn environment_scenes() -> Vec<Case> {
    vec![
        sc("written-one", |_| {}),
        stops("door-env-missing", 2, |c| c.door_env = DoorEnv::Missing),
        stops("door-env-empty", 2, |c| c.door_env = DoorEnv::Empty),
        // `/events` keeps the slash it was given (`//events`, which the fake does not know), every
        // other read cuts it: both sides stop at the same request
        stops("door-trailing-slash", 3, |c| c.door_env = DoorEnv::Slash),
        sc("ollama-host-with-scheme", |c| c.host_scheme = true),
        stops("ollama-host-port-is-not-a-number", 3, |c| {
            c.env.push(("OLLAMA_HOST", "127.0.0.1:abc".to_owned()));
        }),
        sc("card-model-set", |c| {
            c.env.push(("CARD_MODEL", "custom:7b".to_owned()));
        }),
        sc("card-model-empty", |c| {
            c.env.push(("CARD_MODEL", String::new()));
        }),
        sc("engine-timeout-set", |c| {
            c.env.push(("CARD_ENGINE_TIMEOUT", "5".to_owned()));
        }),
        crashes(
            "engine-timeout-not-a-number",
            Crash::With("could not convert string to float: 'abc'"),
            0,
            |c| c.env.push(("CARD_ENGINE_TIMEOUT", "abc".to_owned())),
        ),
        crashes(
            "repair-timeout-not-a-number",
            Crash::With("could not convert string to float: 'x'"),
            0,
            |c| c.env.push(("CARD_REPAIR_TIMEOUT", "x".to_owned())),
        ),
        crashes(
            "answerable-hours-not-a-number",
            Crash::With("could not convert string to float: 'x'"),
            0,
            |c| c.env.push(("CARD_ANSWERABLE_HOURS", "x".to_owned())),
        ),
        crashes(
            "answerable-hours-comes-first",
            Crash::With("could not convert string to float: 'first'"),
            0,
            |c| {
                c.env.push(("CARD_ANSWERABLE_HOURS", "first".to_owned()));
                c.env.push(("CARD_ENGINE_TIMEOUT", "second".to_owned()));
            },
        ),
        stops("door-env-missing-beats-a-bad-float", 2, |c| {
            c.door_env = DoorEnv::Missing;
            c.env.push(("CARD_ENGINE_TIMEOUT", "x".to_owned()));
        }),
        sc("answerable-hours-fraction", |c| {
            c.env.push(("CARD_ANSWERABLE_HOURS", "0.5".to_owned()));
            c.events.push((
                "card_proposal",
                vec![past_proposal("1", 0, "n", "e", 1, NOW)],
            ));
        }),
        stops("vault-missing", 4, |c| c.vault_kind = Vault::Missing),
        stops("vault-empty", 4, |c| c.vault_kind = Vault::Empty),
        sc("vault-md-directory-counts-as-a-note", |c| {
            c.vault_kind = Vault::MdDir;
            c.model_calls = 1;
        }),
        sc("vault-default-is-under-home", |c| {
            c.vault_kind = Vault::Home;
        }),
        sc("note-lang-ko", |c| {
            c.config = Some(br#"{"note_lang": "ko"}"#.to_vec());
        }),
        sc("note-lang-ja", |c| {
            c.config = Some(br#"{"note_lang": "ja"}"#.to_vec());
        }),
        sc("note-lang-en", |c| {
            c.config = Some(br#"{"note_lang": "en"}"#.to_vec());
        }),
        sc("note-lang-auto", |c| {
            c.config = Some(br#"{"note_lang": "auto"}"#.to_vec());
        }),
        sc("note-lang-unknown-warns", |c| {
            c.config = Some(br#"{"note_lang": "fr"}"#.to_vec());
        }),
        sc("note-lang-not-a-string-warns", |c| {
            c.config = Some(br#"{"note_lang": 5}"#.to_vec());
        }),
        sc("note-lang-empty-is-auto", |c| {
            c.config = Some(br#"{"note_lang": ""}"#.to_vec());
        }),
        sc("config-corrupt-warns", |c| {
            c.config = Some(b"{\"note_lang\": ".to_vec());
        }),
        crashes(
            "config-is-a-list",
            Crash::With("'list' object has no attribute 'get'"),
            0,
            |c| c.config = Some(b"[1]".to_vec()),
        ),
        stops("config-not-utf8", 3, |c| {
            c.config = Some(vec![b'{', 0xff, b'}']);
        }),
        stops("ollama-host-beats-config-warning", 3, |c| {
            c.config = Some(br#"{"note_lang": "fr"}"#.to_vec());
            c.env.push(("OLLAMA_HOST", "127.0.0.1:abc".to_owned()));
        }),
    ]
}

fn register_scenes() -> Vec<Case> {
    let kinds = ["next_actions", "risks", "stalled", "recurrences"];
    let mut cases = vec![
        says("registers-all-empty", &[], |c| c.registers.clear()),
        sc("two-projects", |c| {
            c.projects = vec!["alpha", "beta"];
            c.registers.push((
                "beta",
                "stalled",
                json!({"answer": "정체", "sources": [SUBJECT_B]}),
            ));
            c.claims.push((SUBJECT_B.to_owned(), NOTE_B.to_owned()));
            c.searches
                .push((SUBJECT_B.to_owned(), vec![hit(NOTE_B, QUOTE_B)]));
            c.ollama = vec![
                stream(&std_proposal()),
                stream(&proposal_for(NOTE_B, QUOTE_B)),
                stream(&clean_revision()),
                stream(&clean_revision()),
            ];
            c.model_calls = 4;
        }),
        sc("unassigned-bucket-only", |c| {
            c.projects = vec![];
            c.registers = vec![(
                "",
                "risks",
                json!({"answer": "위험", "sources": [SUBJECT_A]}),
            )];
        }),
        sc("the-same-subject-in-two-projects-is-one-candidate", |c| {
            c.projects = vec!["alpha", "beta"];
            c.registers.push((
                "beta",
                "risks",
                json!({"answer": "위험", "sources": [SUBJECT_A]}),
            ));
        }),
        stops("projects-500", 3, |c| {
            c.over
                .push(over("GET", "/projects", "", Resp::Json(500, json!({}))));
        }),
        stops("projects-not-json", 3, |c| {
            c.over.push(over(
                "GET",
                "/projects",
                "",
                Resp::Raw(200, b"<html>".to_vec()),
            ));
        }),
        crashes(
            "projects-key-missing",
            Crash::With("KeyError: 'projects'"),
            0,
            |c| {
                c.over
                    .push(over("GET", "/projects", "", Resp::Json(200, json!({}))));
            },
        ),
        crashes(
            "projects-item-without-name",
            Crash::With("KeyError: 'project'"),
            0,
            |c| {
                c.over.push(over(
                    "GET",
                    "/projects",
                    "",
                    Resp::Json(200, json!({"projects": [{}]})),
                ));
            },
        ),
        crashes(
            "projects-body-is-a-list",
            Crash::With("TypeError: list indices must be integers or slices, not str"),
            0,
            |c| {
                c.over
                    .push(over("GET", "/projects", "", Resp::Json(200, json!([]))));
            },
        ),
        stops("projects-door-drops", 3, |c| {
            c.over.push(over("GET", "/projects", "", Resp::Abort));
        }),
        stops("projects-not-utf8", 3, |c| {
            c.over.push(over(
                "GET",
                "/projects",
                "",
                Resp::Raw(200, vec![0xff, 0xfe, 0x7b]),
            ));
        }),
        stops("recurrences-rows-not-a-list", 3, |c| {
            c.over.push(over(
                "POST",
                "/recurrences",
                "",
                Resp::Json(200, json!({"rows": {"a": 1}})),
            ));
        }),
        stops("recurrences-key-missing", 3, |c| {
            c.over.push(over(
                "POST",
                "/recurrences",
                "alpha",
                Resp::Json(200, json!({"nope": 1})),
            ));
        }),
        crashes(
            "register-body-is-a-list",
            Crash::With("'list' object has no attribute 'get'"),
            0,
            |c| {
                c.over
                    .push(over("POST", "/risks", "", Resp::Json(200, json!([1]))));
            },
        ),
        sc("recurrence-rows-name-their-notes", |c| {
            c.registers.clear();
            c.registers.push((
                "alpha",
                "recurrences",
                json!({"rows": [
                    {"newer": {"source_path": NOTE_B, "subject": "릴리스", "predicate": "상태", "value": "밀림"},
                     "older": [{"source_path": NOTE_C}, {"source_path": NOTE_B}, {}]},
                    {"newer": {}, "older": null}]}),
            ));
            c.ollama = vec![
                stream(&proposal_for(NOTE_B, QUOTE_B)),
                stream(&proposal_for(NOTE_C, QUOTE_C)),
                stream(&clean_revision()),
                stream(&clean_revision()),
            ];
            c.model_calls = 4;
        }),
        crashes(
            "recurrence-row-is-a-string",
            Crash::With("'str' object has no attribute 'get'"),
            0,
            |c| {
                c.registers = vec![("alpha", "recurrences", json!({"rows": ["x"]}))];
            },
        ),
        stops("risks-answer-missing", 3, |c| {
            c.registers = vec![("alpha", "risks", json!({"sources": []}))];
        }),
        stops("risks-sources-not-a-list", 3, |c| {
            c.registers = vec![("alpha", "risks", json!({"answer": "a", "sources": "x"}))];
        }),
    ];
    for kind in kinds {
        cases.push(stops(&format!("register-500-{kind}"), 3, |c| {
            c.over.push(over(
                "POST",
                match kind {
                    "next_actions" => "/next_actions",
                    "risks" => "/risks",
                    "stalled" => "/stalled",
                    _ => "/recurrences",
                },
                "",
                Resp::Json(500, json!({})),
            ));
        }));
    }
    cases
}

fn cross_check_scenes() -> Vec<Case> {
    let approved_a = json!({"session": "s-1", "note": NOTE_A, "at": "2026-10-05T01:00:00+00:00"});
    vec![
        sc("approved-pending-note-leads-the-queue", |c| {
            c.registers = vec![(
                "alpha",
                "risks",
                json!({"answer": "위험", "sources": [SUBJECT_B, SUBJECT_A]}),
            )];
            c.claims.push((SUBJECT_B.to_owned(), NOTE_B.to_owned()));
            c.searches
                .push((SUBJECT_B.to_owned(), vec![hit(NOTE_B, QUOTE_B)]));
            c.approved = vec![approved_a.clone()];
            c.ollama = vec![
                stream(&std_proposal()),
                stream(&proposal_for(NOTE_B, QUOTE_B)),
                stream(&clean_revision()),
                stream(&clean_revision()),
            ];
            c.model_calls = 4;
        }),
        sc("approved-note-gone-from-registers-is-done", |c| {
            c.approved =
                vec![json!({"session": "s-1", "note": NOTE_C, "at": "2026-10-05T01:00:00+00:00"})];
        }),
        stops("approved-500", 3, |c| {
            c.over
                .push(over("GET", "/approved", "", Resp::Json(500, json!({}))));
        }),
        stops("approved-not-json", 3, |c| {
            c.over
                .push(over("GET", "/approved", "", Resp::Raw(200, b"no".to_vec())));
        }),
        crashes(
            "approved-key-missing",
            Crash::With("KeyError: 'approved'"),
            0,
            |c| {
                c.over
                    .push(over("GET", "/approved", "", Resp::Json(200, json!({}))));
            },
        ),
        crashes(
            "approved-item-without-note",
            Crash::With("KeyError: 'note'"),
            0,
            |c| {
                c.approved = vec![json!({"session": "s", "at": "x"})];
            },
        ),
        stops("approved-item-with-a-number-for-session", 3, |c| {
            c.approved = vec![json!({"session": 5, "note": NOTE_A, "at": "x"})];
        }),
        stops("approved-door-drops", 3, |c| {
            c.over.push(over("GET", "/approved", "", Resp::Abort));
        }),
        // the subject never resolves, so the grounded proposal is dropped by resolve and nothing is
        // left to rewrite: one model call
        says("claim-source-404-with-approvals", &[std_proposal()], |c| {
            c.approved = vec![approved_a.clone()];
            c.claims.clear();
        }),
        says("claim-source-500-with-approvals", &[std_proposal()], |c| {
            c.approved = vec![approved_a.clone()];
            c.over
                .push(over("GET", "/claim-source", "", Resp::Json(500, json!({}))));
        }),
        says(
            "claim-source-unreachable-with-approvals",
            &[std_proposal()],
            |c| {
                c.approved = vec![approved_a.clone()];
                c.over.push(over("GET", "/claim-source", "", Resp::Abort));
            },
        ),
        stops("claim-source-body-not-json", 3, |c| {
            c.over.push(over(
                "GET",
                "/claim-source",
                "",
                Resp::Raw(200, b"nope".to_vec()),
            ));
        }),
        stops("claim-source-note-is-not-a-string", 3, |c| {
            c.over.push(over(
                "GET",
                "/claim-source",
                "",
                Resp::Json(200, json!({"note": 5})),
            ));
        }),
        crashes(
            "claim-source-note-missing",
            Crash::With("KeyError: 'note'"),
            0,
            |c| {
                c.over
                    .push(over("GET", "/claim-source", "", Resp::Json(200, json!({}))));
            },
        ),
        crashes(
            "claim-source-body-is-a-list",
            Crash::With("TypeError"),
            0,
            |c| {
                c.over
                    .push(over("GET", "/claim-source", "", Resp::Json(200, json!([]))));
            },
        ),
        says(
            "claim-source-404-leaves-the-subject-unresolved",
            &[std_proposal()],
            |c| {
                c.claims.clear();
                c.ollama = vec![stream(&std_proposal())];
                c.exit = 0;
            },
        ),
        says(
            "claim-source-500-leaves-the-subject-unresolved",
            &[std_proposal()],
            |c| {
                c.over
                    .push(over("GET", "/claim-source", "", Resp::Json(500, json!({}))));
            },
        ),
        says(
            "claim-source-unreachable-leaves-the-subject-unresolved",
            &[std_proposal()],
            |c| {
                c.over.push(over("GET", "/claim-source", "", Resp::Abort));
            },
        ),
        sc(
            "subject-with-spaces-and-symbols-is-quoted-like-urllib",
            |c| {
                let subject = "a b/c d&e=f+g 한글 ~._-";
                c.registers = vec![(
                    "alpha",
                    "risks",
                    json!({"answer": "x", "sources": [subject]}),
                )];
                c.claims = vec![(subject.to_owned(), NOTE_A.to_owned())];
                c.searches = vec![(subject.to_owned(), vec![hit_a()])];
            },
        ),
    ]
}

fn history_scenes() -> Vec<Case> {
    let at_recent = "2026-10-05T12:00:00+00:00";
    let at_old = "2026-09-20T12:00:00+00:00";
    let rest_edge = "2026-10-03T03:00:01+00:00";
    let rested_out = "2026-10-03T02:59:59+00:00";
    let proposal_event = |ts: &str, at: &str| past_proposal(ts, 0, NOTE_A, NOTE_A, 4, at);
    let mut cases = vec![
        sc("unanswered-proposal-rests-the-note", |c| {
            c.events
                .push(("card_proposal", vec![proposal_event("100", at_recent)]));
            c.exit = 0;
            c.model_calls = 0;
            c.ollama = vec![stream(&std_proposal())];
        }),
        sc("unanswered-proposal-just-inside-72-hours-rests", |c| {
            c.events
                .push(("card_proposal", vec![proposal_event("100", rest_edge)]));
            c.model_calls = 0;
        }),
        sc(
            "unanswered-proposal-just-outside-72-hours-does-not-rest",
            |c| {
                c.events
                    .push(("card_proposal", vec![proposal_event("100", rested_out)]));
            },
        ),
        sc("judged-do-rests-the-note-for-a-week", |c| {
            c.events.push((
                "card_proposal",
                vec![proposal_event("100", "2026-10-01T00:00:00+00:00")],
            ));
            c.events.push((
                "card_verdict",
                vec![past_verdict("100", 0, "do", "2026-10-02T00:00:00+00:00")],
            ));
            c.model_calls = 0;
        }),
        sc("judged-drop-rests-the-note", |c| {
            c.events
                .push(("card_proposal", vec![proposal_event("100", at_old)]));
            c.events.push((
                "card_verdict",
                vec![past_verdict("100", 0, "drop", at_recent)],
            ));
            c.model_calls = 0;
        }),
        // NOW is 2026-10-06T03:00:00Z: the rest window opens exactly at 10-03T03:00:00Z and the
        // suppression window at 09-29T03:00:00Z; a row stamped on the edge is inside
        sc("unanswered-proposal-exactly-72-hours-old-rests", |c| {
            c.events.push((
                "card_proposal",
                vec![proposal_event("100", "2026-10-03T03:00:00+00:00")],
            ));
            c.model_calls = 0;
        }),
        sc("judged-do-exactly-a-week-old-rests-the-note", |c| {
            c.events.push((
                "card_proposal",
                vec![proposal_event("100", "2026-09-28T00:00:00+00:00")],
            ));
            c.events.push((
                "card_verdict",
                vec![past_verdict("100", 0, "do", "2026-09-29T03:00:00+00:00")],
            ));
            c.model_calls = 0;
        }),
        sc("judged-do-a-second-past-a-week-does-not-rest", |c| {
            c.events.push((
                "card_proposal",
                vec![proposal_event("100", "2026-09-28T00:00:00+00:00")],
            ));
            c.events.push((
                "card_verdict",
                vec![past_verdict("100", 0, "do", "2026-09-29T02:59:59+00:00")],
            ));
        }),
        sc("judged-do-older-than-a-week-does-not-rest", |c| {
            c.events
                .push(("card_proposal", vec![proposal_event("100", at_old)]));
            c.events
                .push(("card_verdict", vec![past_verdict("100", 0, "do", at_old)]));
        }),
        sc("judged-defer-never-rests", |c| {
            c.events
                .push(("card_proposal", vec![proposal_event("100", at_old)]));
            c.events.push((
                "card_verdict",
                vec![past_verdict("100", 0, "defer", at_recent)],
            ));
        }),
        sc(
            "a-defer-answers-the-proposal-so-it-does-not-rest-as-unanswered",
            |c| {
                c.events
                    .push(("card_proposal", vec![proposal_event("100", at_recent)]));
                c.events.push((
                    "card_verdict",
                    vec![past_verdict("100", 0, "defer", at_recent)],
                ));
            },
        ),
        sc("another-note-resting-changes-nothing", |c| {
            c.events.push((
                "card_proposal",
                vec![past_proposal("100", 0, NOTE_C, NOTE_C, 4, at_recent)],
            ));
        }),
        sc("proposal-without-a-card-ts-is-not-joined", |c| {
            c.events.push((
                "card_proposal",
                vec![json!({"id": 1, "observed_at": at_recent, "attributes": {"note": NOTE_A}})],
            ));
        }),
        stops("verdict-without-a-proposal", 3, |c| {
            c.events.push((
                "card_verdict",
                vec![past_verdict("100", 0, "do", at_recent)],
            ));
        }),
        stops("verdict-without-a-card-ts", 3, |c| {
            c.events.push((
                "card_verdict",
                vec![json!({"id": 2, "observed_at": at_recent, "attributes": {"choice": "do"}})],
            ));
        }),
        stops("proposal-without-evidence", 3, |c| {
            let mut row = proposal_event("100", at_recent);
            row["attributes"]["evidence"] = json!([]);
            c.events.push(("card_proposal", vec![row]));
        }),
        crashes(
            "proposal-evidence-is-a-number",
            Crash::With("TypeError"),
            0,
            |c| {
                let mut row = proposal_event("100", at_recent);
                row["attributes"]["evidence"] = json!(5);
                c.events.push(("card_proposal", vec![row]));
            },
        ),
        stops("proposal-without-a-note", 3, |c| {
            let mut row = proposal_event("100", at_recent);
            row["attributes"].as_object_mut().unwrap().remove("note");
            c.events.push(("card_proposal", vec![row]));
        }),
        stops("proposal-evidence-without-a-line", 3, |c| {
            let mut row = proposal_event("100", at_recent);
            row["attributes"]["evidence"] = json!([{"note": NOTE_A}]);
            c.events.push(("card_proposal", vec![row]));
        }),
        stops("proposal-evidence-line-is-not-a-number", 3, |c| {
            let mut row = proposal_event("100", at_recent);
            row["attributes"]["evidence"] = json!([{"note": NOTE_A, "line": "x"}]);
            c.events.push(("card_proposal", vec![row]));
        }),
        stops("proposal-without-observed-at", 3, |c| {
            let mut row = proposal_event("100", at_recent);
            row.as_object_mut().unwrap().remove("observed_at");
            c.events.push(("card_proposal", vec![row]));
        }),
        stops("verdict-with-an-unknown-choice", 3, |c| {
            c.events
                .push(("card_proposal", vec![proposal_event("100", at_old)]));
            c.events.push((
                "card_verdict",
                vec![past_verdict("100", 0, "maybe", at_recent)],
            ));
        }),
        stops("verdict-timestamp-is-not-a-timestamp", 3, |c| {
            c.events
                .push(("card_proposal", vec![proposal_event("100", at_old)]));
            c.events.push((
                "card_verdict",
                vec![past_verdict("100", 0, "do", "yesterday")],
            ));
        }),
        crashes(
            "verdict-timestamp-has-no-offset",
            Crash::With("can't compare offset-naive and offset-aware datetimes"),
            0,
            |c| {
                c.events
                    .push(("card_proposal", vec![proposal_event("100", at_old)]));
                c.events.push((
                    "card_verdict",
                    vec![past_verdict("100", 0, "do", "2026-10-05T12:00:00")],
                ));
            },
        ),
        stops("unanswered-timestamp-is-not-a-timestamp", 3, |c| {
            c.events
                .push(("card_proposal", vec![proposal_event("100", "soon")]));
        }),
        sc("a-verdict-timestamp-that-is-not-read-is-not-parsed", |c| {
            c.events
                .push(("card_proposal", vec![proposal_event("100", at_old)]));
            c.events.push((
                "card_verdict",
                vec![past_verdict("100", 0, "defer", "whenever")],
            ));
        }),
        sc("two-proposals-one-key-the-last-wins", |c| {
            c.events.push((
                "card_proposal",
                vec![
                    past_proposal("100", 0, NOTE_C, NOTE_C, 4, at_recent),
                    past_proposal("100", 0, NOTE_A, NOTE_A, 4, at_old),
                ],
            ));
        }),
        sc("numeric-keys-join-across-int-and-float", |c| {
            c.events.push((
                "card_proposal",
                vec![past_proposal("100", 1, NOTE_C, NOTE_C, 4, at_recent)],
            ));
            c.events.push((
                "card_verdict",
                vec![json!({"id": 2, "observed_at": at_recent, "attributes":
                    {"card_ts": "100", "idx": 1.0, "choice": "do"}})],
            ));
        }),
        stops("events-truncated-card-proposal", 3, |c| {
            c.over.push(over(
                "GET",
                "/events",
                "event=card_proposal",
                Resp::Json(200, json!({"entries": [], "maybe_truncated": true})),
            ));
        }),
        stops("events-truncated-card-verdict", 3, |c| {
            c.over.push(over(
                "GET",
                "/events",
                "event=card_verdict",
                Resp::Json(200, json!({"entries": [], "maybe_truncated": true})),
            ));
        }),
        stops("events-500", 3, |c| {
            c.over.push(over(
                "GET",
                "/events",
                "card_proposal",
                Resp::Json(500, json!({})),
            ));
        }),
        crashes(
            "events-entries-missing",
            Crash::With("KeyError: 'entries'"),
            0,
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "card_verdict",
                    Resp::Json(200, json!({})),
                ));
            },
        ),
        crashes(
            "events-row-is-a-string",
            Crash::With("'str' object has no attribute 'get'"),
            0,
            |c| {
                c.over.push(over(
                    "GET",
                    "/events",
                    "card_proposal",
                    Resp::Json(200, json!({"entries": ["x"]})),
                ));
            },
        ),
        stops("events-door-drops", 3, |c| {
            c.over
                .push(over("GET", "/events", "card_proposal", Resp::Abort));
        }),
    ];
    cases.push(sc("answerable-hours-widen-the-proposal-window", |c| {
        c.env.push(("CARD_ANSWERABLE_HOURS", "30.2".to_owned()));
    }));
    cases
}

fn advise_scenes() -> Vec<Case> {
    vec![
        says("call-cap-is-eight", &vec![not_worth("지금은 아니다"); 8], |c| {
            crowd(c, 10);
        }),
        says(
            "three-proposals-stop-the-loop",
            &{
                let mut a = vec![];
                for i in 0..3 {
                    a.push(proposal_json(
                        "이 항목은 담당자 없이 흘러가 같은 문제가 반복된다",
                        "오늘 담당자를 한 명 정해 이름을 적어 둔다",
                        &format!("/vault/wiki/crowd-{i:02}.md"),
                        CROWD_QUOTE,
                    ));
                }
                a.extend(vec![clean_revision(); 3]);
                a
            },
            |c| crowd(c, 6),
        ),
        says(
            "a-proposal-does-not-count-toward-the-cap-of-calls-alone",
            &{
                let mut a = vec![not_worth("아니다"); 7];
                a.push(proposal_json(
                    "이 항목은 담당자 없이 흘러가 같은 문제가 반복된다",
                    "오늘 담당자를 한 명 정해 이름을 적어 둔다",
                    "/vault/wiki/crowd-07.md",
                    CROWD_QUOTE,
                ));
                a.push(clean_revision());
                a
            },
            |c| crowd(c, 12),
        ),
        says("not-worth-is-kept-with-its-reason", &[not_worth("이미 해결된 일이다")], |_| {}),
        says("model-answer-is-not-json", &["이건 JSON 이 아니다".to_owned()], |_| {}),
        says("model-answer-is-empty-json", &["{}".to_owned()], |_| {}),
        says("model-answer-result-is-a-list", &[r#"{"result": [1]}"#.to_owned()], |_| {}),
        says("model-answer-top-level-is-a-list", &["[1, 2]".to_owned()], |_| {}),
        says("model-answer-kind-unknown", &[r#"{"result": {"kind": "maybe"}}"#.to_owned()], |_| {}),
        says("model-answer-kind-missing", &[r#"{"result": {"reason": "x"}}"#.to_owned()], |_| {}),
        says("model-answer-not-worth-without-reason", &[r#"{"result": {"kind": "not_worth"}}"#.to_owned()], |_| {}),
        says("model-answer-not-worth-empty-reason", &[r#"{"result": {"kind": "not_worth", "reason": ""}}"#.to_owned()], |_| {}),
        says(
            "model-answer-proposal-too-short",
            &[proposal_json("짧다", "짧다", NOTE_A, "짧은 인용")],
            |_| {},
        ),
        says(
            "model-answer-proposal-without-evidence",
            &[r#"{"result": {"kind": "proposal", "bottleneck": "열 글자가 넘는 병목 문장이다", "advice": "열 글자가 넘는 할 일 문장이다", "evidence": []}}"#.to_owned()],
            |_| {},
        ),
        says(
            "model-answer-evidence-not-a-list",
            &[r#"{"result": {"kind": "proposal", "bottleneck": "열 글자가 넘는 병목 문장이다", "advice": "열 글자가 넘는 할 일 문장이다", "evidence": "x"}}"#.to_owned()],
            |_| {},
        ),
        says(
            "model-answer-evidence-item-is-a-string",
            &[r#"{"result": {"kind": "proposal", "bottleneck": "열 글자가 넘는 병목 문장이다", "advice": "열 글자가 넘는 할 일 문장이다", "evidence": ["x"]}}"#.to_owned()],
            |_| {},
        ),
        says(
            "model-answer-evidence-without-quote",
            &[r#"{"result": {"kind": "proposal", "bottleneck": "열 글자가 넘는 병목 문장이다", "advice": "열 글자가 넘는 할 일 문장이다", "evidence": [{"note": "/vault/wiki/wiki-0100.md"}]}}"#.to_owned()],
            |_| {},
        ),
        says(
            "model-answer-bottleneck-is-a-number",
            &[r#"{"result": {"kind": "proposal", "bottleneck": 5, "advice": "열 글자가 넘는 할 일 문장이다", "evidence": [{"note": "n", "quote": "열두 글자가 넘는 인용 문장이다 정말"}]}}"#.to_owned()],
            |_| {},
        ),
        says(
            "model-answer-long-input-is-cut-in-the-middle",
            &[json!({"result": {"kind": "proposal", "bottleneck": "x".repeat(40), "advice": 7,
                "evidence": [{"note": "n", "quote": "열두 글자가 넘는 인용 문장이다 정말"}]}})
            .to_string()],
            |_| {},
        ),
        says(
            "model-answer-trailing-comma",
            &[r#"{"result": {"kind": "not_worth", "reason": "x",}}"#.to_owned()],
            |_| {},
        ),
        says(
            "quote-not-in-the-note-is-dropped",
            &[proposal_json(
                "배포 전에 점검표를 훑지 않아 같은 사고가 반복된다",
                "오늘 배포 전에 점검표를 한 번 소리 내어 읽는다",
                NOTE_A,
                "노트에 없는 지어낸 인용 문장입니다",
            )],
            |_| {},
        ),
        says(
            "note-the-model-cited-was-never-read",
            &[proposal_json(
                "배포 전에 점검표를 훑지 않아 같은 사고가 반복된다",
                "오늘 배포 전에 점검표를 한 번 소리 내어 읽는다",
                "[/vault/wiki/wiki-0100.md]",
                QUOTE_A,
            )],
            |_| {},
        ),
        says(
            "quote-matches-across-whitespace",
            &[
                proposal_json(
                    "배포 전에 점검표를 훑지 않아 같은 사고가 반복된다",
                    "오늘 배포 전에 점검표를 한 번 소리 내어 읽는다",
                    NOTE_A,
                    "배포 전에  점검표를\t훑지 않아 사고가 두 번 났다",
                ),
                clean_revision(),
            ],
            |_| {},
        ),
        says(
            "one-of-two-evidence-items-verifies",
            &[
                json!({"result": {"kind": "proposal",
                    "bottleneck": "배포 전에 점검표를 훑지 않아 같은 사고가 반복된다",
                    "advice": "오늘 배포 전에 점검표를 한 번 소리 내어 읽는다",
                    "evidence": [{"note": NOTE_A, "quote": "없는 인용 문장이 여기에 있다고 한다"},
                                 {"note": NOTE_A, "quote": QUOTE_A}]}})
                .to_string(),
                clean_revision(),
            ],
            |_| {},
        ),
        says(
            "two-grounded-evidence-items-ride-in-order-in-the-rewrite-prompt",
            &[
                json!({"result": {"kind": "proposal",
                    "bottleneck": "배포 전에 점검표를 훑지 않아 같은 사고가 반복된다",
                    "advice": "오늘 배포 전에 점검표를 한 번 소리 내어 읽는다",
                    "evidence": [{"note": NOTE_A, "quote": QUOTE_A},
                                 {"note": NOTE_B, "quote": QUOTE_B}]}})
                .to_string(),
                clean_revision(),
            ],
            |c| {
                c.searches = vec![(
                    SUBJECT_A.to_owned(),
                    vec![hit_a(), hit(NOTE_B, QUOTE_B)],
                )];
            },
        ),
        says(
            "hit-superseded-by-is-carried-into-the-evidence",
            &[std_proposal(), clean_revision()],
            |c| {
                let mut h = hit_a();
                h["superseded_by"] = json!(["/vault/wiki/wiki-0900.md", "wiki-0901"]);
                h["claims"] = json!([{"subject": "점검", "predicate": "상태", "value": "누락"}]);
                h["dist"] = json!(0.25);
                c.searches = vec![(SUBJECT_A.to_owned(), vec![h])];
            },
        ),
        says(
            "hit-body-over-600-chars-is-cut-in-the-rewrite-prompt",
            &[std_proposal(), clean_revision()],
            |c| {
                let mut h = hit_a();
                h["snippet"] = json!(format!("{QUOTE_A}{}", "가".repeat(700)));
                c.searches = vec![(SUBJECT_A.to_owned(), vec![h])];
            },
        ),
        says(
            "four-hits-only-three-records-reach-the-rewrite",
            &[std_proposal(), clean_revision()],
            |c| {
                c.searches = vec![(
                    SUBJECT_A.to_owned(),
                    vec![
                        hit_a(),
                        hit("/vault/wiki/four-2.md", "둘째 기록 본문"),
                        hit("/vault/wiki/four-3.md", "셋째 기록 본문"),
                        hit("/vault/wiki/four-4.md", "넷째 기록 본문"),
                    ],
                )];
            },
        ),
        says("search-hit-with-an-unreadable-note-warns-once",&[not_worth("x"), not_worth("y")], |c| {
            c.registers = vec![(
                "alpha",
                "risks",
                json!({"answer": "위험", "sources": [SUBJECT_A, SUBJECT_B]}),
            )];
            c.claims = vec![
                (SUBJECT_A.to_owned(), "/vault/wiki/absent-a.md".to_owned()),
                (SUBJECT_B.to_owned(), "/vault/wiki/absent-b.md".to_owned()),
            ];
            c.searches = vec![
                (SUBJECT_A.to_owned(), vec![hit("/vault/wiki/absent-1.md", "본문")]),
                (SUBJECT_B.to_owned(), vec![hit("/vault/wiki/absent-2.md", "본문")]),
            ];
        }),
        says("search-finds-nothing", &[not_worth("기록이 없다")], |c| {
            c.searches.clear();
        }),
        says("search-hits-are-capped-to-three-in-the-prompt", &[not_worth("x")], |c| {
            c.searches = vec![(
                SUBJECT_A.to_owned(),
                vec![
                    hit_a(),
                    hit(NOTE_B, QUOTE_B),
                    hit(NOTE_C, QUOTE_C),
                    hit("/vault/wiki/wiki-0400.md", "넷째"),
                ],
            )];
        }),
        stops("search-500", 3, |c| {
            c.over
                .push(over("POST", "/search", "", Resp::Json(500, json!({}))));
        }),
        stops("search-door-drops", 3, |c| {
            c.over.push(over("POST", "/search", "", Resp::Abort));
        }),
        stops("search-not-json", 3, |c| {
            c.over
                .push(over("POST", "/search", "", Resp::Raw(200, b"nope".to_vec())));
        }),
        crashes("search-hits-missing", Crash::With("KeyError: 'hits'"), 0, |c| {
            c.over
                .push(over("POST", "/search", "", Resp::Json(200, json!({}))));
        }),
        crashes("search-hit-without-source-path", Crash::With("KeyError: 'source_path'"), 0, |c| {
            c.over.push(over(
                "POST",
                "/search",
                "",
                Resp::Json(200, json!({"hits": [{"id": "x", "snippet": "y"}]})),
            ));
        }),
        crashes("search-hit-without-id", Crash::With("KeyError: 'id'"), 0, |c| {
            let mut h = hit_a();
            h.as_object_mut().unwrap().remove("id");
            c.searches = vec![(SUBJECT_A.to_owned(), vec![h])];
        }),
        says("search-hit-id-is-a-number", &[not_worth("x")], |c| {
            let mut h = hit_a();
            h["id"] = json!(5);
            c.searches = vec![(SUBJECT_A.to_owned(), vec![h])];
        }),
        stops("search-hit-snippet-is-a-number", 3, |c| {
            let mut h = hit_a();
            h["snippet"] = json!(5);
            c.searches = vec![(SUBJECT_A.to_owned(), vec![h])];
        }),
        says("recurrence-candidate-refetches-its-own-note", &[proposal_for(NOTE_B, QUOTE_B), clean_revision()], |c| {
            c.registers = vec![(
                "alpha",
                "recurrences",
                json!({"rows": [{"newer": {"source_path": NOTE_B}, "older": []}]}),
            )];
            c.searches = vec![("릴리스 노트".to_owned(), vec![hit(NOTE_B, "x"), hit(NOTE_C, QUOTE_C)])];
        }),
        says("recurrence-title-search-keeps-two-others", &[not_worth("x")], |c| {
            c.registers = vec![(
                "alpha",
                "recurrences",
                json!({"rows": [{"newer": {"source_path": NOTE_B}, "older": []}]}),
            )];
            c.searches = vec![(
                "릴리스 노트".to_owned(),
                vec![hit(NOTE_B, "x"), hit(NOTE_C, QUOTE_C), hit(NOTE_A, QUOTE_A), hit("/vault/wiki/wiki-0400.md", "z")],
            )];
        }),
        says("recurrence-note-without-a-title", &[not_worth("x")], |c| {
            c.registers = vec![(
                "alpha",
                "recurrences",
                json!({"rows": [{"newer": {"source_path": NOTE_B}, "older": []}]}),
            )];
            c.notes.push(("wiki/wiki-0200.md".to_owned(), "제목 없는 노트\n".to_owned()));
        }),
        says("recurrence-note-unreadable-is-a-recorded-reason", &[not_worth("x")], |c| {
            c.registers = vec![(
                "alpha",
                "recurrences",
                json!({"rows": [{"newer": {"source_path": "/vault/wiki/absent.md"}, "older": []}]}),
            )];
        }),
        says("a-hit-that-already-carries-the-own-note-is-sufficient", &[not_worth("x")], |_| {}),
        says("unresolved-subject-is-a-recorded-reason", &[not_worth("x")], |c| {
            c.claims.clear();
        }),
        says(
            "decision-lines-ride-in-the-prompt",
            &[not_worth("x")],
            |c| {
                c.decisions = vec![(
                    "alpha",
                    json!({
                        "answer": "결정 목록\n* 배포 정책 — 상태: 금요일 배포 금지\n* 점검 — 상태: 매일 한다\n* 셋 — a\n* 넷 — b\n* 노트 없음 — c",
                        "items": [
                            {"subject": "배포 정책", "source_path": "/vault/wiki/wiki-0900.md"},
                            {"subject": "점검", "source_path": "/vault/wiki/wiki-0901.md"},
                            {"subject": "셋", "source_path": "wiki-0902.md"},
                            {"subject": "넷", "source_path": "/vault/wiki/wiki-0903.md"},
                            {"subject": "노트 없음", "source_path": ""}]}),
                )];
            },
        ),
        says("decisions-are-read-once-per-project", &[not_worth("x"), not_worth("y")], |c| {
            c.registers = vec![(
                "alpha",
                "risks",
                json!({"answer": "위험", "sources": [SUBJECT_A, SUBJECT_B]}),
            )];
            c.claims.push((SUBJECT_B.to_owned(), NOTE_B.to_owned()));
            c.searches.push((SUBJECT_B.to_owned(), vec![hit(NOTE_B, QUOTE_B)]));
            c.decisions = vec![(
                "alpha",
                json!({"answer": "* 배포 정책 — 상태", "items": [
                    {"subject": "배포 정책", "source_path": "/vault/wiki/wiki-0900.md"}]}),
            )];
        }),
        says(
            "decisions-same-subject-twice-the-first-path-wins",
            &[not_worth("x")],
            |c| {
                c.decisions = vec![(
                    "alpha",
                    json!({
                        "answer": "* 배포 정책 — 상태: 금요일 배포 금지\n* 점검 — 상태: 매일 한다",
                        "items": [
                            {"subject": "배포 정책", "source_path": "/vault/wiki/wiki-0900.md"},
                            {"subject": "배포 정책", "source_path": "/vault/wiki/wiki-0950.md"},
                            {"subject": "점검", "source_path": ""},
                            {"subject": "점검", "source_path": "/vault/wiki/wiki-0901.md"}]}),
                )];
            },
        ),
        stops("decisions-shape-broken", 3, |c| {
            c.decisions = vec![("alpha", json!({"answer": "x"}))];
        }),
        stops("decisions-500", 3, |c| {
            c.over
                .push(over("POST", "/decisions", "", Resp::Json(500, json!({}))));
        }),
        crashes("decisions-item-without-subject", Crash::With("KeyError: 'subject'"), 0, |c| {
            c.decisions = vec![("alpha", json!({"answer": "x", "items": [{"source_path": "p"}]}))];
        }),
        crashes("decisions-item-without-source-path", Crash::With("KeyError: 'source_path'"), 0, |c| {
            c.decisions = vec![("alpha", json!({"answer": "x", "items": [{"subject": "s"}]}))];
        }),
    ]
}

fn answer_scenes() -> Vec<Case> {
    vec![
        says(
            "note-line-is-counted-in-the-whole-file",
            &[std_proposal(), clean_revision()],
            |c| {
                c.notes[0].1 = note_text("배포 점검표", &["앞줄", "또 앞줄", QUOTE_A]);
            },
        ),
        says(
            "note-with-crlf-line-ends",
            &[std_proposal(), clean_revision()],
            |c| {
                c.notes[0].1 = format!("---\r\ntitle: 'x'\r\n---\r\n{QUOTE_A}\r\n");
            },
        ),
        says(
            "note-with-bad-utf8-reads-with-replacement",
            &[
                proposal_for("/vault/wiki/bad.md", QUOTE_A),
                clean_revision(),
            ],
            |c| {
                c.registers = vec![(
                    "alpha",
                    "recurrences",
                    json!({"rows": [{"newer": {"source_path": "/vault/wiki/bad.md"}, "older": []}]}),
                )];
                c.notes.push(("wiki/bad.md".to_owned(), String::new()));
            },
        ),
        says(
            "hit-note-path-without-the-vault-prefix",
            &[proposal_for("wiki/wiki-0300.md", QUOTE_C), clean_revision()],
            |c| {
                c.registers = vec![(
                    "alpha",
                    "risks",
                    json!({"answer": "x", "sources": [SUBJECT_C]}),
                )];
                c.claims = vec![(SUBJECT_C.to_owned(), NOTE_C.to_owned())];
                c.searches = vec![(
                    SUBJECT_C.to_owned(),
                    vec![hit("wiki/wiki-0300.md", QUOTE_C)],
                )];
            },
        ),
        says(
            "hit-note-path-is-absolute-outside-the-vault",
            &[not_worth("x")],
            |c| {
                c.searches = vec![(SUBJECT_A.to_owned(), vec![hit("/nowhere/outside.md", "x")])];
            },
        ),
    ]
}

fn resolve_scenes() -> Vec<Case> {
    vec![
        says(
            "two-proposals-on-one-note-keep-the-first",
            &[
                std_proposal(),
                proposal_json(
                    "배포 전에 점검표를 훑지 않아 같은 사고가 반복된다",
                    "오늘 배포 전에 점검표를 한 번 소리 내어 읽는다",
                    NOTE_A,
                    QUOTE_A,
                ),
                clean_revision(),
            ],
            |c| {
                c.registers = vec![(
                    "alpha",
                    "risks",
                    json!({"answer": "위험", "sources": [SUBJECT_A, SUBJECT_B]}),
                )];
                c.claims.push((SUBJECT_B.to_owned(), NOTE_A.to_owned()));
                c.searches.push((SUBJECT_B.to_owned(), vec![hit_a()]));
            },
        ),
        says(
            "a-judged-pair-suppresses-a-proposal-the-note-skip-did-not-see",
            &[proposal_for("wiki/wiki-0300.md", QUOTE_C)],
            |c| {
                // the advise step sees the relative path as the note (nothing rests under that
                // name); resolve maps it to the claim's path, where the judged pair is
                c.registers = vec![(
                    "alpha",
                    "recurrences",
                    json!({"rows": [{"newer": {"source_path": "wiki/wiki-0300.md"}, "older": []}]}),
                )];
                c.claims = vec![("wiki/wiki-0300.md".to_owned(), NOTE_C.to_owned())];
                c.searches = vec![("회의록".to_owned(), vec![])];
                c.events.push((
                    "card_proposal",
                    vec![past_proposal(
                        "100",
                        0,
                        NOTE_C,
                        "wiki/wiki-0300.md",
                        4,
                        "2026-10-01T00:00:00+00:00",
                    )],
                ));
                c.events.push((
                    "card_verdict",
                    vec![past_verdict("100", 0, "do", "2026-10-05T00:00:00+00:00")],
                ));
            },
        ),
        says(
            "a-note-that-resolves-elsewhere-is-unresolved-here",
            &[std_proposal()],
            |c| {
                c.over
                    .push(over("GET", "/claim-source", "", Resp::Json(404, json!({}))));
            },
        ),
    ]
}

fn revise_scenes() -> Vec<Case> {
    let rewrite = |b: &str, a: &str| json!({"bottleneck": b, "advice": a}).to_string();
    let with_numbers = proposal_json(
        "릴리스 노트가 12건이나 밀려 금요일마다 몰아서 쓰게 된다",
        "오늘 밀린 3건을 먼저 정리하고 나머지는 내일 쓴다",
        NOTE_B,
        QUOTE_B,
    );
    let on_b = |c: &mut Case| {
        c.registers = vec![(
            "alpha",
            "risks",
            json!({"answer": "x", "sources": [SUBJECT_B]}),
        )];
        c.claims = vec![(SUBJECT_B.to_owned(), NOTE_B.to_owned())];
        c.searches = vec![(SUBJECT_B.to_owned(), vec![hit(NOTE_B, QUOTE_B)])];
    };
    vec![
        says(
            "revise-rewritten-first-pass",
            &[std_proposal(), clean_revision()],
            |_| {},
        ),
        says(
            "revise-flagged-then-clean-is-rewritten-and-names-what-was-left",
            &[
                std_proposal(),
                rewrite(
                    "배포 전 wiki-0100 점검표를 건너뛰어 사고가 난다",
                    "오늘 점검표를 소리 내어 한 번 읽는다",
                ),
                clean_revision(),
            ],
            |_| {},
        ),
        says(
            "revise-still-flagged-after-the-second-pass-keeps-the-original",
            &[
                std_proposal(),
                rewrite(
                    "배포 전 wiki-0100 점검표를 건너뛰어 사고가 난다",
                    "오늘 점검표를 소리 내어 한 번 읽는다",
                ),
                rewrite(
                    "배포 전 deploy_check 점검표를 건너뛰어 사고가 난다",
                    "오늘 점검표를 소리 내어 한 번 읽는다",
                ),
            ],
            |_| {},
        ),
        says(
            "revise-not-json-is-unusable",
            &[std_proposal(), "다시 쓰지 못했다".to_owned()],
            |_| {},
        ),
        says(
            "revise-list-is-unusable",
            &[std_proposal(), "[1]".to_owned()],
            |_| {},
        ),
        says(
            "revise-missing-key-is-unusable",
            &[
                std_proposal(),
                r#"{"bottleneck": "열 글자가 넘는 병목 문장이다"}"#.to_owned(),
            ],
            |_| {},
        ),
        says(
            "revise-non-string-is-unusable",
            &[
                std_proposal(),
                r#"{"bottleneck": 1, "advice": 2}"#.to_owned(),
            ],
            |_| {},
        ),
        says(
            "revise-too-short-is-unusable",
            &[std_proposal(), rewrite("짧다", "짧다")],
            |_| {},
        ),
        says(
            "revise-unusable-on-the-second-pass",
            &[
                std_proposal(),
                rewrite(
                    "배포 전 wiki-0100 점검표를 건너뛰어 사고가 난다",
                    "오늘 점검표를 소리 내어 한 번 읽는다",
                ),
                "아니다".to_owned(),
            ],
            |_| {},
        ),
        says(
            "revise-lost-facts-keeps-the-original",
            &[
                with_numbers.clone(),
                rewrite(
                    "릴리스 노트가 많이 밀려 금요일마다 몰아서 쓰게 된다",
                    "오늘 밀린 3건을 먼저 정리하고 나머지는 내일 쓴다",
                ),
            ],
            on_b,
        ),
        says(
            "revise-keeping-the-numbers-is-rewritten",
            &[
                with_numbers.clone(),
                rewrite(
                    "릴리스 노트가 12건이나 밀려 금요일에 몰아서 쓰게 된다",
                    "오늘 밀린 3건을 먼저 정리하고 나머지는 내일 쓴다",
                ),
            ],
            on_b,
        ),
        says(
            "revise-lost-facts-on-the-second-pass",
            &[
                with_numbers,
                rewrite(
                    "릴리스 노트가 12건이나 밀려 deploy_check 로 몰아서 쓴다",
                    "오늘 밀린 3건을 먼저 정리하고 나머지는 내일 쓴다",
                ),
                rewrite(
                    "릴리스 노트가 많이 밀려 금요일에 몰아서 쓰게 된다",
                    "오늘 밀린 건을 먼저 정리하고 나머지는 내일 쓴다",
                ),
            ],
            on_b,
        ),
        says(
            "revise-dropping-a-wiki-number-is-not-a-lost-fact",
            &[
                proposal_json(
                    "wiki-0100 에 적힌 대로 점검을 건너뛰어 사고가 난다",
                    "오늘 wiki-0100 의 점검표를 소리 내어 한 번 읽는다",
                    NOTE_A,
                    QUOTE_A,
                ),
                clean_revision(),
            ],
            |_| {},
        ),
        says(
            "revise-a-lint-code-is-not-a-fact",
            &[
                proposal_json(
                    "PLR0913 경고를 무시해 배포 점검을 건너뛰어 사고가 난다",
                    "오늘 배포 전에 점검표를 소리 내어 한 번 읽는다",
                    NOTE_A,
                    QUOTE_A,
                ),
                clean_revision(),
            ],
            |_| {},
        ),
        says(
            "revise-each-proposal-is-rewritten-before-its-event-is-written",
            &[
                std_proposal(),
                proposal_for(NOTE_B, QUOTE_B),
                clean_revision(),
                "아니다".to_owned(),
            ],
            |c| {
                c.registers = vec![(
                    "alpha",
                    "risks",
                    json!({"answer": "위험", "sources": [SUBJECT_A, SUBJECT_B]}),
                )];
                c.claims.push((SUBJECT_B.to_owned(), NOTE_B.to_owned()));
                c.searches
                    .push((SUBJECT_B.to_owned(), vec![hit(NOTE_B, QUOTE_B)]));
            },
        ),
        says(
            "revise-the-prompt-names-the-language",
            &[std_proposal(), clean_revision()],
            |c| c.config = Some(br#"{"note_lang": "ja"}"#.to_vec()),
        ),
        says(
            "revise-every-kind-of-inside-talk-is-flagged",
            &[
                std_proposal(),
                rewrite(
                    "경로 /vault/wiki/a.md 와 해시 deadbeef1 와 `rg` 와 advise_stats 와 deploy-check 와 camelCase",
                    "오늘 config.json 과 wiki-12345 를 본다 정말로 그렇다",
                ),
                rewrite(
                    "경로 /vault/wiki/a.md 와 해시 deadbeef1 와 `rg` 와 advise_stats 와 deploy-check 와 camelCase",
                    "오늘 config.json 과 wiki-12345 를 본다 정말로 그렇다",
                ),
            ],
            |_| {},
        ),
    ]
}

fn record_scenes() -> Vec<Case> {
    vec![
        stops("spool-cannot-be-written", 3, |c| {
            c.spool_blocked = true;
            c.env.push(("BORING_EVENT_SINK", "spool".to_owned()));
            c.model_calls = 2;
        }),
        // the cron runs at 07:45 KST, which is 22:45Z of the day before: the `day` of every written
        // row is the KST date, the run stamp stays UTC
        sc("run-at-22-45-utc-writes-the-next-kst-day", |c| {
            "2026-10-05T22:45:00+00:00".clone_into(&mut c.now);
        }),
        sc("run-at-14-59-59-utc-is-still-the-same-kst-day", |c| {
            "2026-10-05T14:59:59+00:00".clone_into(&mut c.now);
        }),
        sc("run-at-15-00-00-utc-is-the-next-kst-day", |c| {
            "2026-10-05T15:00:00+00:00".clone_into(&mut c.now);
        }),
        sc("run-at-22-45-utc-with-microseconds", |c| {
            "2026-10-05T22:45:00.250000+00:00".clone_into(&mut c.now);
        }),
        says(
            "run-at-22-45-utc-with-no-proposal-closes-the-run-on-the-kst-day",
            &[],
            |c| {
                "2026-10-05T22:45:00+00:00".clone_into(&mut c.now);
                c.registers.clear();
            },
        ),
        sc("events-post-500-warns-and-spools", |c| {
            c.over
                .push(over("POST", "/events", "", Resp::Json(500, json!({}))));
        }),
        sc("events-post-drops-warns-and-spools", |c| {
            c.over.push(over("POST", "/events", "", Resp::Abort));
        }),
        says("run-event-closes-a-run-with-no-proposals", &[], |c| {
            c.registers.clear();
        }),
        says(
            "the-decisions-of-two-projects-ride-the-run-event",
            &[not_worth("x"), not_worth("y")],
            |c| {
                c.projects = vec!["alpha", "beta"];
                c.registers.push((
                    "beta",
                    "risks",
                    json!({"answer": "위험", "sources": [SUBJECT_B]}),
                ));
                c.claims.push((SUBJECT_B.to_owned(), NOTE_B.to_owned()));
                c.searches
                    .push((SUBJECT_B.to_owned(), vec![hit(NOTE_B, QUOTE_B)]));
                c.decisions = vec![
                    (
                        "beta",
                        json!({"answer": "* 베타 정책 — 상태", "items": [
                        {"subject": "베타 정책", "source_path": "/vault/wiki/wiki-0911.md"}]}),
                    ),
                    (
                        "alpha",
                        json!({"answer": "* 알파 정책 — 상태", "items": [
                        {"subject": "알파 정책", "source_path": "/vault/wiki/wiki-0910.md"}]}),
                    ),
                ];
            },
        ),
    ]
}

fn ollama_scenes() -> Vec<Case> {
    vec![
        crashes("ollama-500", Crash::Any, 1, |c| {
            c.ollama = vec![Ollama::Raw(500, b"{\"error\": \"boom\"}".to_vec())];
        }),
        crashes("ollama-404-model-missing", Crash::Any, 1, |c| {
            c.ollama = vec![Ollama::Raw(
                404,
                b"{\"error\": \"model not found\"}".to_vec(),
            )];
        }),
        stops("ollama-empty-stream", 3, |c| {
            c.ollama = vec![Ollama::Raw(200, Vec::new())];
            c.model_calls = 1;
        }),
        stops("ollama-not-json-lines", 3, |c| {
            c.ollama = vec![Ollama::Raw(200, b"not json\n".to_vec())];
            c.model_calls = 1;
        }),
        crashes("ollama-dies-on-the-rewrite", Crash::Any, 2, |c| {
            c.ollama = vec![stream(&std_proposal()), Ollama::Raw(500, b"{}".to_vec())];
        }),
        says(
            "ollama-answers-with-whitespace-only",
            &["   ".to_owned()],
            |_| {},
        ),
    ]
}

// ───────────────────────── the fakes ─────────────────────────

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
            ("POST", "/search") => {
                let query = json_body["query"].as_str().unwrap_or("");
                let hits = case
                    .searches
                    .iter()
                    .find(|(q, _)| q == query)
                    .map_or_else(Vec::new, |(_, h)| h.clone());
                Resp::Json(200, json!({"hits": hits}))
            }
            ("POST", "/decisions") => {
                let found = case.decisions.iter().find(|(p, _)| *p == project);
                Resp::Json(
                    200,
                    found.map_or_else(|| json!({"answer": "", "items": []}), |(_, v)| v.clone()),
                )
            }
            ("POST", "/events") => Resp::Json(200, json!({})),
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
        let reason = StatusCode::from_u16(status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or("Unknown");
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

#[derive(Clone)]
struct OllamaFake {
    script: Vec<Ollama>,
    calls: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<Value>>>,
}

/// What a request to Ollama says in the fields the cards own. `images: []` is the Python
/// client's empty default on every message; the cards send no images, so empty keys are dropped.
fn ours(path: &str, body: &[u8]) -> Value {
    let Ok(request) = serde_json::from_slice::<Value>(body) else {
        return json!({"path": path, "unreadable": String::from_utf8_lossy(body)});
    };
    let messages: Vec<Value> = request["messages"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|m| {
                    let kept: serde_json::Map<String, Value> = m
                        .as_object()
                        .map(|o| {
                            o.iter()
                                .filter(|(_, v)| {
                                    !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty())
                                })
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    Value::Object(kept)
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "path": path,
        "model": request["model"],
        "messages": messages,
        "format": request["format"],
        "temperature": request["options"]["temperature"],
        "num_ctx": request["options"]["num_ctx"],
        "think": request["think"],
    })
}

async fn ollama_route(State(fake): State<OllamaFake>, uri: Uri, body: Bytes) -> Response {
    fake.seen.lock().unwrap().push(ours(uri.path(), &body));
    let call = fake.calls.fetch_add(1, Ordering::SeqCst);
    let scripted = &fake.script[call.min(fake.script.len() - 1)];
    match scripted {
        Ollama::Raw(status, bytes) => (
            StatusCode::from_u16(*status).unwrap(),
            [(header::CONTENT_TYPE, "application/x-ndjson")],
            bytes.clone(),
        )
            .into_response(),
        Ollama::Stream(pieces) => {
            let chunk = |content: &str, done: bool| {
                let mut line = json!({
                    "model": "fake", "created_at": "2026-10-06T03:00:00Z",
                    "message": {"role": "assistant", "content": content}, "done": done,
                });
                if done {
                    line["done_reason"] = json!("stop");
                }
                let mut text = line.to_string();
                text.push('\n');
                Ok::<_, std::convert::Infallible>(Bytes::from(text))
            };
            let mut lines: Vec<_> = pieces.iter().map(|p| chunk(p, false)).collect();
            lines.push(chunk("", true));
            Response::builder()
                .header(header::CONTENT_TYPE, "application/x-ndjson")
                .body(Body::from_stream(tokio_stream::iter(lines)))
                .unwrap()
        }
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(
        !REAL_PORTS.contains(&addr.port()),
        "a fake landed on the real port {}",
        addr.port()
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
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
    ollama: Vec<Value>,
    spool: Option<Vec<u8>>,
}

struct Urls {
    door: String,
    ollama: String,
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
        if rel == "wiki/bad.md" {
            std::fs::write(&path, [QUOTE_A.as_bytes(), b"\n\xff\xfe\n"].concat()).unwrap();
        } else {
            std::fs::write(&path, text).unwrap();
        }
    }
}

fn build_shared(dir: &Path, case: &Case) -> Shared {
    let vault = dir.join("vault");
    let config = dir.join("boring.json");
    match case.vault_kind {
        Vault::Notes => write_notes(&vault, &case.notes),
        Vault::Empty => std::fs::create_dir_all(&vault).unwrap(),
        Vault::MdDir => std::fs::create_dir_all(vault.join("notes.md")).unwrap(),
        Vault::Missing | Vault::Home => {}
    }
    if let Some(bytes) = &case.config {
        std::fs::write(&config, bytes).unwrap();
    }
    Shared { vault, config }
}

fn build_world(world: &Path, case: &Case) {
    if case.spool_blocked {
        std::fs::write(world.join("blocker"), "a file, not a directory").unwrap();
    }
    if case.vault_kind == Vault::Home {
        write_notes(&world.join("oh-my-boring/vault"), &case.notes);
    }
}

fn spool_path(world: &Path, case: &Case) -> PathBuf {
    if case.spool_blocked {
        world.join("blocker/events.ndjson")
    } else {
        world.join("events.ndjson")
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

fn run_side(python_side: bool, case: &Case, world: &Path, urls: &Urls, shared: &Shared) -> Out {
    assert_fake("the door", &urls.door);
    assert_fake("Ollama", &urls.ollama);
    let mut cmd = if python_side {
        let mut c = Command::new(python());
        c.arg(root().join("agents/slack/card_advice_write.py"));
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.args(["card", "advice-write", "--now", &case.now]);
        c
    };
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", world)
        .env("BORING_EVENT_LOG", spool_path(world, case))
        // reqwest, urllib and httpx all send what is not loopback to the proxy; the fakes are loopback
        .env("HTTP_PROXY", &case.proxy)
        .env("HTTPS_PROXY", &case.proxy)
        .env("http_proxy", &case.proxy)
        .env("https_proxy", &case.proxy)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env(
            "OLLAMA_HOST",
            if case.host_scheme {
                urls.ollama.clone()
            } else {
                urls.ollama.trim_start_matches("http://").to_owned()
            },
        )
        .current_dir(world)
        .stdin(Stdio::null());
    if case.vault_kind != Vault::Home {
        cmd.env("BORING_VAULT_DIR", &shared.vault);
    }
    if case.config.is_some() {
        cmd.env("BORING_CONFIG", &shared.config);
    }
    match case.door_env {
        DoorEnv::Set => {
            cmd.env("BORING_DOOR_URL", &urls.door);
        }
        DoorEnv::Slash => {
            cmd.env("BORING_DOOR_URL", format!("{}/", urls.door));
        }
        DoorEnv::Empty => {
            cmd.env("BORING_DOOR_URL", "");
        }
        DoorEnv::Missing => {}
    }
    if python_side {
        cmd.env("PYTHONDONTWRITEBYTECODE", "1")
            .env("NO_COLOR", "1")
            .env("PYTHONPATH", fixtures())
            .env("ADVICE_WRITE_PARITY_NOW", &case.now);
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
            if line.starts_with("Ollama returned empty response with done_reason='load'.") {
                // langchain's own log line about a chunk it skips; the Rust client skips it silently
                return String::new();
            }
            if let Some(rest) = line.strip_prefix("[event-log] DB sink failed:") {
                return if rest.starts_with(" HTTP Error") {
                    line.to_owned()
                } else {
                    "[event-log] DB sink failed:".to_owned()
                };
            }
            if let Some(at) = line.find("engine /search failed:") {
                return line[..at + "engine /search failed:".len()].to_owned();
            }
            if line.starts_with("[advice-write] 조언 거부: ")
                && ["Expecting value", "expected ident", "[Errno", "os error"]
                    .iter()
                    .any(|l| line.contains(l))
            {
                return "[advice-write] 조언 거부:".to_owned();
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

/// The end of a traceback: langgraph adds a note line (`During task with name ...`) after the
/// exception's own line, so the message is looked for in the last few lines.
fn last_line(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join("\n")
}

struct Verdict {
    name: String,
    diffs: Vec<String>,
    rust: (i32, usize),
    /// What the run event of the Rust side says (empty when the run never got that far), so a
    /// reader of the report sees which counter each scene moves.
    run_event: String,
    revisions: String,
}

/// The tallies of the `card_advice_run` row and the `revise` tags of the `card_advice_written`
/// rows in a spool.
fn tallies(spool: Option<&[u8]>, door: &[Seen]) -> (String, String) {
    let text = String::from_utf8_lossy(spool.unwrap_or_default()).into_owned();
    let mut rows: Vec<Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    // with the door taking the events, the spool stays empty: they are in what the door was sent
    rows.extend(
        door.iter()
            .filter(|s| s.method == "POST" && s.target == "/events")
            .filter_map(|s| serde_json::from_slice::<Value>(&s.body).ok()),
    );
    let run = rows
        .iter()
        .find(|r| r["event"] == "card_advice_run")
        .map(|r| {
            [
                "calls",
                "proposals_passed",
                "not_worth",
                "ungrounded",
                "skipped_resting",
                "refetched_own_note",
                "unresolved",
                "same_note",
                "suppressed",
                "written",
            ]
            .iter()
            .map(|k| format!("{k}={}", r[k]))
            .collect::<Vec<_>>()
            .join(" ")
        })
        .unwrap_or_default();
    let tags = rows
        .iter()
        .filter(|r| r["event"] == "card_advice_written")
        .map(|r| r["revise"].as_str().unwrap_or("?").to_owned())
        .collect::<Vec<_>>()
        .join(",");
    (run, tags)
}

async fn run_case(case: Case, work: PathBuf) -> Verdict {
    let door_seen = Arc::new(Mutex::new(Vec::new()));
    let ollama_seen = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let door_fake = DoorFake {
        case: Arc::new(case.clone()),
        seen: Arc::clone(&door_seen),
    };
    let ollama_fake = OllamaFake {
        script: case.ollama.clone(),
        calls: Arc::clone(&calls),
        seen: Arc::clone(&ollama_seen),
    };
    let door_base = serve_door(door_fake).await;
    let ollama_base = serve(Router::new().fallback(ollama_route).with_state(ollama_fake)).await;
    let urls = Arc::new(Urls {
        door: door_base,
        ollama: ollama_base,
    });

    let dir = work.join(case.name.replace([' ', '/'], "_"));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let shared = Arc::new(build_shared(&dir, &case));
    let mut sides = Vec::new();
    for python_side in [true, false] {
        let world = dir.join(if python_side { "py" } else { "rs" });
        std::fs::create_dir_all(&world).unwrap();
        build_world(&world, &case);
        door_seen.lock().unwrap().clear();
        ollama_seen.lock().unwrap().clear();
        calls.store(0, Ordering::SeqCst);
        let (c, w, u, s) = (
            case.clone(),
            world.clone(),
            Arc::clone(&urls),
            Arc::clone(&shared),
        );
        let out = tokio::task::spawn_blocking(move || run_side(python_side, &c, &w, &u, &s))
            .await
            .unwrap();
        sides.push(Side {
            out,
            door: door_seen.lock().unwrap().clone(),
            ollama: ollama_seen.lock().unwrap().clone(),
            spool: std::fs::read(spool_path(&world, &case)).ok(),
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
    match case.crash {
        Crash::No => {
            if stderr_lines(&py.out.stderr) != stderr_lines(&rs.out.stderr) {
                diffs.push(format!(
                    "stderr\n  py: {:?}\n  rs: {:?}",
                    py.out.stderr, rs.out.stderr
                ));
            }
        }
        Crash::Any | Crash::With(_) => {
            if !py.out.stderr.contains("Traceback") {
                diffs.push(format!(
                    "python was expected to die with a traceback: {:?}",
                    py.out.stderr
                ));
            }
            if !rs.out.stderr.contains("[advice-write] ") {
                diffs.push(format!(
                    "rust stderr is not one card line: {:?}",
                    rs.out.stderr
                ));
            }
            if let Crash::With(needle) = case.crash {
                for (side, err) in [("py", &py.out.stderr), ("rs", &rs.out.stderr)] {
                    if !last_line(err).contains(needle) {
                        diffs.push(format!(
                            "{side}: the last stderr line lacks {needle:?}: {:?}",
                            last_line(err)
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
    if py.ollama != rs.ollama {
        let show = |seen: &[Value]| {
            seen.iter()
                .map(|v| format!("\n    {v}"))
                .collect::<String>()
        };
        diffs.push(format!(
            "ollama requests\n  py:{}\n  rs:{}",
            show(&py.ollama),
            show(&rs.ollama)
        ));
    }
    if py.spool != rs.spool {
        diffs.push(format!(
            "spool\n  py: {:?}\n  rs: {:?}",
            py.spool.as_deref().map(text),
            rs.spool.as_deref().map(text)
        ));
    }
    let model_calls = rs.ollama.len();
    if (rs.out.code, model_calls) != (case.exit, case.model_calls) {
        diffs.push(format!(
            "expected (exit, calls to Ollama) {:?}, rust gave {:?}: Python and Rust agree on a result nobody expects",
            (case.exit, case.model_calls),
            (rs.out.code, model_calls)
        ));
    }
    let (run_event, revisions) = tallies(rs.spool.as_deref(), &rs.door);
    Verdict {
        name: case.name.clone(),
        diffs,
        rust: (rs.out.code, model_calls),
        run_event,
        revisions,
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
                "PASS {:75} exit {} model calls {} | {} | {}",
                v.name, v.rust.0, v.rust.1, v.run_event, v.revisions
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
async fn advice_write_answers_like_card_advice_write_py() {
    let mut cases = scenes();
    let names: std::collections::HashSet<_> = cases.iter().map(|c| c.name.clone()).collect();
    assert_eq!(names.len(), cases.len(), "two scenes share a name");
    // For iterating by hand only: ADVICE_WRITE_PARITY_ONLY=<part of a case name>.
    if let Ok(only) = std::env::var("ADVICE_WRITE_PARITY_ONLY") {
        cases.retain(|c| c.name.contains(&only));
        assert!(!cases.is_empty(), "no case name contains {only:?}");
    }
    let verdicts = run_all(cases).await;
    report(&verdicts);
}

/// The guard under every case: an address that is not on this machine goes to the proxy the
/// harness names and nowhere else. Ollama's address is a name that cannot resolve (`.invalid`)
/// and the proxy hangs up, so each side must try the proxy (a connection counted there), show the
/// fake door the same reads, never reach the fake Ollama, and give up in seconds.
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
    let door_seen = Arc::new(Mutex::new(Vec::new()));
    let base_case = base();
    let door = serve_door(DoorFake {
        case: Arc::new(base_case.clone()),
        seen: Arc::clone(&door_seen),
    })
    .await;
    let urls = Arc::new(Urls {
        door,
        ollama: "http://ollama.invalid:5555".to_owned(),
    });
    let case = Case {
        name: "off-the-machine".to_owned(),
        proxy,
        ..base_case
    };
    let work = tempfile::tempdir().unwrap();
    let shared = Arc::new(build_shared(&work.path().canonicalize().unwrap(), &case));
    let mut seen_by_side = Vec::new();
    for python_side in [true, false] {
        let world = work.path().join(if python_side { "py" } else { "rs" });
        std::fs::create_dir_all(&world).unwrap();
        build_world(&world, &case);
        door_seen.lock().unwrap().clear();
        let before = proxied.load(Ordering::SeqCst);
        let started = std::time::Instant::now();
        let (c, w, u, s) = (
            case.clone(),
            world.clone(),
            Arc::clone(&urls),
            Arc::clone(&shared),
        );
        let out = tokio::task::spawn_blocking(move || run_side(python_side, &c, &w, &u, &s))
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
        let requests = door_seen.lock().unwrap().clone();
        assert!(
            requests.iter().any(|r| r.target.starts_with("/search")),
            "{side}: the reads happened before the model call"
        );
        seen_by_side.push(requests);
    }
    assert_eq!(seen_by_side[0], seen_by_side[1]);
}
