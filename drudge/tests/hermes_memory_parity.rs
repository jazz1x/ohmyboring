//! `drudge hook hermes-memory` against the boring-memory plugin's `_pre_llm_call` — same message,
//! same context text.
//!
//! The Python side is the plugin itself: a snippet loads `agents/hermes/plugins/boring-memory`,
//! calls `register()` with a recording ctx and invokes the registered `pre_llm_call` the way
//! hermes does (keyword arguments from the hook's `extra`). The Rust side is the subcommand fed
//! the shell-hook stdin shape. Both run in an empty HOME with a cleared environment against one
//! fake engine (axum) and one temp vault. What must be identical, per scene:
//!   * stdout bytes (`json.dumps` of the plugin's dict, or nothing) and exit code 0
//!   * the requests the engine received — `/search` byte for byte, `/handover` with the clock masked
//!   * the injection ledger: untouched, because the plugin only reads it
//!   * the stderr lines that are ours, up to the free text of a transport error
//!
//! Python is `$HERMES_PARITY_PYTHON`, else the checkout's `.venv/bin/python`, else `python3`; it
//! needs the `memory` extra (langgraph). A python that cannot start or import is a red test, not a
//! skip: a parity test that quietly compares nothing proves nothing.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines
)]

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

const PLUGIN_SNIPPET: &str = r#"
import importlib.util, json, os, sys
root = os.environ["BORING_HOME"]
spec = importlib.util.spec_from_file_location(
    "boring_memory_plugin", os.path.join(root, "agents/hermes/plugins/boring-memory/__init__.py"))
plugin = importlib.util.module_from_spec(spec)
spec.loader.exec_module(plugin)

class Ctx:
    def __init__(self):
        self.hooks = {}
    def register_hook(self, name, callback):
        self.hooks[name] = callback

ctx = Ctx()
plugin.register(ctx)
data = json.load(sys.stdin)
result = ctx.hooks["pre_llm_call"](session_id=data["session_id"], **data["extra"])
if result is not None:
    print(json.dumps(result))
"#;

const NOTE_2121: &str = "---
id: wiki-2121
title: '카드·주간 브리핑을 hermes 가 실행'
kind: note
date: 2026-09-28
---

첫째 문단 — 카드와 주간 브리핑을 hermes 가 실행하게 했다.

둘째 문단 — 둘째 주자가 두 번 올라가지 못하게 카드는 오늘 자기 사건을 읽는다.
";

#[derive(Clone, Copy, PartialEq)]
enum Door {
    Live,
    Dead,
    Unset,
}

