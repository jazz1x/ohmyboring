//! `drudge::distill` against `src/ohmyboring/distill/` and `adapters/llm.py` — the real Python on
//! one side, this crate on the other, the same fake servers in between.
//!
//! The model scenes (this file's first half) run `llm.call_llm` and `model::Model::call_llm` over the
//! same scripted replies and compare what each asked of the model (path, the fields we choose:
//! model, system and messages, format, temperature, max_tokens, effort — the wire around them is
//! the SDK's and urllib's), what each returned and what each counted. A scene whose replies Python
//! cannot read compares the exception's name with the crash text.
//!
//! Python is `$DISTILL_PARITY_PYTHON`, else the checkout's `.venv/bin/python`, else `python3`. A
//! python that cannot import `anthropic` is a red test naming the module, never a skip. Both sides
//! are pointed at fakes on 127.0.0.1 with a random port; no model, door or engine of this machine
//! is touched.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::format_collect
)]

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use drudge::distill::model::{Model, Settings, Usage};
use drudge::hook::{Env, Outcome};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[path = "distill_parity/flow_scenes.rs"]
mod flow_scenes;
#[path = "distill_parity/head_forms.rs"]
mod head_forms;
#[path = "distill_parity/one_scenes.rs"]
mod one_scenes;
#[path = "distill_parity/pure_scenes.rs"]
mod pure_scenes;

#[test]
fn distill_one_reads_the_budget_first_and_refuses_what_is_not_an_item() {
    one_scenes::one_scenes();
}

#[test]
fn flow_scenes_match_the_python_worker() {
    flow_scenes::compare_all();
}

#[test]
fn a_run_that_spent_tokens_always_leaves_a_row_that_counts() {
    flow_scenes::leak_scenes();
}

#[test]
fn a_section_limit_int_cannot_read_stops_the_run_before_it_starts() {
    flow_scenes::section_min_invalid_scene();
}

#[test]
fn a_reply_with_no_usage_fails_the_run_in_both() {
    flow_scenes::no_usage_scene();
}

#[test]
fn pure_scenes_match_the_python_modules() {
    pure_scenes::compare_all();
}

/// Where the real door, engine and Ollama live; no fake may sit on one of these.
const REAL_PORTS: [u16; 3] = [7700, 7710, 11434];
/// The discard port: nothing listens there, so a connection to it is refused.
const NO_ONE: &str = "http://127.0.0.1:9";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/distill_parity")
}

fn python() -> String {
    if let Ok(p) = std::env::var("DISTILL_PARITY_PYTHON") {
        return p;
    }
    let venv = root().join(".venv/bin/python");
    if venv.exists() {
        return venv.to_string_lossy().into_owned();
    }
    "python3".to_owned()
}

/// Checked once: a missing dependency is one clear failure, not a hundred diffs.
fn python_ready() {
    static CHECKED: OnceLock<()> = OnceLock::new();
    CHECKED.get_or_init(|| {
        let out = Command::new(python())
            .args([
                "-c",
                "import anthropic, httpx, langgraph, ohmyboring.distill.run",
            ])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("PYTHONPATH", root().join("src"))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .unwrap_or_else(|e| panic!("cannot start python ({}): {e}", python()));
        assert!(
            out.status.success(),
            "python ({}) cannot import what distill needs: {}",
            python(),
            String::from_utf8_lossy(&out.stderr)
        );
    });
}

// ───────────────────────── a fake HTTP server on its own thread ─────────────────────────

/// What a fake saw: the parts of a request a scene compares.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    method: String,
    path: String,
    query: String,
    content_type: String,
    authorization: String,
    api_key: String,
    anthropic_version: String,
    body: Value,
    /// The body's bytes: the door's request is compared key order and all.
    raw: String,
}

