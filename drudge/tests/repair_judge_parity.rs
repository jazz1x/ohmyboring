//! `drudge card repair-judge` against `agents/slack/card_repair_judge.py` — same door, same model.
//!
//! Every case builds a world per side and starts two fakes: the door (`/repairs/split-subjects`,
//! its `/samples`, `/events` read and write) and Ollama (`/api/chat`). The Python script and the
//! Rust card run against them in turn with the clock pinned. Compared: stdout bytes, exit code,
//! every request the door saw (method, path and query, content-type, body bytes), the event
//! spool, stderr by its line prefixes (the tail of a transport error is the HTTP library's own
//! wording), and what each side asked Ollama: model, messages, format, temperature, num_ctx, think
//! (the wire around them is langchain's and the Python client's, not ours). The scenes are
//! `agents/slack/test_card_repair_judge.py`'s, plus the ways a door, a model or a row can go wrong
//! that its mocks do not reach.
//!
//! Python is `$REPAIR_JUDGE_PARITY_PYTHON`, else the checkout's `.venv/bin/python`, else
//! `python3`; it needs the repo's dependencies (pydantic, langchain_ollama, ollama, httpx). A python
//! that cannot start or import them is a red test, naming the module, never a skip. No case talks
//! to a real Ollama or door: both sides are pointed at fakes through `OLLAMA_HOST` and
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
    clippy::too_many_lines
)]

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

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
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/repair_judge_parity")
}