#[derive(Clone)]
struct Scene {
    name: &'static str,
    platform: &'static str,
    message: Value,
    session: &'static str,
    notes: Vec<(&'static str, String)>,
    ledger_seed: Vec<Value>,
    search_status: u16,
    search: Value,
    handover_status: u16,
    door: Door,
    env: Vec<(&'static str, &'static str)>,
    // What the plugin must have produced, so that two silences cannot pass for a match.
    has: Vec<&'static str>,
    searches: usize,
    handovers: usize,
    stderr_lines: usize,
}

fn scene(name: &'static str) -> Scene {
    Scene {
        name,
        platform: "slack",
        message: json!("이 메시지는 충분히 길다"),
        session: "slack:C9:1727496000.000100",
        notes: vec![("wiki-2121", NOTE_2121.to_owned())],
        ledger_seed: Vec::new(),
        search_status: 200,
        search: json!({"hits": []}),
        handover_status: 200,
        door: Door::Live,
        env: Vec::new(),
        has: Vec::new(),
        searches: 1,
        handovers: 0,
        stderr_lines: 0,
    }
}

fn hit(name: &str, snippet: &str) -> Value {
    json!({
        "id": name,
        "source_path": format!("/vault/wiki/{name}.md"),
        "project": "omb",
        "origin": "wiki",
        "snippet": snippet,
        "dist": 0.41,
        "dist_kind": "vector_cosine",
        "used_count": 0,
        "contested_count": 0,
        "said_by_owner": 1,
        "superseded_by": [],
        "claims": [],
        "claims_total": 0,
        "related": [],
    })
}

fn five_hits() -> Vec<Value> {
    let mut first = hit(
        "wiki-1234",
        &format!(
            "{}## 결정 노드 완료 = 커밋 수 완료 통지가 곧 엣지",
            "배경 ".repeat(120)
        ),
    );
    first["used_count"] = json!(2);
    first["claims"] = json!([{
        "kind": "decision", "subject": "morning-card-runner", "predicate": "status",
        "value": "hermes cron 이 문을 통해 카드를 실행"
    }]);
    first["claims_total"] = json!(1);
    vec![
        first,
        hit("wiki-5678", "두 번째 노트 본문"),
        hit("wiki-7777", "세 번째  노트\n본문"),
        hit("wiki-8888", "네 번째는 대조군"),
        hit("wiki-9090", "다섯 번째도 대조군"),
    ]
}

/// The ledger file a scene starts from, `None` when it starts without one.
fn seed_text(rows: &[Value]) -> Option<String> {
    (!rows.is_empty()).then(|| rows.iter().map(|r| r.to_string() + "\n").collect())
}

fn seed_row(session: &str, sources: &[&str]) -> Value {
    let hits: Vec<Value> = sources.iter().map(|s| json!({"src": s})).collect();
    json!({"session_id": session, "ts": 1.0, "prompt_words": [], "hits": hits, "controls": []})
}

fn scenes() -> Vec<Scene> {
    let long_body = "가나다라마바사 아자차카타파하\n".repeat(80);
    let long_note = format!("---\ntitle: 긴 노트\ndate: 2026-10-01\n---\n{long_body}");
    let hits = five_hits();

    let mut related_first = hit("wiki-1234", "관련 노트가 달린 본문");
    related_first["related"] = json!([
        {"source_path": "/vault/wiki/wiki-8001.md", "snippet": "첫 관련 노트"},
        {"source_path": "/vault/wiki/wiki-5678.md", "snippet": "이미 주입되는 노트"},
        {"source_path": "/vault/wiki/wiki-8002.md", "snippet": "   "},
        {"source_path": "/vault/wiki/wiki-8003.md", "snippet": "둘째 관련 노트"},
        {"source_path": "/vault/wiki/wiki-8004.md", "snippet": "예산 밖 관련 노트"},
    ]);

    let mut claimed = hit("wiki-1234", "claim 이 달린 본문");
    claimed["claims"] = json!([
        {"kind": "decision", "subject": "  a\n b ", "predicate": "is", "value": "첫 결정"},
        {"subject": "빈 값", "predicate": "is", "value": "  "},
        {"subject": "kind 없음", "predicate": "is", "value": "x".repeat(260)},
    ]);
    claimed["claims_total"] = json!(5);

    let mut far = hit("wiki-1234", "멀리 있는 노트");
    far["dist"] = json!(0.6);
    let mut flagged = hit("wiki-5678", "엔진이 표시했지만 가깝다");
    flagged["over_ceiling"] = json!(true);

    let mut used = hit("wiki-1234", "소비 표시가 붙는 노트");
    used["used_count"] = json!(3);
    used["contested_count"] = json!(1);
    used["superseded_by"] = json!(["/vault/wiki/wiki-9999.md"]);

    vec![
        Scene {
            platform: "telegram",
            message: json!("wiki-2121 이 바뀌었나요 확인해 주세요"),
            searches: 0,
            ..scene("not_slack")
        },
        Scene {
            platform: "Slack",
            message: json!("wiki-2121 이 바뀌었나요 확인해 주세요"),
            searches: 0,
            ..scene("platform_is_case_sensitive")
        },
        Scene {
            message: json!("안녕하세요"),
            searches: 0,
            ..scene("short_text")
        },
        Scene {
            message: json!("   abcdefg   "),
            searches: 0,
            ..scene("seven_chars_after_strip")
        },
        Scene {
            message: json!("가나다라마바사"),
            searches: 0,
            ..scene("seven_korean_chars_are_not_bytes")
        },
        Scene {
            message: json!("12345678"),
            search: json!({"hits": [hits[1].clone()]}),
            has: vec!["두 번째 노트 본문"],
            handovers: 1,
            ..scene("eight_chars_search")
        },
        Scene {
            message: json!("wiki-2121 변경되었나요"),
            has: vec![
                "노트 wiki-2121 — 카드·주간 브리핑을 hermes 가 실행",
                "날짜: 2026-09-28",
            ],
            ..scene("named_only")
        },
        Scene {
            message: json!("지난번 캐시 결정이 뭐였지"),
            search: json!({"hits": hits}),
            has: vec![
                "My past work experience",
                "[wiki-1234.md] (reused 2×)",
                "· [decision]",
            ],
            handovers: 1,
            ..scene("recall_only")
        },
        Scene {
            message: json!("\n  wiki-2121 이 바뀌었나요?  \n"),
            search: json!({"hits": hits}),
            has: vec!["- 노트 wiki-2121", "My past work experience"],
            handovers: 1,
            ..scene("named_and_recall")
        },
        Scene {
            message: json!("wiki-9999 이 뭐였지 알려줘"),
            search: json!({"hits": [hits[1].clone()]}),
            has: vec!["- wiki-9999 은 볼트에 없음", "두 번째 노트 본문"],
            handovers: 1,
            ..scene("missing_note")
        },
        Scene {
            message: json!("wiki-3000 wiki-2121 wiki-02121 wiki-0000003000 비교"),
            notes: vec![
                ("wiki-2121", NOTE_2121.to_owned()),
                ("wiki-3000", long_note),
            ],
            has: vec!["- 노트 wiki-3000 — 긴 노트", "- 노트 wiki-2121"],
            ..scene("long_note_body_over_800")
        },
        Scene {
            message: json!("지난번 캐시 결정이 뭐였지"),
            ledger_seed: vec![
                seed_row("slack:C9:1727496000.000100", &["wiki-1234.md"]),
                seed_row("another-session", &["wiki-5678.md"]),
            ],
            search: json!({"hits": hits}),
            has: vec!["[wiki-5678.md]", "[wiki-7777.md]", "[wiki-8888.md]"],
            handovers: 1,
            ..scene("already_injected_is_filtered")
        },
        Scene {
            message: json!("지난번 캐시 결정이 뭐였지"),
            ledger_seed: vec![seed_row(
                "slack:C9:1727496000.000100",
                &[
                    "wiki-1234.md",
                    "wiki-5678.md",
                    "wiki-7777.md",
                    "wiki-8888.md",
                    "wiki-9090.md",
                ],
            )],
            search: json!({"hits": hits}),
            ..scene("everything_already_injected")
        },
        Scene {
            message: json!("관련 노트가 있는 질문입니다"),
            search: json!({"hits": [related_first, hits[1].clone()]}),
            has: vec!["↳ shares a concept with [wiki-8001.md]", "[wiki-8003.md]"],
            handovers: 1,
            ..scene("related_notes")
        },
        Scene {
            message: json!("claim 줄이 있는 질문입니다"),
            search: json!({"hits": [claimed]}),
            has: vec![
                "· [decision] a b is: 첫 결정",
                "(declared 5, handed over 3)",
            ],
            handovers: 1,
            ..scene("claim_lines")
        },
        Scene {
            message: json!("소비 표시가 있는 질문입니다"),
            search: json!({"hits": [used]}),
            has: vec!["(reused 3×, contested 1×, superseded by wiki-9999.md)"],
            handovers: 1,
            ..scene("consumption_note")
        },
        Scene {
            message: json!("거리가 먼 노트가 섞인 질문입니다"),
            search: json!({"hits": [far, flagged]}),
            has: vec!["[wiki-1234.md]", "[wiki-5678.md]"],
            handovers: 1,
            stderr_lines: 1,
            ..scene("over_ceiling_is_judged_here")
        },
        Scene {
            message: json!([
                {"type": "text", "text": "wiki-2121 이 바뀌었나요"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                {"type": "text", "text": ""},
                {"type": "text", "text": "그림도 같이 봐 주세요"},
            ]),
            search: json!({"hits": [hits[1].clone()]}),
            has: vec!["- 노트 wiki-2121", "두 번째 노트 본문"],
            handovers: 1,
            ..scene("user_message_is_a_list")
        },
        Scene {
            message: json!("지난번 캐시 결정이 뭐였지"),
            session: "",
            search: json!({"hits": hits}),
            has: vec!["My past work experience"],
            ..scene("no_session_no_handover")
        },
        Scene {
            message: json!("지난번 캐시 결정이 뭐였지"),
            search: json!({"hits": [hits[1].clone()]}),
            handover_status: 500,
            has: vec!["두 번째 노트 본문"],
            handovers: 2,
            stderr_lines: 1,
            ..scene("handover_fails_context_stays")
        },
        Scene {
            message: json!("본문이 비어 있는 노트만 온다"),
            search: json!({"hits": [hit("wiki-1234", "")]}),
            ..scene("hit_without_lines")
        },
        Scene {
            message: json!("토큰 상한이 0 인 질문입니다"),
            env: vec![("RECALL_MAX_TOKENS", "0")],
            search: json!({"hits": [hits[1].clone()]}),
            has: vec!["두 번째 노트 본문"],
            handovers: 1,
            ..scene("knob_max_tokens_zero_is_not_sent")
        },
        Scene {
            message: json!("결과 상한이 0 인 질문입니다"),
            env: vec![("RECALL_MAX_RESULTS", "0"), ("RECALL_CONTROL_RESULTS", "0")],
            search: json!({"hits": hits}),
            ..scene("knob_zero_budget_omits_related_heads")
        },
        Scene {
            message: json!("음수 결과 상한인 질문입니다"),
            env: vec![("RECALL_MAX_RESULTS", "-1")],
            search: json!({"hits": hits}),
            has: vec!["[wiki-1234.md]"],
            handovers: 1,
            ..scene("knob_negative_max_results_slices_from_the_end")
        },
        Scene {
            message: json!("wiki-2121 음수 claim 상한 질문입니다"),
            env: vec![("RECALL_CLAIMS_PER_HIT", "-1")],
            searches: 0,
            stderr_lines: 1,
            ..scene("knob_negative_claims_is_refused")
        },
        Scene {
            message: json!("wiki-2121 음수 토큰 상한 질문입니다"),
            env: vec![("RECALL_MAX_TOKENS", "-5")],
            searches: 0,
            stderr_lines: 1,
            ..scene("knob_negative_max_tokens_is_refused")
        },
        Scene {
            message: json!("wiki-2121 음수 예산 질문입니다"),
            env: vec![("RECALL_MAX_RESULTS", "-5")],
            searches: 0,
            stderr_lines: 1,
            ..scene("knob_negative_budget_is_refused")
        },
        Scene {
            message: json!("wiki-2121 이 바뀌었나요 확인해 주세요"),
            door: Door::Dead,
            searches: 0,
            stderr_lines: 1,
            ..scene("engine_dead_no_context_at_all")
        },
        Scene {
            message: json!("wiki-2121 이 바뀌었나요 확인해 주세요"),
            search_status: 500,
            search: json!({"error": "boom"}),
            stderr_lines: 1,
            ..scene("engine_500_no_context_at_all")
        },
        Scene {
            message: json!("wiki-2121 이 바뀌었나요 확인해 주세요"),
            search: json!({"unexpected": []}),
            stderr_lines: 1,
            ..scene("engine_answer_without_hits")
        },
        Scene {
            message: json!("wiki-2121 이 바뀌었나요 확인해 주세요"),
            door: Door::Unset,
            searches: 0,
            stderr_lines: 1,
            ..scene("door_not_named")
        },
    ]
}

#[derive(Clone, Default)]
struct Engine {
    script: Arc<Mutex<[(u16, String); 2]>>,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

async fn answer(State(engine): State<Engine>, uri: Uri, body: Bytes) -> (StatusCode, String) {
    let path = uri.path().to_owned();
    engine
        .seen
        .lock()
        .unwrap()
        .push((path.clone(), String::from_utf8_lossy(&body).into_owned()));
    let script = engine.script.lock().unwrap();
    let (status, text) = match path.as_str() {
        "/search" => script[0].clone(),
        "/handover" => script[1].clone(),
        _ => (404, "{}".to_owned()),
    };
    (StatusCode::from_u16(status).unwrap(), text)
}

struct Run {
    stdout: Vec<u8>,
    stderr: Vec<String>,
    code: i32,
    requests: Vec<(String, String)>,
    ledger: Option<String>,
}

fn python() -> String {
    std::env::var("HERMES_PARITY_PYTHON").unwrap_or_else(|_| {
        let venv = repo_root().join(".venv/bin/python");
        if venv.exists() {
            venv.to_string_lossy().into_owned()
        } else {
            "python3".to_owned()
        }
    })
}

/// The plugin imports its store lazily, on the first turn: a python without the `memory` extra
/// registers fine and then fails every scene with one opaque log line. Say so up front instead.
fn require_plugin_imports() {
    let py = python();
    let out = Command::new(&py)
        .args([
            "-I",
            "-c",
            "import langgraph.store.base, langchain_core.documents, langchain_core.retrievers",
        ])
        .output()
        .unwrap_or_else(|e| panic!("cannot start python {py:?}: {e}"));
    assert!(
        out.status.success(),
        "Python plugin could not import its dependencies with {py:?} — {}\n\
         install them with `uv sync --locked --extra memory` (the checkout's .venv is picked up \
         automatically) or point HERMES_PARITY_PYTHON at a python that has them",
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .last()
            .unwrap_or("no stderr")
    );
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .unwrap()
}

/// The lines that are ours, cut where the HTTP library's or the interpreter's own wording starts.
fn ours(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter(|l| l.starts_with("boring-memory:") || l.starts_with("[omb-recall]"))
        .map(|l| {
            if let Some(at) = l.find(" — ") {
                return l[..at].to_owned();
            }
            match l.find("failed:") {
                Some(at) => l[..at + "failed".len()].to_owned(),
                None => l.to_owned(),
            }
        })
        .collect()
}

fn run_side(
    s: &Scene,
    engine: &Engine,
    urls: (&str, &str),
    work: &Path,
    vault: &Path,
    python_side: bool,
) -> Run {
    let side = if python_side { "py" } else { "rs" };
    let home = work.join(format!("{}-{side}", s.name));
    std::fs::create_dir_all(&home).unwrap();
    let ledger = home.join("injections.jsonl");
    if let Some(text) = seed_text(&s.ledger_seed) {
        std::fs::write(&ledger, text).unwrap();
    }
    let mut cmd = if python_side {
        let mut c = Command::new(python());
        c.args(["-I", "-c", PLUGIN_SNIPPET]);
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.args(["hook", "hermes-memory"]);
        c
    };
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("BORING_HOME", repo_root())
        .env("BORING_VAULT_DIR", vault)
        .env("BORING_INJECTION_LEDGER", &ledger)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.envs(s.env.iter().copied());
    match s.door {
        Door::Live => cmd.env("BORING_DOOR_URL", urls.0),
        Door::Dead => cmd.env("BORING_DOOR_URL", urls.1),
        Door::Unset => &mut cmd,
    };
    engine.seen.lock().unwrap().clear();
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start {side} for {}: {e}", s.name));
    let stdin = json!({
        "hook_event_name": "pre_llm_call",
        "tool_name": null,
        "tool_input": null,
        "session_id": s.session,
        "cwd": home.to_string_lossy(),
        "profile": "default",
        "extra": {
            "user_message": s.message,
            "platform": s.platform,
            "conversation_history": [],
            "model": "gemma4:12b",
        },
    });
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.to_string().as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let requests = engine
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(path, body)| {
            if path == "/handover" {
                // The clock differs between two runs by construction.
                let mut v: Value = serde_json::from_str(body).unwrap();
                v["observed_at"] = json!("<clock>");
                (path.clone(), v.to_string())
            } else {
                (path.clone(), body.clone())
            }
        })
        .collect();
    Run {
        stdout: out.stdout,
        stderr: ours(&String::from_utf8_lossy(&out.stderr)),
        code: out.status.code().unwrap_or(-1),
        requests,
        ledger: std::fs::read_to_string(&ledger).ok(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_hook_hands_hermes_the_context_the_plugin_did() {
    let engine = Engine::default();
    let app = Router::new().fallback(answer).with_state(engine.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    // A port nothing listens on: bind, note, drop.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };

    require_plugin_imports();
    let work = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    let mut matched = 0;
    for s in scenes() {
        let vault = work.path().join(format!("{}-vault", s.name));
        std::fs::create_dir_all(vault.join("wiki")).unwrap();
        for (id, text) in &s.notes {
            std::fs::write(vault.join("wiki").join(format!("{id}.md")), text).unwrap();
        }
        *engine.script.lock().unwrap() = [
            (s.search_status, s.search.to_string()),
            (s.handover_status, "{}".to_owned()),
        ];
        let (py, rs) = {
            let (s, engine, live, dead, w, v) = (
                s.clone(),
                engine.clone(),
                live.clone(),
                dead.clone(),
                work.path().to_owned(),
                vault.clone(),
            );
            tokio::task::spawn_blocking(move || {
                let py = run_side(&s, &engine, (&live, &dead), &w, &v, true);
                let rs = run_side(&s, &engine, (&live, &dead), &w, &v, false);
                (py, rs)
            })
            .await
            .unwrap()
        };

        let mut diffs = Vec::new();
        if py.code != 0 {
            diffs.push(format!("the plugin snippet exited {}", py.code));
        }
        if rs.code != 0 {
            diffs.push(format!("the subcommand exited {}", rs.code));
        }
        if py.stdout != rs.stdout {
            diffs.push(format!(
                "stdout\n  py: {}\n  rs: {}",
                String::from_utf8_lossy(&py.stdout),
                String::from_utf8_lossy(&rs.stdout)
            ));
        }
        if py.requests != rs.requests {
            diffs.push(format!(
                "requests\n  py: {:?}\n  rs: {:?}",
                py.requests, rs.requests
            ));
        }
        let seed = seed_text(&s.ledger_seed);
        if py.ledger != seed || rs.ledger != seed {
            diffs.push(format!(
                "ledger is read-only\n  seed: {seed:?}\n  py: {:?}\n  rs: {:?}",
                py.ledger, rs.ledger
            ));
        }
        if py.stderr != rs.stderr {
            diffs.push(format!(
                "stderr\n  py: {:?}\n  rs: {:?}",
                py.stderr, rs.stderr
            ));
        }

        // The scene must have exercised what it names.
        let text = String::from_utf8_lossy(&py.stdout).into_owned();
        let context = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["context"].as_str().map(str::to_owned));
        if s.has.is_empty() != context.is_none() {
            diffs.push(format!(
                "expected context: {:?}, plugin made {context:?}",
                s.has
            ));
        }
        for needle in &s.has {
            if !context.as_deref().unwrap_or("").contains(needle) {
                diffs.push(format!(
                    "the plugin's context lacks {needle:?}: {context:?}"
                ));
            }
        }
        let count = |path: &str| py.requests.iter().filter(|(p, _)| p == path).count();
        if count("/search") != s.searches || count("/handover") != s.handovers {
            diffs.push(format!(
                "plugin made {} /search and {} /handover, scene expects {} and {}",
                count("/search"),
                count("/handover"),
                s.searches,
                s.handovers
            ));
        }
        if py.stderr.len() != s.stderr_lines {
            diffs.push(format!(
                "plugin stderr {:?}, scene expects {} line(s)",
                py.stderr, s.stderr_lines
            ));
        }

        if diffs.is_empty() {
            matched += 1;
            println!(
                "PASS {:36} ({} bytes stdout, {} requests, {} stderr)",
                s.name,
                rs.stdout.len(),
                rs.requests.len(),
                rs.stderr.len()
            );
        } else {
            failures.push(format!("FAIL {}\n{}", s.name, diffs.join("\n")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("PASS hermes-memory parity: {matched} scenes");
}