#[derive(Clone)]
struct Answer {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

fn ok(body: &Value) -> Answer {
    status(200, body)
}

fn status(code: u16, body: &Value) -> Answer {
    Answer {
        status: code,
        headers: vec![("content-type", "application/json".to_owned())],
        body: body.to_string(),
    }
}

fn raw(code: u16, body: &str) -> Answer {
    Answer {
        status: code,
        headers: vec![("content-type", "application/json".to_owned())],
        body: body.to_owned(),
    }
}

impl Answer {
    fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_owned()));
        self
    }
}

struct Inner {
    script: Vec<Answer>,
    /// What a GET is answered with, when it is not the script's turn (the engine's event read).
    gets: Vec<Answer>,
    seen: Mutex<Vec<Seen>>,
    turn: AtomicUsize,
    get_turn: AtomicUsize,
}

async fn serve_one(
    State(inner): State<Arc<Inner>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    inner.seen.lock().unwrap().push(Seen {
        method: method.to_string(),
        path: uri.path().to_owned(),
        query: uri.query().unwrap_or_default().to_owned(),
        content_type: header("content-type"),
        authorization: header("authorization"),
        api_key: header("x-api-key"),
        anthropic_version: header("anthropic-version"),
        body: serde_json::from_slice(&body)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned())),
        raw: String::from_utf8_lossy(&body).into_owned(),
    });
    let (script, counter) = if method == Method::GET && !inner.gets.is_empty() {
        (&inner.gets, &inner.get_turn)
    } else {
        (&inner.script, &inner.turn)
    };
    let turn = counter.fetch_add(1, Ordering::SeqCst);
    // The script's last answer repeats, so a scene that expects more calls than it scripted sees
    // the same answer again, never a hang.
    let Some(answer) = script.get(turn).or_else(|| script.last()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut response =
        axum::response::Response::builder().status(StatusCode::from_u16(answer.status).unwrap());
    for (name, value) in &answer.headers {
        response = response.header(*name, value);
    }
    response
        .body(axum::body::Body::from(answer.body.clone()))
        .unwrap()
}