fn python() -> String {
    if let Ok(p) = std::env::var("REPAIR_JUDGE_PARITY_PYTHON") {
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
                "import pydantic, httpx, ollama, langchain_core, langchain_ollama, sitecustomize; print(sitecustomize.__file__)",
            ])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("PYTHONPATH", fixtures())
            .output()
            .unwrap_or_else(|e| panic!("cannot start python ({}): {e}", python()));
        assert!(
            out.status.success(),
            "python ({}) cannot import what card_repair_judge needs: {}",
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

type Reply = (u16, Vec<u8>);

/// One answer of the fake Ollama; a case lists them per call and the last one repeats.
#[derive(Clone)]
enum Ollama {
    /// NDJSON chunks, one per piece of text, then the closing `done: true` chunk.
    Stream(Vec<String>),
    /// A status and a body, whatever they are.
    Raw(u16, Vec<u8>),
}

#[derive(Clone, Copy)]
enum Place {
    Fake,
    Dead,
    Dropping,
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
    groups: Reply,
    events: Vec<(&'static str, Reply)>,
    /// (text the raw query must contain, reply): the first that matches answers.
    samples: Vec<(String, Reply)>,
    default_samples: Reply,
    events_post: u16,
    ollama: Vec<Ollama>,
    door_at: Place,
    ollama_at: Place,
    door_env: DoorEnv,
    host_scheme: bool,
    env: Vec<(&'static str, String)>,
    spool_pre: Option<String>,
    spool_blocked: bool,
    proxy: String,
    /// What both sides must agree on besides each other: exit code, calls to Ollama, crash.
    exit: i32,
    model_calls: usize,
    crash: Crash,
}

fn reply(status: u16, body: &Value) -> Reply {
    (status, body.to_string().into_bytes())
}

fn group(subject: &str, variants: &[&str]) -> Value {
    json!({"subject": subject, "variants": variants, "rows": 10, "notes": 1})
}

fn next_step() -> Value {
    json!({"subject": "next-step", "variants": ["next step", "next-step"], "rows": 268, "notes": 34})
}

fn groups_of(groups: &[Value]) -> Reply {
    reply(200, &json!({"groups": groups}))
}

fn entries(rows: &[Value]) -> Reply {
    reply(200, &json!({"entries": rows}))
}

fn one_fact() -> Value {
    json!({"predicate": "usage", "rows": 1, "value": "한 줄"})
}

fn say(verdict: &str, reason: &str) -> Ollama {
    let text = json!({"verdict": verdict, "reason": reason}).to_string();
    let (a, b) = text.split_at(text.char_indices().nth(12).map_or(0, |(i, _)| i));
    Ollama::Stream(vec![a.to_owned(), b.to_owned()])
}

fn text(answer: &str) -> Ollama {
    Ollama::Stream(vec![answer.to_owned()])
}

fn base() -> Case {
    Case {
        name: String::new(),
        groups: groups_of(&[next_step()]),
        events: Vec::new(),
        samples: Vec::new(),
        default_samples: reply(200, &json!({"samples": [one_fact()]})),
        events_post: 200,
        ollama: vec![say("same_name", "철자 목록이 근거입니다")],
        door_at: Place::Fake,
        ollama_at: Place::Fake,
        door_env: DoorEnv::Set,
        host_scheme: false,
        env: Vec::new(),
        spool_pre: None,
        spool_blocked: false,
        proxy: NO_ONE.to_owned(),
        exit: 0,
        model_calls: 1,
        crash: Crash::No,
    }
}

fn judged_attrs(subject: &str, variants: &[&str], verdict: &str) -> Value {
    json!({
        "subject": subject, "variants": variants, "verdict": verdict,
        "reason": "판정 이유입니다", "judge": "agent:repair-judge", "prompt_version": 2
    })
}

fn judged_row(subject: &str, variants: &[&str], verdict: &str, at: &str) -> Value {
    json!({"id": 1, "observed_at": at, "attributes": judged_attrs(subject, variants, verdict)})
}

fn comment_row(id: i64, at: &str, subject: &str, text: &str) -> Value {
    json!({"id": id, "observed_at": at, "attributes":
        {"judge": "owner", "lane": "repair", "subject": subject, "text": text}})
}

fn many_groups(n: usize) -> Vec<Value> {
    (0..n)
        .map(|i| {
            json!({"subject": format!("subject-{i:02}"),
                   "variants": [format!("variant {i:02}"), format!("subject-{i:02}")],
                   "rows": 100 - i, "notes": 1})
        })
        .collect()
}

// ───────────────────────── the scenes ─────────────────────────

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

fn answers(name: &str, model: Ollama, exit: i32) -> Case {
    sc(name, |c| {
        c.ollama = vec![model];
        c.exit = exit;
    })
}

const EVENT_NAMES: [&str; 4] = [
    "repair_judged",
    "repair_reviewed",
    "card_comment",
    "card_unclear",
];

fn scenes() -> Vec<Case> {
    let mut cases = Vec::new();
    cases.extend(environment_scenes());
    cases.extend(read_scenes());
    cases.extend(fold_scenes());
    cases.extend(prompt_scenes());
    cases.extend(answer_scenes());
    cases.extend(ollama_scenes());
    cases.extend(record_scenes());
    cases.extend(shape_scenes());
    cases
}

fn environment_scenes() -> Vec<Case> {
    vec![
        sc("judged-one", |_| {}),
        stops("door-env-missing", 2, |c| c.door_env = DoorEnv::Missing),
        stops("door-env-empty", 2, |c| c.door_env = DoorEnv::Empty),
        sc("door-trailing-slash", |c| c.door_env = DoorEnv::Slash),
        sc("ollama-host-with-scheme", |c| c.host_scheme = true),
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
            "engine-timeout-not-a-number-and-no-door",
            Crash::With("could not convert string to float"),
            0,
            |c| {
                c.door_env = DoorEnv::Missing;
                c.env.push(("CARD_ENGINE_TIMEOUT", "x".to_owned()));
            },
        ),
        stops("engine-timeout-nan", 3, |c| {
            c.env.push(("CARD_ENGINE_TIMEOUT", "nan".to_owned()));
        }),
        stops("engine-timeout-negative", 3, |c| {
            c.env.push(("CARD_ENGINE_TIMEOUT", "-1".to_owned()));
        }),
        stops("engine-timeout-zero", 3, |c| {
            c.env.push(("CARD_ENGINE_TIMEOUT", "0".to_owned()));
        }),
        crashes("engine-timeout-inf", Crash::With("OverflowError"), 0, |c| {
            c.env.push(("CARD_ENGINE_TIMEOUT", "inf".to_owned()));
        }),
    ]
}

fn read_scenes() -> Vec<Case> {
    let mut cases = vec![
        stops("groups-empty", 0, |c| c.groups = groups_of(&[])),
        stops("groups-door-500", 3, |c| c.groups = reply(500, &json!({}))),
        stops("groups-not-json", 3, |c| {
            c.groups = (200, b"<html>".to_vec());
        }),
        stops("groups-not-utf8", 3, |c| {
            c.groups = (200, vec![0xff, 0xfe, 0x7b]);
        }),
        stops("groups-key-missing", 3, |c| {
            c.groups = reply(200, &json!({}));
        }),
        stops("groups-not-a-list", 3, |c| {
            c.groups = reply(200, &json!({"groups": {"a": 1}}));
        }),
        crashes(
            "groups-body-is-a-list",
            Crash::With("'list' object has no attribute 'get'"),
            0,
            |c| {
                c.groups = reply(200, &json!([1]));
            },
        ),
        sc("groups-non-dict-entries-are-dropped", |c| {
            c.groups = groups_of(&[json!(1), json!("x"), json!(null), next_step()]);
        }),
        stops("door-dead", 3, |c| c.door_at = Place::Dead),
        stops("door-dropping", 3, |c| c.door_at = Place::Dropping),
        stops("samples-500", 3, |c| {
            c.default_samples = reply(500, &json!({}));
        }),
        stops("samples-key-missing", 3, |c| {
            c.default_samples = reply(200, &json!({}));
        }),
        stops("samples-not-json", 3, |c| {
            c.default_samples = (200, b"no".to_vec());
        }),
        crashes(
            "samples-body-is-a-list",
            Crash::With("'list' object has no attribute 'get'"),
            0,
            |c| {
                c.default_samples = reply(200, &json!([]));
            },
        ),
        crashes(
            "sample-without-predicate",
            Crash::With("KeyError: 'predicate'"),
            0,
            |c| {
                c.default_samples = reply(200, &json!({"samples": [{"rows": 1, "value": "x"}]}));
            },
        ),
        crashes("sample-is-a-list", Crash::With("TypeError"), 0, |c| {
            c.default_samples = reply(200, &json!({"samples": [[1]]}));
        }),
        crashes(
            "sample-is-a-number",
            Crash::With("TypeError: 'int' object is not subscriptable"),
            0,
            |c| {
                c.default_samples = reply(200, &json!({"samples": [5]}));
            },
        ),
        sc("sample-values-are-printed-like-python", |c| {
            c.default_samples = reply(
                200,
                &json!({"samples": [
                    {"predicate": "a", "rows": 2, "value": null},
                    {"predicate": 7, "rows": true, "value": ["x", "y'z"]},
                    {"predicate": "b", "rows": 3, "value": {"k": 1}}]}),
            );
        }),
    ];
    for name in EVENT_NAMES {
        cases.push(stops(&format!("events-truncated-{name}"), 3, |c| {
            c.events.push((
                name,
                reply(200, &json!({"entries": [], "maybe_truncated": true})),
            ));
        }));
        cases.push(stops(&format!("events-500-{name}"), 3, |c| {
            c.events.push((name, reply(500, &json!({}))));
        }));
        cases.push(stops(&format!("events-entries-missing-{name}"), 3, |c| {
            c.events.push((name, reply(200, &json!({"entries": null}))));
        }));
        cases.push(crashes(
            &format!("events-body-is-a-list-{name}"),
            Crash::With("'list' object has no attribute 'get'"),
            0,
            |c| c.events.push((name, reply(200, &json!([])))),
        ));
    }
    cases.push(stops("events-not-utf8", 3, |c| {
        c.events
            .push(("card_comment", (200, vec![b'{', 0xc3, 0x28])));
    }));
    cases.push(sc("events-truncated-flag-false-is-fine", |c| {
        c.events.push((
            "repair_judged",
            reply(200, &json!({"entries": [], "maybe_truncated": false})),
        ));
    }));
    cases
}

fn fold_scenes() -> Vec<Case> {
    let both = ["next step", "next-step"];
    let judged_early = judged_row("next-step", &both, "generic", "2026-10-06T01:00:00+00:00");
    let mut cases = vec![
        stops("judged-group-is-skipped", 0, |c| {
            c.events.push((
                "repair_judged",
                entries(std::slice::from_ref(&judged_early)),
            ));
        }),
        stops("judged-with-variants-in-another-order-is-skipped", 0, |c| {
            let row = judged_row(
                "next-step",
                &["next-step", "next step"],
                "same_name",
                "2026-10-01T00:00:00+00:00",
            );
            c.events.push(("repair_judged", entries(&[row])));
        }),
        sc("judged-with-other-variants-is-judged-again", |c| {
            let row = judged_row(
                "next-step",
                &["next step", "next-step", "next_step"],
                "generic",
                "2026-10-01T00:00:00+00:00",
            );
            c.events.push(("repair_judged", entries(&[row])));
        }),
        sc("judged-under-prompt-version-1-is-not-read", |c| {
            let mut row = judged_row("next-step", &both, "generic", "2026-10-01T00:00:00+00:00");
            row["attributes"]["prompt_version"] = json!(1);
            c.events.push(("repair_judged", entries(&[row])));
        }),
        sc("judged-without-prompt-version-is-not-read", |c| {
            let mut row = judged_row("next-step", &both, "generic", "2026-10-01T00:00:00+00:00");
            row["attributes"]
                .as_object_mut()
                .unwrap()
                .remove("prompt_version");
            c.events.push(("repair_judged", entries(&[row])));
        }),
        stops("judged-with-prompt-version-2.0-is-read", 0, |c| {
            let mut row = judged_row("next-step", &both, "generic", "2026-10-01T00:00:00+00:00");
            row["attributes"]["prompt_version"] = json!(2.0);
            c.events.push(("repair_judged", entries(&[row])));
        }),
        sc("judged-row-with-null-attributes-is-skipped", |c| {
            c.events.push((
                "repair_judged",
                entries(&[json!({"id": 1, "observed_at": "t", "attributes": null})]),
            ));
        }),
        stops("judged-malformed-verdict", 3, |c| {
            let row = judged_row("next-step", &both, "dunno", "2026-10-01T00:00:00+00:00");
            c.events.push(("repair_judged", entries(&[row])));
        }),
        stops("judged-malformed-no-reason", 3, |c| {
            let mut row = judged_row("next-step", &both, "generic", "2026-10-01T00:00:00+00:00");
            row["attributes"]["reason"] = json!("");
            c.events.push(("repair_judged", entries(&[row])));
        }),
        stops("judged-malformed-empty-variants", 3, |c| {
            let row = judged_row("next-step", &[], "generic", "2026-10-01T00:00:00+00:00");
            c.events.push(("repair_judged", entries(&[row])));
        }),
        stops("judged-malformed-variant-not-a-string", 3, |c| {
            let mut row = judged_row("next-step", &both, "generic", "2026-10-01T00:00:00+00:00");
            row["attributes"]["variants"] = json!(["a", 2]);
            c.events.push(("repair_judged", entries(&[row])));
        }),
        stops("judged-malformed-no-observed-at", 3, |c| {
            let mut row = judged_row("next-step", &both, "generic", "x");
            row.as_object_mut().unwrap().remove("observed_at");
            c.events.push(("repair_judged", entries(&[row])));
        }),
        crashes(
            "judged-row-is-a-string",
            Crash::With("'str' object has no attribute 'get'"),
            0,
            |c| {
                c.events.push(("repair_judged", entries(&[json!("x")])));
            },
        ),
        crashes(
            "judged-attributes-is-a-list",
            Crash::With("'list' object has no attribute 'get'"),
            0,
            |c| {
                c.events
                    .push(("repair_judged", entries(&[json!({"attributes": [1]})])));
            },
        ),
        stops("reopened-by-a-later-comment", 0, |c| {
            c.model_calls = 1;
            c.events.push((
                "repair_judged",
                entries(std::slice::from_ref(&judged_early)),
            ));
            c.events.push((
                "card_comment",
                entries(&[comment_row(
                    77,
                    "2026-10-06T02:00:00+00:00",
                    "next-step",
                    "이건 흔한 말이라 합치면 안 돼요",
                )]),
            ));
        }),
        stops("not-reopened-by-an-earlier-comment", 0, |c| {
            c.events.push((
                "repair_judged",
                entries(std::slice::from_ref(&judged_early)),
            ));
            c.events.push((
                "card_comment",
                entries(&[comment_row(
                    77,
                    "2026-10-06T00:30:00+00:00",
                    "next-step",
                    "전에 한 말",
                )]),
            ));
        }),
        stops("not-reopened-by-a-comment-at-the-same-time", 0, |c| {
            c.events.push((
                "repair_judged",
                entries(std::slice::from_ref(&judged_early)),
            ));
            c.events.push((
                "card_comment",
                entries(&[comment_row(
                    77,
                    "2026-10-06T01:00:00+00:00",
                    "next-step",
                    "같은 때",
                )]),
            ));
        }),
        stops("not-reopened-by-a-comment-on_another_subject", 0, |c| {
            c.events.push((
                "repair_judged",
                entries(std::slice::from_ref(&judged_early)),
            ));
            c.events.push((
                "card_comment",
                entries(&[comment_row(
                    77,
                    "2026-10-06T02:00:00+00:00",
                    "other",
                    "남의 말",
                )]),
            ));
        }),
        sc("newest-judgment-time-decides-the-reopening", |c| {
            let old = judged_row("next-step", &both, "unsure", "2026-10-06T00:00:00+00:00");
            let new = judged_row("next-step", &both, "generic", "2026-10-06T05:00:00+00:00");
            c.events.push(("repair_judged", entries(&[new, old])));
            c.events.push((
                "card_comment",
                entries(&[comment_row(
                    7,
                    "2026-10-06T02:00:00+00:00",
                    "next-step",
                    "x",
                )]),
            ));
            c.model_calls = 0;
        }),
        sc("comment-after-the-older-judgment-only", |c| {
            let old = judged_row("next-step", &both, "unsure", "2026-10-06T00:00:00+00:00");
            let new = judged_row("next-step", &both, "generic", "2026-10-06T05:00:00+00:00");
            c.events.push(("repair_judged", entries(&[old, new])));
            c.events.push((
                "card_comment",
                entries(&[comment_row(
                    7,
                    "2026-10-06T02:00:00+00:00",
                    "next-step",
                    "x",
                )]),
            ));
            c.model_calls = 0;
        }),
        sc("seven-comments-newest-five-ride-the-prompt", |c| {
            let rows: Vec<Value> = (0..7)
                .map(|i| {
                    comment_row(
                        100 + i,
                        &format!("2026-10-06T0{i}:00:00+00:00"),
                        "next-step",
                        &format!("말 {i}"),
                    )
                })
                .collect();
            c.events.push(("card_comment", entries(&rows)));
        }),
        sc("comment-ties-keep-the-order-they-came", |c| {
            let rows: Vec<Value> = (0..3)
                .map(|i| {
                    comment_row(
                        200 + i,
                        "2026-10-06T01:00:00+00:00",
                        "next-step",
                        &format!("같은 때 {i}"),
                    )
                })
                .collect();
            c.events.push(("card_comment", entries(&rows)));
        }),
        sc("comment-is-multiline", |c| {
            c.events.push((
                "card_comment",
                entries(&[comment_row(
                    41,
                    "2026-10-06T02:00:00+00:00",
                    "next-step",
                    "이건 우리 제품 이름이 맞아요\n합쳐 주세요\n\n끝",
                )]),
            ));
        }),
        sc(
            "comments-of-other-hands-lanes-and-subjects-are-ignored",
            |c| {
                let mut other_judge =
                    comment_row(2, "2026-10-06T02:00:00+00:00", "next-step", "agent");
                other_judge["attributes"]["judge"] = json!("agent:x");
                let mut other_lane =
                    comment_row(3, "2026-10-06T02:00:00+00:00", "next-step", "review");
                other_lane["attributes"]["lane"] = json!("review");
                let elsewhere = comment_row(4, "2026-10-06T02:00:00+00:00", "elsewhere", "남의 것");
                c.events.push((
                    "card_comment",
                    entries(&[
                        other_judge,
                        other_lane,
                        elsewhere,
                        comment_row(1, "2026-10-06T02:00:00+00:00", "next-step", "내 말"),
                    ]),
                ));
            },
        ),
        stops("comment-without-text-is-a-refusal", 3, |c| {
            c.events.push((
                "card_comment",
                entries(&[comment_row(1, "2026-10-06T02:00:00+00:00", "next-step", "")]),
            ));
        }),
        stops("comment-id-is-not-an-int", 3, |c| {
            let mut row = comment_row(1, "2026-10-06T02:00:00+00:00", "next-step", "x");
            row["id"] = json!("1");
            c.events.push(("card_comment", entries(&[row])));
        }),
        stops("comment-id-is-a-float", 3, |c| {
            let mut row = comment_row(1, "2026-10-06T02:00:00+00:00", "next-step", "x");
            row["id"] = json!(1.5);
            c.events.push(("card_comment", entries(&[row])));
        }),
        sc("malformed-comment-of-another-hand-is-not-read", |c| {
            let mut row = comment_row(1, "2026-10-06T02:00:00+00:00", "next-step", "");
            row["attributes"]["judge"] = json!("agent:x");
            c.events.push((
                "card_comment",
                entries(&[row, json!("not a row"), json!(null)]),
            ));
        }),
        sc(
            "malformed-comment-of-a-subject-not-in-the-groups-is-not-read",
            |c| {
                c.events.push((
                    "card_comment",
                    entries(&[comment_row(1, "t", "elsewhere", "")]),
                ));
            },
        ),
        sc("unclear-press-adds-the-signal", |c| {
            c.events.push(("card_unclear", entries(&[json!({"id": 5, "observed_at": "2026-10-06T02:00:00+00:00", "attributes": {"judge": "owner", "lane": "repair", "subject": "next-step"}})])));
        }),
        sc("unclear-press-of-another-hand-or-lane-is-ignored", |c| {
            let press = |judge: &str, lane: &str, subject: &str| json!({"id": 5, "attributes": {"judge": judge, "lane": lane, "subject": subject}});
            c.events.push((
                "card_unclear",
                entries(&[
                    press("agent:x", "repair", "next-step"),
                    press("owner", "review", "next-step"),
                    press("owner", "repair", "elsewhere"),
                ]),
            ));
        }),
        sc("reviews-ride-the-prompt", |c| {
            let review = |ts: &str, idx: i64, choice: &str| json!({"id": 1, "observed_at": "t", "attributes": {"card_ts": ts, "idx": idx, "choice": choice, "subject": "next-step"}});
            c.events.push((
                "repair_reviewed",
                entries(&[
                    review("1727480000.0001", 0, "defer"),
                    review("1727480000.0002", 1, "drop"),
                    review("3.0", 2, "later"),
                ]),
            ));
        }),
        sc("a-review-without-card-ts-or-choice-prints-none", |c| {
            c.events.push((
                "repair_reviewed",
                entries(&[json!({"attributes": {"subject": "next-step"}})]),
            ));
        }),
        sc("reviews-of-other-subjects-are-not-in-the-prompt", |c| {
            c.events.push(("repair_reviewed", entries(&[json!({"attributes": {"subject": "elsewhere", "choice": "drop", "card_ts": "9", "idx": 9}})])));
        }),
        stops("review-without-subject-is-a-refusal", 3, |c| {
            c.events.push((
                "repair_reviewed",
                entries(&[json!({"id": 1, "attributes": {"choice": "defer"}})]),
            ));
        }),
        stops("review-with-empty-subject-is-a-refusal", 3, |c| {
            c.events.push((
                "repair_reviewed",
                entries(&[json!({"attributes": {"subject": ""}})]),
            ));
        }),
        crashes(
            "review-row-is-a-number",
            Crash::With("'int' object has no attribute 'get'"),
            0,
            |c| {
                c.events.push(("repair_reviewed", entries(&[json!(3)])));
            },
        ),
    ];
    cases.push(sc("cap-25-groups-20-calls", |c| {
        c.groups = groups_of(&many_groups(25));
        c.model_calls = 20;
    }));
    cases.push(sc("cap-21-groups-20-calls", |c| {
        c.groups = groups_of(&many_groups(21));
        c.model_calls = 20;
    }));
    cases.push(sc("cap-20-groups-20-calls", |c| {
        c.groups = groups_of(&many_groups(20));
        c.model_calls = 20;
    }));
    cases.push(sc("cap-19-groups-19-calls", |c| {
        c.groups = groups_of(&many_groups(19));
        c.model_calls = 19;
    }));
    cases.push(sc("cap-counts-the-groups-not-yet-judged", |c| {
        let groups = many_groups(25);
        let judged: Vec<Value> = (0..2)
            .map(|i| {
                judged_row(
                    &format!("subject-{i:02}"),
                    &[&format!("subject-{i:02}"), &format!("variant {i:02}")],
                    "generic",
                    "2026-10-01T00:00:00+00:00",
                )
            })
            .collect();
        c.groups = groups_of(&groups);
        c.events.push(("repair_judged", entries(&judged)));
        c.model_calls = 20;
    }));
    cases.push(sc("cap-with-a-reopened-group-inside-it", |c| {
        let groups = many_groups(25);
        let row = judged_row(
            "subject-03",
            &["subject-03", "variant 03"],
            "generic",
            "2026-10-01T00:00:00+00:00",
        );
        c.groups = groups_of(&groups);
        c.events.push(("repair_judged", entries(&[row])));
        c.events.push((
            "card_comment",
            entries(&[comment_row(
                9,
                "2026-10-02T00:00:00+00:00",
                "subject-03",
                "다시 봐 주세요",
            )]),
        ));
        c.model_calls = 20;
    }));
    cases.push(sc(
        "a-group-without-variants-past-the-cap-is-never-looked-at",
        |c| {
            let mut groups = many_groups(20);
            groups.push(json!({"subject": "zz", "rows": 1}));
            c.groups = groups_of(&groups);
            c.model_calls = 20;
        },
    ));
    cases.push(crashes(
        "a-group-without-a-subject-past-the-cap-is-looked-at-before-the-run",
        Crash::With("KeyError: 'subject'"),
        0,
        |c| {
            let mut groups = many_groups(20);
            groups.push(json!({"rows": 1}));
            c.groups = groups_of(&groups);
        },
    ));
    cases
}

fn prompt_scenes() -> Vec<Case> {
    vec![
        sc(
            "facts-of-each-group-and-sorted-spellings-in-the-query",
            |c| {
                c.groups = groups_of(&[
                    group("spark-connect", &["spark-connect", "spark connect"]),
                    next_step(),
                ]);
                c.samples = vec![
                    (
                        "variant=spark+connect".to_owned(),
                        reply(
                            200,
                            &json!({"samples": [{"predicate": "usage", "rows": 22, "value": "spark connect 의 쓰임"}]}),
                        ),
                    ),
                    (
                        "variant=next+step".to_owned(),
                        reply(
                            200,
                            &json!({"samples": [{"predicate": "usage", "rows": 22, "value": "next step 의 쓰임"}]}),
                        ),
                    ),
                ];
                c.model_calls = 2;
            },
        ),
        sc(
            "spellings-with-markup-spaces-and-hangul-are-quoted-like-urlencode",
            |c| {
                c.groups = groups_of(&[group(
                    "a&b",
                    &["b c&d=e", "a/b~c_d.e-f", "한글 +x", "it's \"q\""],
                )]);
            },
        ),
        sc("several-facts", |c| {
            c.default_samples = reply(
                200,
                &json!({"samples": [
                {"predicate": "action", "rows": 198, "value": "playwright 설치 확인"},
                {"predicate": "usage", "rows": 3, "value": "한 줄\n두 줄"},
                {"predicate": "x", "rows": 0, "value": ""}]}),
            );
        }),
        sc("no-facts-is-unsure-without-the-model", |c| {
            c.default_samples = reply(200, &json!({"samples": []}));
            c.model_calls = 0;
        }),
        sc("no-facts-and-facts-in-one-run", |c| {
            c.groups = groups_of(&[
                next_step(),
                group("spark-connect", &["spark connect", "spark-connect"]),
            ]);
            c.samples = vec![(
                "variant=next".to_owned(),
                reply(200, &json!({"samples": []})),
            )];
        }),
        sc("no-facts-ignores-the-owners-comment-ids", |c| {
            c.default_samples = reply(200, &json!({"samples": []}));
            c.events.push((
                "card_comment",
                entries(&[comment_row(
                    5,
                    "2026-10-06T02:00:00+00:00",
                    "next-step",
                    "x",
                )]),
            ));
            c.model_calls = 0;
        }),
        sc("rows-and-notes-missing-print-none", |c| {
            c.groups = groups_of(&[json!({"subject": "s", "variants": ["s a", "s"]})]);
        }),
        sc("rows-and-notes-null-and-float", |c| {
            c.groups = groups_of(&[
                json!({"subject": "s", "variants": ["s a", "s"], "rows": null, "notes": 2.5}),
            ]);
        }),
        sc("two-groups-with-the-same-subject-are-both-judged", |c| {
            c.groups = groups_of(&[next_step(), next_step()]);
            c.model_calls = 2;
        }),
        sc("subject-and-spellings-that-are-not-strings", |c| {
            c.groups = groups_of(&[
                json!({"subject": 5, "variants": ["a", 2, null, true], "rows": 1, "notes": 1}),
            ]);
        }),
        sc("variants-given-as-a-string-are-its-characters", |c| {
            c.groups =
                groups_of(&[json!({"subject": "s", "variants": "ab", "rows": 1, "notes": 1})]);
        }),
        sc("variants-given-as-a-dict-are-its-keys", |c| {
            c.groups = groups_of(&[
                json!({"subject": "s", "variants": {"x": 1, "y": 2}, "rows": 1, "notes": 1}),
            ]);
        }),
        sc("a-spelling-list-the-door-sent-unsorted", |c| {
            c.groups = groups_of(&[group("zeta", &["zeta b", "zeta a", "zeta"])]);
        }),
    ]
}

fn answer_scenes() -> Vec<Case> {
    let mut cases = vec![
        answers("answer-generic", say("generic", "흔한 말이다"), 0),
        answers("answer-unsure", say("unsure", "못 가른다"), 0),
        answers(
            "answer-fenced-json",
            text(
                "```json\n{\"verdict\": \"unsure\", \"reason\": \"어느 쪽인지 모르겠습니다\"}\n```",
            ),
            0,
        ),
        answers(
            "answer-fenced-upper",
            text("```JSON\n{\"verdict\": \"generic\", \"reason\": \"x\"}\n```"),
            0,
        ),
        answers(
            "answer-fenced-without-a-language",
            text("```\n{\"verdict\": \"generic\", \"reason\": \"x\"}\n```"),
            0,
        ),
        answers(
            "answer-fenced-with-words-around",
            text("답은 이렇다.\n```json\n{\"verdict\": \"same_name\", \"reason\": \"y\"}\n```\n끝"),
            0,
        ),
        answers(
            "answer-fence-never-closed",
            text("```json\n{\"verdict\": \"same_name\", \"reason\": \"y\"}"),
            4,
        ),
        answers(
            "answer-two-fences-the-first-wins",
            text(
                "```json\n{\"verdict\": \"same_name\", \"reason\": \"a\"}\n```\n```json\n{\"verdict\": \"generic\", \"reason\": \"b\"}\n```",
            ),
            0,
        ),
        answers(
            "answer-with-spaces-around",
            text("  \n {\"verdict\": \"same_name\", \"reason\": \"z\"} \n\n"),
            0,
        ),
        answers(
            "answer-with-extra-keys",
            text("{\"verdict\": \"generic\", \"reason\": \"z\", \"confidence\": 0.9}"),
            0,
        ),
        answers("answer-not-json", text("not json at all"), 4),
        answers("answer-empty", text(""), 4),
        answers(
            "answer-verdict-dunno",
            text("{\"verdict\": \"dunno\", \"reason\": \"모름\"}"),
            4,
        ),
        answers(
            "answer-verdict-with-a-trailing-space",
            text("{\"verdict\": \"same_name \", \"reason\": \"x\"}"),
            4,
        ),
        answers(
            "answer-verdict-null",
            text("{\"verdict\": null, \"reason\": \"x\"}"),
            4,
        ),
        answers("answer-verdict-missing", text("{\"reason\": \"x\"}"), 4),
        answers(
            "answer-verdict-a-number",
            text("{\"verdict\": 3, \"reason\": \"x\"}"),
            4,
        ),
        answers(
            "answer-verdict-a-list",
            text("{\"verdict\": [\"same_name\"], \"reason\": \"x\"}"),
            4,
        ),
        answers(
            "answer-verdict-true",
            text("{\"verdict\": true, \"reason\": \"x\"}"),
            4,
        ),
        answers(
            "answer-verdict-with-a-quote",
            text("{\"verdict\": \"it's\", \"reason\": \"x\"}"),
            4,
        ),
        answers(
            "answer-reason-missing",
            text("{\"verdict\": \"same_name\"}"),
            4,
        ),
        answers(
            "answer-reason-spaces",
            text("{\"verdict\": \"same_name\", \"reason\": \"  \\t\\n \"}"),
            4,
        ),
        answers(
            "answer-reason-null",
            text("{\"verdict\": \"same_name\", \"reason\": null}"),
            4,
        ),
        answers(
            "answer-reason-zero",
            text("{\"verdict\": \"same_name\", \"reason\": 0}"),
            4,
        ),
        answers(
            "answer-reason-a-number",
            text("{\"verdict\": \"same_name\", \"reason\": 42}"),
            0,
        ),
        answers(
            "answer-reason-true",
            text("{\"verdict\": \"same_name\", \"reason\": true}"),
            0,
        ),
        answers(
            "answer-reason-a-list",
            text("{\"verdict\": \"same_name\", \"reason\": [\"a\", \"b'c\", 1]}"),
            0,
        ),
        answers(
            "answer-reason-a-dict",
            text("{\"verdict\": \"same_name\", \"reason\": {\"k\": [1, null]}}"),
            0,
        ),
        answers(
            "answer-reason-folds-whitespace",
            text("{\"verdict\": \"same_name\", \"reason\": \"한  줄\\n두 줄\\t세\\u00a0줄\"}"),
            0,
        ),
        answers("answer-is-a-list", text("[\"same_name\"]"), 4),
        answers("answer-is-a-string", text("\"same_name\""), 4),
        answers("answer-is-a-number", text("5"), 4),
        answers("answer-is-null", text("null"), 4),
    ];
    for n in [1, 399, 400, 401, 500] {
        cases.push(answers(
            &format!("answer-reason-of-{n}-characters"),
            say("same_name", &"가".repeat(n)),
            0,
        ));
    }
    cases.push(answers(
        "answer-reason-of-400-after-folding",
        say(
            "same_name",
            &format!("{}   {}", "가".repeat(200), "나".repeat(199)),
        ),
        0,
    ));
    cases.push(sc("answers-one-failure-and-one-success-exit-zero", |c| {
        c.groups = groups_of(&[next_step(), group("b", &["b a", "b"])]);
        c.ollama = vec![text("nope"), say("same_name", "ok")];
        c.model_calls = 2;
    }));
    cases.push(sc("answers-failure-first-then-the-rest-succeed", |c| {
        c.groups = groups_of(&many_groups(25));
        c.ollama = vec![
            text("ollama said nothing useful"),
            say("same_name", "같은 이름의 갈라진 철자"),
        ];
        c.model_calls = 20;
    }));
    cases.push(sc("answers-two-failures-no-success", |c| {
        c.groups = groups_of(&[next_step(), group("b", &["b a", "b"])]);
        c.ollama = vec![text("nope")];
        c.model_calls = 2;
        c.exit = 4;
    }));
    cases
}

fn ollama_scenes() -> Vec<Case> {
    let three = || {
        groups_of(&[
            next_step(),
            group("b", &["b a", "b"]),
            group("c", &["c a", "c"]),
        ])
    };
    vec![
        sc("ollama-answer-in-many-chunks", |c| {
            c.ollama = vec![Ollama::Stream(
                [
                    "{",
                    "\"verdict\"",
                    ": \"gen",
                    "eric\", ",
                    "\"reason\": \"여러",
                    " 조각\"}",
                ]
                .map(str::to_owned)
                .to_vec(),
            )];
        }),
        sc("ollama-load-chunk-in-the-middle-is-skipped", |c| {
            c.ollama = vec![Ollama::Raw(200, concat!(
                r#"{"model":"m","message":{"role":"assistant","content":""},"done":true,"done_reason":"load"}"#, "\n",
                r#"{"model":"m","message":{"role":"assistant","content":"{\"verdict\": \"unsure\", \"reason\": \"ok\"}"},"done":false}"#, "\n",
                r#"{"model":"m","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop"}"#, "\n",
            ).as_bytes().to_vec())];
        }),
        sc("ollama-body-without-a-final-newline", |c| {
            c.ollama = vec![Ollama::Raw(200, br#"{"message":{"role":"assistant","content":"{\"verdict\": \"unsure\", \"reason\": \"ok\"}"},"done":true,"done_reason":"stop"}"#.to_vec())];
        }),
        stops("ollama-chunk-without-a-message", 3, |c| {
            c.model_calls = 1;
            c.ollama = vec![Ollama::Raw(
                200,
                b"{\"done\":false}\n{\"done\":true}\n".to_vec(),
            )];
        }),
        stops("ollama-chunk-without-a-role", 3, |c| {
            c.model_calls = 1;
            c.ollama = vec![Ollama::Raw(
                200,
                b"{\"message\":{\"content\":\"a\"},\"done\":false}\n".to_vec(),
            )];
        }),
        stops("ollama-chunk-whose-message-is-a-string", 3, |c| {
            c.model_calls = 1;
            c.ollama = vec![Ollama::Raw(
                200,
                b"{\"message\":\"a\",\"done\":false}\n".to_vec(),
            )];
        }),
        crashes("ollama-dead", Crash::Any, 0, |c| c.ollama_at = Place::Dead),
        crashes("ollama-dropping", Crash::Any, 1, |c| {
            c.ollama_at = Place::Dropping;
        }),
        crashes(
            "ollama-model-not-found",
            Crash::With("model 'x' not found (status code: 404)"),
            1,
            |c| {
                c.ollama = vec![Ollama::Raw(
                    404,
                    br#"{"error":"model 'x' not found"}"#.to_vec(),
                )];
            },
        ),
        crashes(
            "ollama-error-status-with-plain-text",
            Crash::With("boom (status code: 500)"),
            1,
            |c| {
                c.ollama = vec![Ollama::Raw(500, b"boom".to_vec())];
            },
        ),
        crashes(
            "ollama-error-status-with-json-without-error",
            Crash::With("{\"detail\":\"x\"} (status code: 502)"),
            1,
            |c| {
                c.ollama = vec![Ollama::Raw(502, br#"{"detail":"x"}"#.to_vec())];
            },
        ),
        crashes(
            "ollama-error-status-with-empty-body",
            Crash::With("(status code: 503)"),
            1,
            |c| {
                c.ollama = vec![Ollama::Raw(503, Vec::new())];
            },
        ),
        crashes(
            "ollama-error-line-inside-the-stream",
            Crash::With("model crashed (status code: -1)"),
            1,
            |c| {
                c.ollama = vec![Ollama::Raw(200, b"{\"message\":{\"role\":\"assistant\",\"content\":\"{\"},\"done\":false}\n{\"error\":\"model crashed\"}\n".to_vec())];
            },
        ),
        crashes(
            "ollama-line-is-a-list",
            Crash::With("'list' object has no attribute 'get'"),
            1,
            |c| {
                c.ollama = vec![Ollama::Raw(200, b"[1]\n".to_vec())];
            },
        ),
        stops("ollama-empty-body", 3, |c| {
            c.model_calls = 1;
            c.ollama = vec![Ollama::Raw(200, Vec::new())];
        }),
        stops("ollama-only-a-load-chunk", 3, |c| {
            c.model_calls = 1;
            c.ollama = vec![Ollama::Raw(200, br#"{"message":{"role":"assistant","content":""},"done":true,"done_reason":"load"}"#.to_vec())];
        }),
        stops("ollama-blank-line-in-the-stream", 3, |c| {
            c.model_calls = 1;
            let chunk = r#"{"message":{"role":"assistant","content":"a"},"done":false}"#;
            c.ollama = vec![Ollama::Raw(
                200,
                format!("{chunk}\n\n{chunk}\n").into_bytes(),
            )];
        }),
        stops("ollama-garbage-line", 3, |c| {
            c.model_calls = 1;
            c.ollama = vec![Ollama::Raw(200, b"oops\n".to_vec())];
        }),
        sc(
            "ollama-second-call-fails-after-the-first-is-recorded",
            |c| {
                c.groups = three();
                c.ollama = vec![
                    say("same_name", "a"),
                    Ollama::Raw(500, br#"{"error":"busy"}"#.to_vec()),
                ];
                c.exit = 1;
                c.model_calls = 2;
                c.crash = Crash::With("busy (status code: 500)");
            },
        ),
        sc(
            "ollama-empty-body-on-the-second-call-stops-after-one-record",
            |c| {
                c.groups = three();
                c.ollama = vec![say("generic", "a"), Ollama::Raw(200, Vec::new())];
                c.exit = 3;
                c.model_calls = 2;
            },
        ),
    ]
}

fn record_scenes() -> Vec<Case> {
    vec![
        sc(
            "record-door-refuses-the-event-and-the-spool-takes-it",
            |c| c.events_post = 500,
        ),
        sc("record-spool-lines-are-appended", |c| {
            c.events_post = 500;
            c.groups = groups_of(&[next_step(), group("b", &["b a", "b"])]);
            c.spool_pre = Some("{\"already\": \"here\"}\n".to_owned());
            c.model_calls = 2;
        }),
        stops("record-door-refuses-and-the-spool-is-blocked", 3, |c| {
            c.model_calls = 1;
            c.events_post = 500;
            c.spool_blocked = true;
        }),
        stops("record-sink-timeout-is-not-a-number", 3, |c| {
            c.model_calls = 1;
            c.env.push(("BORING_EVENT_SINK_TIMEOUT", "abc".to_owned()));
        }),
        sc("record-spool-only", |c| {
            c.env.push(("BORING_EVENT_SINK", "spool".to_owned()));
        }),
        sc("record-both-door-and-spool", |c| {
            c.env.push(("BORING_EVENT_SINK", "both".to_owned()));
        }),
        answers("record-failed-answer-reaches-the-door", text("nope"), 4),
        sc("record-failed-answer-lands-in-the-spool", |c| {
            c.ollama = vec![text("nope")];
            c.events_post = 500;
            c.exit = 4;
        }),
        sc("record-two-judgments-two-posts", |c| {
            c.groups = groups_of(&[next_step(), group("b", &["b a", "b"])]);
            c.model_calls = 2;
        }),
        sc("record-comment-ids-ride-the-event", |c| {
            c.events.push((
                "card_comment",
                entries(&[
                    comment_row(41, "2026-10-06T03:00:00+00:00", "next-step", "a"),
                    comment_row(40, "2026-10-06T02:00:00+00:00", "next-step", "b"),
                ]),
            ));
        }),
    ]
}

fn shape_scenes() -> Vec<Case> {
    vec![
        stops(
            "one-spelling-and-no-facts-fails-the-judgment-model",
            3,
            |c| {
                c.groups = groups_of(&[
                    json!({"subject": "s", "variants": ["only"], "rows": 1, "notes": 1}),
                ]);
                c.default_samples = reply(200, &json!({"samples": []}));
            },
        ),
        stops(
            "one-spelling-and-a-good-answer-fails-after-the-model",
            3,
            |c| {
                c.model_calls = 1;
                c.groups = groups_of(&[
                    json!({"subject": "s", "variants": ["only"], "rows": 1, "notes": 1}),
                ]);
            },
        ),
        stops(
            "one-spelling-and-a-bad-answer-fails-the-failure-model",
            3,
            |c| {
                c.model_calls = 1;
                c.ollama = vec![text("nope")];
                c.groups = groups_of(&[
                    json!({"subject": "s", "variants": ["only"], "rows": 1, "notes": 1}),
                ]);
            },
        ),
        stops("no-spellings-and-no-facts", 3, |c| {
            c.groups = groups_of(&[json!({"subject": "s", "variants": [], "rows": 1, "notes": 1})]);
            c.default_samples = reply(200, &json!({"samples": []}));
        }),
        stops(
            "two-spellings-after-a-group-with-one-record-the-first",
            3,
            |c| {
                c.model_calls = 2;
                c.groups = groups_of(&[next_step(), json!({"subject": "s", "variants": ["only"]})]);
            },
        ),
        crashes(
            "group-without-a-subject",
            Crash::With("KeyError: 'subject'"),
            0,
            |c| {
                c.groups = groups_of(&[json!({"variants": ["a b", "a"]})]);
            },
        ),
        crashes(
            "group-without-variants",
            Crash::With("KeyError: 'variants'"),
            0,
            |c| {
                c.groups = groups_of(&[json!({"subject": "a"})]);
            },
        ),
        crashes(
            "group-variants-is-a-number",
            Crash::With("TypeError: 'int' object is not iterable"),
            0,
            |c| {
                c.groups = groups_of(&[json!({"subject": "a", "variants": 5})]);
            },
        ),
        crashes(
            "group-variants-is-null",
            Crash::With("TypeError: 'NoneType' object is not iterable"),
            0,
            |c| {
                c.groups = groups_of(&[json!({"subject": "a", "variants": null})]);
            },
        ),
        crashes(
            "a-good-group-then-a-group-without-a-subject",
            Crash::With("KeyError: 'subject'"),
            0,
            |c| {
                c.groups = groups_of(&[next_step(), json!({"variants": ["a b", "a"]})]);
            },
        ),
        sc("subject-with-newlines-and-quotes", |c| {
            c.groups = groups_of(&[group("it's a \"name\"\nwith lines", &["x y", "x-y"])]);
        }),
        sc("subject-and-reason-in-many-scripts", |c| {
            c.groups = groups_of(&[group("日本語 👍 ñ", &["日本語 👍", "日本語-👍"])]);
            c.ollama = vec![say("same_name", "이유 \u{1f600} ñ 日本語")];
        }),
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
    groups: Reply,
    events: HashMap<String, Reply>,
    samples: Vec<(String, Reply)>,
    default_samples: Reply,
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

async fn door_route(
    State(fake): State<DoorFake>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    fake.seen.lock().unwrap().push(Seen {
        method: method.to_string(),
        target: uri
            .path_and_query()
            .map(ToString::to_string)
            .unwrap_or_default(),
        content_type: headers
            .get("content-type")
            .map(|v| v.to_str().unwrap_or("<binary>").to_owned()),
        body: body.to_vec(),
    });
    let query = uri.query().unwrap_or_default();
    match (method.as_str(), uri.path().trim_start_matches('/')) {
        ("GET", "repairs/split-subjects") => answer(fake.groups.0, fake.groups.1.clone()),
        ("GET", "repairs/split-subjects/samples") => {
            let (status, body) = fake
                .samples
                .iter()
                .find(|(needle, _)| query.contains(needle.as_str()))
                .map_or(&fake.default_samples, |(_, r)| r);
            answer(*status, body.clone())
        }
        ("GET", "events") => {
            let name = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("event="))
                .unwrap_or_default();
            match fake.events.get(name) {
                Some((status, body)) => answer(*status, body.clone()),
                None => answer(200, br#"{"entries": []}"#.to_vec()),
            }
        }
        ("POST", "events") => answer(fake.events_post, b"{}".to_vec()),
        _ => answer(404, b"{}".to_vec()),
    }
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
    door: Vec<Seen>,
    ollama: Vec<Value>,
    spool: Option<Vec<u8>>,
    drops: usize,
}

struct Urls {
    door: String,
    ollama: String,
}

fn build_world(world: &Path, case: &Case) {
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

fn run_side(python_side: bool, case: &Case, world: &Path, urls: &Urls) -> Out {
    assert_fake("the door", &urls.door);
    assert_fake("Ollama", &urls.ollama);
    let mut cmd = if python_side {
        let mut c = Command::new(python());
        c.arg(root().join("agents/slack/card_repair_judge.py"));
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.args(["card", "repair-judge", "--now", NOW]);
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
            .env("REPAIR_JUDGE_PARITY_NOW", NOW);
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
    const REJECT: &str = "[repair-judge] 판정 거부: ";
    const OURS: [&str; 6] = [
        ": HTTP Error ",
        "maybe_truncated=true",
        " 가 없다: ",
        "malformed repair_",
        "No data received from Ollama stream.",
        "could not convert string to float",
    ];
    text.lines()
        .map(|line| {
            if let Some(rest) = line.strip_prefix(REJECT) {
                if OURS.iter().any(|o| rest.contains(o)) {
                    return line.to_owned();
                }
                if rest.starts_with("1 validation error for ") {
                    let cut = rest.find(" [type=").unwrap_or(rest.len());
                    return format!("{REJECT}{}", &rest[..cut]);
                }
                if rest.starts_with("http://127.0.0.1:") {
                    let end = rest.find(": ").map_or(rest.len(), |i| i + 1);
                    return format!("{REJECT}{}", &rest[..end]);
                }
                return REJECT.to_owned();
            }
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
            line.to_owned()
        })
        .filter(|line| !line.is_empty())
        .collect()
}

fn last_line(text: &str) -> &str {
    text.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
}

struct Verdict {
    name: String,
    diffs: Vec<String>,
    rust: (i32, usize),
}

async fn run_case(case: Case, work: PathBuf) -> Verdict {
    let door_seen = Arc::new(Mutex::new(Vec::new()));
    let ollama_seen = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let door_fake = DoorFake {
        groups: case.groups.clone(),
        events: case
            .events
            .iter()
            .map(|(n, r)| ((*n).to_owned(), r.clone()))
            .collect(),
        samples: case.samples.clone(),
        default_samples: case.default_samples.clone(),
        events_post: case.events_post,
        seen: Arc::clone(&door_seen),
    };
    let ollama_fake = OllamaFake {
        script: case.ollama.clone(),
        calls: Arc::clone(&calls),
        seen: Arc::clone(&ollama_seen),
    };
    let door_base = serve(Router::new().fallback(door_route).with_state(door_fake)).await;
    let ollama_base = serve(Router::new().fallback(ollama_route).with_state(ollama_fake)).await;
    let (door_drop, door_drops) = dropping_listener();
    let (ollama_drop, ollama_drops) = dropping_listener();
    let urls = Arc::new(Urls {
        door: match case.door_at {
            Place::Fake => door_base,
            Place::Dead => dead_url(),
            Place::Dropping => door_drop,
        },
        ollama: match case.ollama_at {
            Place::Fake => ollama_base,
            Place::Dead => dead_url(),
            Place::Dropping => ollama_drop,
        },
    });

    let dir = work.join(case.name.replace([' ', '/'], "_"));
    let mut sides = Vec::new();
    for python_side in [true, false] {
        let world = dir.join(if python_side { "py" } else { "rs" });
        std::fs::create_dir_all(&world).unwrap();
        let world = world.canonicalize().unwrap();
        build_world(&world, &case);
        door_seen.lock().unwrap().clear();
        ollama_seen.lock().unwrap().clear();
        calls.store(0, Ordering::SeqCst);
        let before = (
            door_drops.load(Ordering::SeqCst),
            ollama_drops.load(Ordering::SeqCst),
        );
        let (c, w, u) = (case.clone(), world.clone(), Arc::clone(&urls));
        let out = tokio::task::spawn_blocking(move || run_side(python_side, &c, &w, &u))
            .await
            .unwrap();
        let drops = door_drops.load(Ordering::SeqCst) - before.0
            + ollama_drops.load(Ordering::SeqCst)
            - before.1;
        sides.push(Side {
            out,
            door: door_seen.lock().unwrap().clone(),
            ollama: ollama_seen.lock().unwrap().clone(),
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
            if !py.out.stderr.starts_with("Traceback") {
                diffs.push(format!(
                    "python was expected to die with a traceback: {:?}",
                    py.out.stderr
                ));
            }
            if !rs.out.stderr.starts_with("[repair-judge] ") {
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
    if py.drops != rs.drops {
        diffs.push(format!(
            "connections dropped py={} rs={}",
            py.drops, rs.drops
        ));
    }
    let model_calls =
        rs.ollama.len() + usize::from(matches!(case.ollama_at, Place::Dropping)) * rs.drops;
    if (rs.out.code, model_calls) != (case.exit, case.model_calls) {
        diffs.push(format!(
            "expected (exit, calls to Ollama) {:?}, rust gave {:?}: Python and Rust agree on a result nobody expects",
            (case.exit, case.model_calls),
            (rs.out.code, model_calls)
        ));
    }
    Verdict {
        name: case.name.clone(),
        diffs,
        rust: (rs.out.code, model_calls),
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
                "PASS {:75} exit {} model calls {}",
                v.name, v.rust.0, v.rust.1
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
async fn repair_judge_answers_like_card_repair_judge_py() {
    let mut cases = scenes();
    let names: std::collections::HashSet<_> = cases.iter().map(|c| c.name.clone()).collect();
    assert_eq!(names.len(), cases.len(), "two scenes share a name");
    // For iterating by hand only: REPAIR_JUDGE_PARITY_ONLY=<part of a case name>.
    if let Ok(only) = std::env::var("REPAIR_JUDGE_PARITY_ONLY") {
        cases.retain(|c| c.name.contains(&only));
        assert!(!cases.is_empty(), "no case name contains {only:?}");
    }
    let verdicts = run_all(cases).await;
    report(&verdicts);
}

/// The guard under every case: an address that is not on this machine goes to the proxy the
/// harness names and nowhere else. Ollama's address is a name that cannot resolve (`.invalid`)
/// and the proxy hangs up, so each side must try the proxy (a connection counted there), show the
/// fake door nothing past the reads, never reach the fake Ollama, and give up in seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_address_off_the_machine_goes_to_the_proxy_and_nowhere_else() {
    python_ready();
    let (proxy, proxied) = dropping_listener();
    let door_seen = Arc::new(Mutex::new(Vec::new()));
    let base_case = base();
    let door_fake = DoorFake {
        groups: base_case.groups.clone(),
        events: HashMap::new(),
        samples: Vec::new(),
        default_samples: base_case.default_samples.clone(),
        events_post: 200,
        seen: Arc::clone(&door_seen),
    };
    let door = serve(Router::new().fallback(door_route).with_state(door_fake)).await;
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
    let mut codes = Vec::new();
    for python_side in [true, false] {
        let world = work.path().join(if python_side { "py" } else { "rs" });
        std::fs::create_dir_all(&world).unwrap();
        build_world(&world, &case);
        door_seen.lock().unwrap().clear();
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
        assert_eq!(out.code, 1, "{side}: stderr {}", out.stderr);
        codes.push(out.code);
        // the reads happened (the door is loopback), then the model call failed at the proxy
        let door_gets = door_seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.method == "GET")
            .count();
        assert_eq!(
            door_gets, 6,
            "{side}: five reads and the facts under the one group"
        );
    }
    assert_eq!(codes[0], codes[1]);
}