struct Fake {
    addr: SocketAddr,
    inner: Arc<Inner>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Fake {
    fn start(script: Vec<Answer>) -> Self {
        Self::start_with_gets(script, Vec::new())
    }

    fn start_with_gets(script: Vec<Answer>, gets: Vec<Answer>) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(!REAL_PORTS.contains(&addr.port()));
        let inner = Arc::new(Inner {
            script,
            gets,
            seen: Mutex::new(Vec::new()),
            turn: AtomicUsize::new(0),
            get_turn: AtomicUsize::new(0),
        });
        let app = Router::new().fallback(serve_one).with_state(inner.clone());
        let (stop, rx) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = rx.await;
                    })
                    .await
                    .unwrap();
            });
        });
        Self {
            addr,
            inner,
            stop: Some(stop),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn seen(&self) -> Vec<Seen> {
        self.inner.seen.lock().unwrap().clone()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

// ───────────────────────── the model scenes ─────────────────────────

/// A message the way each provider returns it.
fn chat(content: &str) -> Value {
    json!({"choices": [{"message": {"role": "assistant", "content": content}}]})
}

fn message(text: &str, input: u64, output: u64) -> Value {
    json!({
        "id": "msg_x", "type": "message", "role": "assistant", "model": "test-model",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn", "stop_sequence": null,
        "usage": {"input_tokens": input, "output_tokens": output},
    })
}

fn stopped(reason: &str, input: u64, output: u64) -> Value {
    let mut m = message("{\"title\": \"cut\"}", input, output);
    m["stop_reason"] = json!(reason);
    m
}

struct ModelScene {
    name: &'static str,
    provider: &'static str,
    key: &'static str,
    script: Vec<Answer>,
    prompts: Vec<&'static str>,
    /// `Some` points both sides at a port nobody listens on.
    dead: bool,
    /// The scene expects Python to raise this and Rust to crash with this prefix.
    crash: Option<&'static str>,
}

fn scene(name: &'static str, provider: &'static str, script: Vec<Answer>) -> ModelScene {
    ModelScene {
        name,
        provider,
        key: "",
        script,
        prompts: vec!["prompt one"],
        dead: false,
        crash: None,
    }
}

fn model_scenes() -> Vec<ModelScene> {
    let local = |name, script| scene(name, "", script);
    // Python's SDK (2.8.0) builds the illegal header `Bearer ` from an empty key and sends nothing,
    // so every anthropic scene carries a key.
    let claude = |name, script| {
        let mut s = scene(name, "anthropic", script);
        s.key = "sk-test-claude";
        s
    };
    let retry_fast = |a: Answer| a.header("retry-after-ms", "5");
    vec![
        local(
            "local-plain-object",
            vec![ok(&chat("{\"title\": \"t\", \"body\": \"b\"}"))],
        ),
        local(
            "local-fenced-object",
            vec![ok(&chat("```json\n{\"title\": \"t\"}\n```"))],
        ),
        local(
            "local-trailing-prose",
            vec![ok(&chat("{\"a\": 1} and then some words"))],
        ),
        local(
            "local-leading-prose",
            vec![ok(&chat("Here you go: {\"a\": [1, 2]}"))],
        ),
        local(
            "local-fence-without-newline",
            vec![ok(&chat("```{\"a\": 3}```"))],
        ),
        local("local-no-object", vec![ok(&chat("I cannot do that"))]),
        local("local-broken-object", vec![ok(&chat("{\"title\": "))]),
        local("local-skip-answer", vec![ok(&chat("{\"skip\": true}"))]),
        local(
            "local-korean-text",
            vec![ok(&chat(
                "{\"title\": \"한글 제목\", \"body\": \"본문\\n둘째 줄\"}",
            ))],
        ),
        local(
            "local-http-500",
            vec![status(500, &json!({"error": "boom"}))],
        ),
        local(
            "local-http-429",
            vec![status(429, &json!({"error": "slow"}))],
        ),
        local("local-shape-without-choices", vec![ok(&json!({"nope": 1}))]),
        local("local-empty-choices", vec![ok(&json!({"choices": []}))]),
        local("local-null-content", vec![ok(&chat_null())]),
        local("local-non-json-reply", vec![raw(200, "<html>proxy</html>")]),
        {
            let mut s = local("local-key-sent-as-bearer", vec![ok(&chat("{\"a\": 1}"))]);
            s.key = "k-local-123";
            s
        },
        {
            let mut s = local(
                "local-two-prompts-no-usage",
                vec![ok(&chat("{\"a\": 1}")), ok(&chat("{\"b\": 2}"))],
            );
            s.prompts = vec!["first", "second"];
            s
        },
        {
            let mut s = local("local-connection-refused", vec![]);
            s.dead = true;
            s
        },
        {
            let mut s = local(
                "local-content-not-a-string",
                vec![ok(&json!({"choices": [{"message": {"content": 5}}]}))],
            );
            s.crash = Some("AttributeError");
            s
        },
        scene("unknown-provider", "gpt", vec![ok(&chat("{\"a\": 1}"))]),
        {
            let mut s = claude(
                "claude-ok-counts-tokens",
                vec![ok(&message("{\"title\": \"t\", \"body\": \"b\"}", 120, 45))],
            );
            s.key = "sk-test-claude";
            s
        },
        claude(
            "claude-fenced-object",
            vec![ok(&message("```json\n{\"a\": 1}\n```", 5, 6))],
        ),
        claude("claude-no-object", vec![ok(&message("no json here", 7, 8))]),
        claude(
            "claude-refusal-still-counts",
            vec![ok(&stopped("refusal", 30, 2))],
        ),
        claude(
            "claude-max-tokens-still-counts",
            vec![ok(&stopped("max_tokens", 40, 16000))],
        ),
        claude(
            "claude-thinking-block-first",
            vec![ok(&json!({
                "content": [
                    {"type": "thinking", "thinking": "hm", "signature": "s"},
                    {"type": "text", "text": "{\"a\": 9}"},
                ],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 3, "output_tokens": 4},
            }))],
        ),
        claude(
            "claude-no-text-block",
            vec![ok(&json!({
                "content": [{"type": "tool_use", "id": "t", "name": "n", "input": {}}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 3, "output_tokens": 4},
            }))],
        ),
        claude(
            "claude-400-is-not-retried",
            vec![status(400, &json!({"error": {"message": "bad"}}))],
        ),
        claude(
            "claude-401-is-not-retried",
            vec![status(401, &json!({"error": {"message": "key"}}))],
        ),
        {
            // no key at all: the SDK cannot build its header, reports a connection error and
            // sends nothing — both sides compare the (empty) request list too
            let mut s = claude("claude-empty-key-sends-nothing", vec![ok(&json!({}))]);
            s.key = "";
            s
        },
        // keys of blanks, or ending in one, make a header value the SDK's HTTP layer refuses
        {
            let mut s = claude("claude-blank-key-sends-nothing", vec![ok(&json!({}))]);
            s.key = "   ";
            s
        },
        {
            let mut s = claude("claude-tab-key-sends-nothing", vec![ok(&json!({}))]);
            s.key = "\t";
            s
        },
        {
            let mut s = claude(
                "claude-key-ending-in-blank-sends-nothing",
                vec![ok(&json!({}))],
            );
            s.key = "sk-test ";
            s
        },
        {
            let mut s = claude(
                "claude-key-with-newline-sends-nothing",
                vec![ok(&json!({}))],
            );
            s.key = "sk-\ntest";
            s
        },
        claude(
            "claude-404-is-not-retried",
            vec![status(404, &json!({"error": {"message": "model"}}))],
        ),
        claude(
            "claude-429-then-ok",
            vec![
                retry_fast(status(429, &json!({"error": {"message": "slow"}}))),
                ok(&message("{\"a\": 1}", 11, 12)),
            ],
        ),
        claude(
            "claude-429-forever",
            vec![retry_fast(status(
                429,
                &json!({"error": {"message": "slow"}}),
            ))],
        ),
        claude(
            "claude-500-500-ok",
            vec![
                retry_fast(status(500, &json!({"error": "a"}))),
                retry_fast(status(500, &json!({"error": "b"}))),
                ok(&message("{\"a\": 2}", 1, 1)),
            ],
        ),
        claude(
            "claude-529-overloaded-retries-then-gives-up",
            vec![retry_fast(status(
                529,
                &json!({"error": {"type": "overloaded_error"}}),
            ))],
        ),
        claude(
            "claude-408-then-ok",
            vec![
                retry_fast(status(408, &json!({}))),
                ok(&message("{\"a\": 3}", 1, 2)),
            ],
        ),
        claude(
            "claude-409-then-ok",
            vec![
                retry_fast(status(409, &json!({}))),
                ok(&message("{\"a\": 4}", 2, 3)),
            ],
        ),
        claude(
            "claude-should-retry-false-stops-a-500",
            vec![status(500, &json!({"e": 1})).header("x-should-retry", "false")],
        ),
        claude(
            "claude-should-retry-true-retries-a-400",
            vec![
                retry_fast(status(400, &json!({"e": 1})).header("x-should-retry", "true")),
                ok(&message("{\"a\": 5}", 1, 1)),
            ],
        ),
        claude(
            "claude-retry-after-seconds-header",
            vec![
                status(429, &json!({})).header("retry-after", "0.01"),
                ok(&message("{\"a\": 6}", 1, 1)),
            ],
        ),
        {
            let mut s = claude(
                "claude-usage-adds-up-over-three-calls",
                vec![
                    ok(&message("{\"a\": 1}", 10, 1)),
                    ok(&message("not json", 20, 2)),
                    ok(&stopped("refusal", 30, 3)),
                ],
            );
            s.prompts = vec!["a", "b", "c"];
            s
        },
        {
            let mut s = claude("claude-connection-refused", vec![]);
            s.dead = true;
            s
        },
        {
            let mut s = claude(
                "claude-200-with-a-non-json-body",
                vec![raw(200, "plain words")],
            );
            s.crash = Some("JSONDecodeError");
            s
        },
    ]
}

fn chat_null() -> Value {
    json!({"choices": [{"message": {"role": "assistant", "content": null}}]})
}

fn env_pairs(scene: &ModelScene, base_url: &str, home: &Path) -> Vec<(String, String)> {
    let mut pairs = vec![
        ("HOME".to_owned(), home.to_string_lossy().into_owned()),
        (
            "BORING_CONFIG".to_owned(),
            home.join("boring.json").to_string_lossy().into_owned(),
        ),
        ("BORING_DISTILL_BASE_URL".to_owned(), base_url.to_owned()),
        ("BORING_DISTILL_MODEL".to_owned(), "test-model".to_owned()),
    ];
    if !scene.provider.is_empty() {
        pairs.push((
            "BORING_DISTILL_PROVIDER".to_owned(),
            scene.provider.to_owned(),
        ));
    }
    if !scene.key.is_empty() {
        pairs.push(("BORING_DISTILL_API_KEY".to_owned(), scene.key.to_owned()));
    }
    pairs
}

#[derive(Debug, PartialEq)]
struct Done {
    answers: Vec<Value>,
    usage: [u64; 3],
    crash: Option<String>,
}

fn run_python_model(scene: &ModelScene, base_url: &str, work: &Path) -> Done {
    let prompts = work.join("prompts.json");
    std::fs::write(&prompts, json!(scene.prompts).to_string()).unwrap();
    std::fs::write(work.join("boring.json"), "{}").unwrap();
    let mut cmd = Command::new(python());
    cmd.arg(fixtures().join("call_llm.py"))
        .arg(&prompts)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("PYTHONPATH", root().join("src"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .current_dir(work)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env_pairs(scene, base_url, work) {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}: python failed: {}",
        scene.name,
        String::from_utf8_lossy(&out.stderr)
    );
    let line: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{}: python said {e}: {}",
            scene.name,
            String::from_utf8_lossy(&out.stdout)
        )
    });
    let n = |k: &str| line["usage"][k].as_u64().unwrap();
    Done {
        answers: line["answers"].as_array().unwrap().clone(),
        usage: [
            n("llm_calls"),
            n("llm_input_tokens"),
            n("llm_output_tokens"),
        ],
        crash: line["crash"].as_str().map(str::to_owned),
    }
}

fn run_rust_model(scene: &ModelScene, base_url: &str, work: &Path) -> Done {
    std::fs::write(work.join("boring.json"), "{}").unwrap();
    let pairs = env_pairs(scene, base_url, work);
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let env = Env::from_pairs(&refs);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut model = Model::new(Settings::from_env(&env));
        let mut out = Outcome::default();
        let mut answers = Vec::new();
        let mut crash = None;
        for prompt in &scene.prompts {
            match model.call_llm(prompt, &mut out).await {
                Ok(v) => answers.push(v.unwrap_or(Value::Null)),
                Err(e) => {
                    crash = Some(e.0.split(':').next().unwrap_or_default().to_owned());
                    break;
                }
            }
        }
        assert!(
            !out.stderr.contains(scene.key) || scene.key.is_empty(),
            "{}: the key reached stderr",
            scene.name
        );
        let Usage {
            calls,
            input_tokens,
            output_tokens,
        } = model.usage();
        Done {
            answers,
            usage: [calls, input_tokens, output_tokens],
            crash,
        }
    })
}

#[test]
fn model_scenes_match_the_python_adapter() {
    python_ready();
    let scenes = model_scenes();
    let mut equal = 0usize;
    for scene in &scenes {
        let tmp = tempfile::tempdir().unwrap();
        let (py_work, rs_work) = (tmp.path().join("py"), tmp.path().join("rs"));
        std::fs::create_dir_all(&py_work).unwrap();
        std::fs::create_dir_all(&rs_work).unwrap();
        let (py_fake, rs_fake) = (
            Fake::start(scene.script.clone()),
            Fake::start(scene.script.clone()),
        );
        let suffix = if scene.provider.is_empty() { "/v1" } else { "" };
        let url = |fake: &Fake| {
            if scene.dead {
                NO_ONE.to_owned()
            } else {
                format!("{}{suffix}", fake.url())
            }
        };
        let py = run_python_model(scene, &url(&py_fake), &py_work);
        let rs = run_rust_model(scene, &url(&rs_fake), &rs_work);
        let (py_seen, rs_seen) = (py_fake.seen(), rs_fake.seen());
        assert_eq!(
            py_seen.len(),
            rs_seen.len(),
            "{}: how many requests",
            scene.name
        );
        for (a, b) in py_seen.iter().zip(&rs_seen) {
            assert_eq!(a.method, b.method, "{}", scene.name);
            assert_eq!(a.path, b.path, "{}", scene.name);
            assert_eq!(a.content_type, b.content_type, "{}", scene.name);
            assert_eq!(a.body, b.body, "{}: what the model was asked", scene.name);
            if scene.provider == "anthropic" {
                // the model writes its answer in the schema's key order
                assert_eq!(a.raw, b.raw, "{}: key order", scene.name);
                // the lock file's SDK (2.8.0) carries the key as a Bearer header; the live one
                // (0.125.0) sends `x-api-key`, which is what Rust sends
                assert!(
                    a.api_key.contains(scene.key) && a.authorization.contains(scene.key)
                        || a.api_key == scene.key
                        || a.authorization == format!("Bearer {}", scene.key),
                    "{}: python sent the key",
                    scene.name
                );
                assert_eq!(b.api_key, scene.key, "{}", scene.name);
                assert_eq!(b.anthropic_version, "2023-06-01", "{}", scene.name);
            } else {
                assert_eq!(a.authorization, b.authorization, "{}", scene.name);
            }
        }
        match scene.crash {
            Some(name) => {
                assert_eq!(py.crash.as_deref(), Some(name), "{}: python", scene.name);
                assert_eq!(rs.crash.as_deref(), Some(name), "{}: rust", scene.name);
            }
            None => assert_eq!(py, rs, "{}: what came back and what it counted", scene.name),
        }
        equal += 1;
    }
    assert_eq!(equal, scenes.len());
    eprintln!("model scenes: {equal} of {} equal", scenes.len());
}

#[test]
fn the_anthropic_path_sends_the_fields_it_was_tuned_with() {
    let fake = Fake::start(vec![ok(&message("{\"a\": 1}", 1, 1))]);
    let env = Env::from_pairs(&[
        ("BORING_DISTILL_PROVIDER", "anthropic"),
        ("BORING_DISTILL_BASE_URL", &fake.url()),
        ("BORING_DISTILL_MODEL", "claude-test"),
        ("BORING_DISTILL_API_KEY", "sk-test"),
        ("ANTHROPIC_BASE_URL", "http://127.0.0.1:9"),
        ("ANTHROPIC_API_KEY", "sk-other"),
    ]);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut model = Model::new(Settings::from_env(&env));
        let got = model
            .call_llm("hello", &mut Outcome::default())
            .await
            .unwrap();
        assert_eq!(got, Some(json!({"a": 1})));
    });
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/messages");
    assert_eq!(seen[0].api_key, "sk-test");
    let body = &seen[0].body;
    assert_eq!(body["max_tokens"], 16000);
    assert_eq!(body["output_config"]["effort"], "low");
    assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    assert!(body.get("temperature").is_none());
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": "hello"}])
    );
}
