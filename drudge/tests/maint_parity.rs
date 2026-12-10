//! The two Python steps of the nightly maintenance against `drudge`, same input, same answer.
//!
//! G2, the folder-name split report: `scripts/data-steward.py --json | python -c <summary>` (the
//! pipeline `schedule-maintenance.sh` ran) against `drudge steward --folder-splits`. Each case
//! builds a vault and real git checkouts in a temp world; stdout bytes and the exit code must match.
//!
//! G4, the recall label pass: `scripts/label-recall.py --judge` against `drudge label-judge`, both
//! pointed at a fake door and a fake LLM started here on ephemeral ports. Compared: stdout bytes,
//! exit code, every request the door received (method, path and query, body bytes, whether a
//! content-type rode along) and every request the LLM received (path, authorization, body bytes).
//! stderr is compared by its line prefixes: the tail of a transport error names the HTTP
//! library's own wording.
//!
//! Python is `$MAINT_PARITY_PYTHON` or `python3`. A python that cannot start is a red test, not a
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
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// Copied from the rollback branch of `scripts/schedule-maintenance.sh`.
const SUMMARY: &str = r#"import json, sys; s = json.load(sys.stdin)["folder_slug_splits"]; print("-" if s is None else ", ".join("%s(%d)→%s" % (x["project"], x["notes"], "/".join(x["repos"])) for x in s))"#;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn python() -> String {
    std::env::var("MAINT_PARITY_PYTHON").unwrap_or_else(|_| "python3".to_owned())
}

struct Out {
    stdout: Vec<u8>,
    stderr: String,
    code: i32,
}

fn collect(out: std::process::Output) -> Out {
    Out {
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        code: out.status.code().unwrap_or(-1),
    }
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .arg("-C")
        .arg(dir)
        .args(["-c", "commit.gpgsign=false", "-c", "user.name=t", "-c"])
        .arg("user.email=t@t")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?} failed in {}", dir.display());
}

// ───────────────────────── G2: folder-name splits ─────────────────────────

fn g2_cases() -> Vec<Value> {
    let wt = |path: &str, of: &str| json!({"path": path, "worktree_of": of});
    let repo = |path: &str, remote: &str| json!({"path": path, "remote": remote});
    vec![
        json!({"name": "roots-unset", "projects": ["alpha"],
            "repos": [repo("co/alpha-dir", "git@h:org/alpha.git")]}),
        json!({"name": "no-split", "projects": ["alpha", "beta"], "config_roots": ["$W/co"],
            "repos": [repo("co/alpha", "git@h:org/alpha.git"), repo("co/beta", "https://h/org/beta")]}),
        json!({"name": "one-split-counted", "projects": ["alpha-dir", "alpha-dir", "other"],
            "config_roots": ["$W/co"], "repos": [repo("co/alpha-dir", "git@h:org/alpha.git")]}),
        json!({"name": "folder-fronts-two-repos", "projects": ["re-work", "re-work", "re-work"],
            "config_roots": ["$W/co", "$W/co2"],
            "repos": [repo("co/re-work", "git@h:org/scenario-compiler.git"),
                      repo("co2/re-work", "git@h:org/boro-vigil.git")]}),
        json!({"name": "worktree-dot-git-file", "projects": ["wt-folder", "wt-folder", "main-dir"],
            "config_roots": ["$W/co"],
            "repos": [repo("co/main-dir", "git@h:org/real-name.git"), wt("co/wt-folder", "co/main-dir")]}),
        json!({"name": "no-origin", "projects": ["noremote"], "config_roots": ["$W/co"],
            "repos": [{"path": "co/noremote"}]}),
        json!({"name": "depth-3-found-depth-4-not", "projects": ["deep3", "deep4"],
            "config_roots": ["$W/co"],
            "repos": [repo("co/a/b/deep3", "git@h:org/x3.git"), repo("co/a/b/c/deep4", "git@h:org/x4.git")]}),
        json!({"name": "dot-git-suffix-ssh-and-https", "projects": ["ssh-dir", "https-dir", "plain-dir"],
            "config_roots": ["$W/co"],
            "repos": [repo("co/ssh-dir", "git@h:org/foo.git"), repo("co/https-dir", "https://h/org/bar.git"),
                      repo("co/plain-dir", "ssh://git@h:2222/org/baz")]}),
        json!({"name": "repo-rule-canonical-name", "projects": ["tools", "acme-tool"],
            "config_roots": ["$W/co"],
            "rules": [{"match": "acme", "origin": "company", "name": "acme-tool"}],
            "repos": [repo("co/tools", "git@h:acme/zzz.git"), repo("co/acme-tool", "git@h:acme/internal.git")]}),
        json!({"name": "split-without-notes", "projects": ["unrelated"], "config_roots": ["$W/co"],
            "repos": [repo("co/ghost-dir", "git@h:org/ghost.git")]}),
        json!({"name": "flag-overrides-config-and-colon-splits", "projects": ["d1", "d2", "d3"],
            "config_roots": ["$W/never"], "flag": "$W/co:$W/co2",
            "repos": [repo("co/d1", "git@h:org/r1.git"), repo("co2/d2", "git@h:org/r2.git"),
                      repo("never/d3", "git@h:org/r3.git")]}),
        json!({"name": "tilde-root-and-missing-root", "projects": ["t-dir"],
            "config_roots": ["~/co", "$W/not-there"], "repos": [repo("co/t-dir", "git@h:org/t.git")]}),
        json!({"name": "korean-projects-sorted-by-codepoint", "projects": ["프로젝트", "가나다", "프로젝트", "zeta"],
            "config_roots": ["$W/co"],
            "repos": [repo("co/프로젝트", "git@h:org/proj.git"), repo("co/가나다", "git@h:org/ganada.git"),
                      repo("co/zeta", "git@h:org/z.git")]}),
        json!({"name": "seed-note-and-bad-frontmatter-skipped", "projects": ["real"],
            "config_roots": ["$W/co"],
            "seed_project": "seed-dir",
            "extra_notes": ["---\nproject: [unclosed\n---\nbody\n", "no frontmatter at all\n"],
            "repos": [repo("co/seed-dir", "git@h:org/s.git"), repo("co/real", "git@h:org/r.git")]}),
        // Python reads `fm.get("project") or ""` and never looks at tags here: these notes are
        // skipped by neither side, and the line still comes out.
        json!({"name": "tags-a-string-is-fine", "projects": ["alpha-dir"],
            "config_roots": ["$W/co"],
            "extra_notes": ["---\nid: x\nproject: alpha-dir\ntags: oops\n---\nbody\n"],
            "repos": [repo("co/alpha-dir", "git@h:org/alpha.git")]}),
        json!({"name": "project-false-is-no-project", "projects": ["alpha-dir"],
            "config_roots": ["$W/co"],
            "extra_notes": ["---\nid: x\nproject: false\n---\nbody\n",
                            "---\nid: y\nproject: 0\n---\nbody\n",
                            "---\nid: z\nproject: []\n---\nbody\n"],
            "repos": [repo("co/alpha-dir", "git@h:org/alpha.git")]}),
        // A truthy non-string project crashes Python's report, so the nightly line is "?" there;
        // the engine must fail the same way.
        json!({"name": "project-123-fails-on-both-sides", "projects": ["alpha-dir"],
            "config_roots": ["$W/co"],
            "extra_notes": ["---\nid: x\nproject: 123\n---\nbody\n"],
            "repos": [repo("co/alpha-dir", "git@h:org/alpha.git")]}),
        json!({"name": "root-config-not-a-list", "projects": ["alpha"], "config_roots_raw": "oops",
            "repos": [repo("co/alpha-dir", "git@h:org/alpha.git")]}),
        json!({"name": "wiki-missing-fails", "projects": [], "no_wiki": true, "config_roots": ["$W/co"],
            "repos": []}),
    ]
}

fn build_g2_world(world: &Path, case: &Value) {
    let w = world.to_string_lossy().into_owned();
    let wiki = world.join("vault/wiki");
    if !case
        .get("no_wiki")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        std::fs::create_dir_all(&wiki).unwrap();
        for (i, project) in case["projects"].as_array().unwrap().iter().enumerate() {
            let n = i + 1;
            std::fs::write(
                wiki.join(format!("wiki-{n:04}.md")),
                format!(
                    "---\nid: wiki-{n:04}\nproject: {}\n---\nbody {n}\n",
                    project.as_str().unwrap()
                ),
            )
            .unwrap();
        }
        if let Some(seed) = case.get("seed_project").and_then(Value::as_str) {
            std::fs::write(
                wiki.join("wiki-0000.md"),
                format!("---\nid: wiki-0000\nproject: {seed}\n---\nseed\n"),
            )
            .unwrap();
        }
        for (i, text) in case
            .get("extra_notes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            std::fs::write(
                wiki.join(format!("wiki-9{i:03}.md")),
                text.as_str().unwrap(),
            )
            .unwrap();
        }
    }
    for repo in case["repos"].as_array().unwrap() {
        let path = world.join(repo["path"].as_str().unwrap());
        if let Some(of) = repo.get("worktree_of").and_then(Value::as_str) {
            let main = world.join(of);
            git(&main, &["commit", "--allow-empty", "-q", "-m", "x"]);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            git(
                &main,
                &["worktree", "add", "-q", path.to_str().unwrap(), "-b", "wt"],
            );
            continue;
        }
        std::fs::create_dir_all(&path).unwrap();
        git(&path, &["init", "-q"]);
        if let Some(remote) = repo.get("remote").and_then(Value::as_str) {
            git(&path, &["remote", "add", "origin", remote]);
        }
    }
    let mut config = json!({"schema_version": 2});
    if let Some(roots) = case.get("config_roots").and_then(Value::as_array) {
        config["checkout_roots"] = Value::Array(
            roots
                .iter()
                .map(|r| json!(r.as_str().unwrap().replace("$W", &w)))
                .collect(),
        );
    }
    if let Some(raw) = case.get("config_roots_raw") {
        config["checkout_roots"] = raw.clone();
    }
    if let Some(rules) = case.get("rules") {
        config["repos"] = rules.clone();
    }
    std::fs::write(world.join("boring.json"), config.to_string()).unwrap();
}

fn run_g2(world: &Path, case: &Value, python_side: bool) -> Out {
    let w = world.to_string_lossy().into_owned();
    let vault = world.join("vault");
    let flag = case
        .get("flag")
        .and_then(Value::as_str)
        .map(|f| f.replace("$W", &w));
    let mut cmd = if python_side {
        let mut c = Command::new("sh");
        c.args([
            "-c",
            "\"$PY\" \"$STEWARD\" --json --vault \"$VAULT\" $FLAGS | \"$PY\" -c \"$SUMMARY\"",
        ])
        .env_clear()
        .env("PY", python())
        .env("STEWARD", root().join("scripts/data-steward.py"))
        .env("VAULT", &vault)
        .env("SUMMARY", SUMMARY)
        .env(
            "FLAGS",
            flag.map(|f| format!("--checkout-roots {f}"))
                .unwrap_or_default(),
        )
        .env("PYTHONDONTWRITEBYTECODE", "1");
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.env_clear()
            .args(["steward", "--folder-splits", "--vault"])
            .arg(&vault);
        if let Some(f) = flag {
            c.args(["--checkout-roots", &f]);
        }
        c
    };
    let out = cmd
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", world)
        .env("BORING_CONFIG", world.join("boring.json"))
        .current_dir(world)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "cannot start the {} side: {e}",
                if python_side { "python" } else { "rust" }
            )
        });
    collect(out)
}

fn stderr_g2(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| l.starts_with("[warn] skipping"))
        .map(|l| {
            l.split("frontmatter parse error")
                .next()
                .unwrap()
                .to_owned()
        })
        .collect()
}

#[test]
fn folder_splits_answer_like_the_python_pipeline() {
    let work = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    let cases = g2_cases();
    for case in &cases {
        let name = case["name"].as_str().unwrap();
        let world = work.path().join(name);
        std::fs::create_dir_all(&world).unwrap();
        let world = world.canonicalize().unwrap();
        build_g2_world(&world, case);
        let py = run_g2(&world, case, true);
        let rs = run_g2(&world, case, false);
        let mut diffs = Vec::new();
        if py.stdout != rs.stdout {
            diffs.push(format!(
                "stdout\n  py: {:?}\n  rs: {:?}",
                String::from_utf8_lossy(&py.stdout),
                String::from_utf8_lossy(&rs.stdout)
            ));
        }
        if py.code != rs.code {
            diffs.push(format!("exit py={} rs={}", py.code, rs.code));
        }
        if stderr_g2(&py.stderr) != stderr_g2(&rs.stderr) {
            diffs.push(format!(
                "stderr\n  py: {:?}\n  rs: {:?}",
                py.stderr, rs.stderr
            ));
        }
        if diffs.is_empty() {
            println!(
                "PASS G2 {name:44} exit {} stdout {:?}",
                rs.code,
                String::from_utf8_lossy(&rs.stdout)
            );
        } else {
            failures.push(format!("FAIL G2 {name}\n{}", diffs.join("\n")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("PASS maint parity G2: {} folder-split cases", cases.len());
}

// ───────────────────────── G4: label judge ─────────────────────────

/// (method, path and query, body, had a content-type header)
type DoorSeen = (String, String, String, bool);
/// (path, authorization header, body)
type LlmSeen = (String, Option<String>, String);

#[derive(Clone, Default)]
struct DoorScript {
    query_log: Option<(u16, String)>,
    labels: Option<(u16, String)>,
    post: Option<(u16, String)>,
}

#[derive(Clone, Default)]
struct Door {
    script: Arc<Mutex<DoorScript>>,
    seen: Arc<Mutex<Vec<DoorSeen>>>,
}

async fn door_answer(
    State(door): State<Door>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, String) {
    let pq = uri
        .path_and_query()
        .map(ToString::to_string)
        .unwrap_or_default();
    door.seen.lock().unwrap().push((
        method.to_string(),
        pq,
        String::from_utf8_lossy(&body).into_owned(),
        headers.contains_key("content-type"),
    ));
    let script = door.script.lock().unwrap().clone();
    let (status, text) = match (method.as_str(), uri.path()) {
        ("GET", "/query-log") => script.query_log,
        ("GET", "/recall-labels") => script.labels,
        ("POST", "/recall-labels") => script.post,
        _ => Some((404, "{}".to_owned())),
    }
    .unwrap_or((200, "{}".to_owned()));
    (StatusCode::from_u16(status).unwrap(), text)
}

#[derive(Clone, Default)]
struct LlmScript {
    rules: Vec<Value>,
}

#[derive(Clone, Default)]
struct Llm {
    script: Arc<Mutex<LlmScript>>,
    seen: Arc<Mutex<Vec<LlmSeen>>>,
}

async fn llm_answer(
    State(llm): State<Llm>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, String) {
    let raw = String::from_utf8_lossy(&body).into_owned();
    let auth = headers
        .get("authorization")
        .map(|v| v.to_str().unwrap().to_owned());
    llm.seen
        .lock()
        .unwrap()
        .push((uri.path().to_owned(), auth, raw.clone()));
    let prompt = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v["messages"][1]["content"].as_str().map(str::to_owned))
        .unwrap_or_default();
    let script = llm.script.lock().unwrap().clone();
    let rule = script
        .rules
        .iter()
        .find(|r| prompt.contains(r["contains"].as_str().unwrap_or("")));
    let status = rule.and_then(|r| r["status"].as_u64()).unwrap_or(200);
    let text = match rule {
        Some(r) if r.get("raw").is_some() => r["raw"].as_str().unwrap().to_owned(),
        Some(r) if r.get("content").is_some() => {
            json!({"choices": [{"message": {"content": r["content"]}}]}).to_string()
        }
        _ => json!({"choices": [{"message": {"content": "{\"verdict\": \"relevant\", \"why\": \"fits\"}"}}]})
            .to_string(),
    };
    (
        StatusCode::from_u16(u16::try_from(status).unwrap()).unwrap(),
        text,
    )
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// A listener that reads the request and closes the socket without answering.
fn dropping_listener() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        use std::io::Read as _;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf);
        }
    });
    format!("http://{addr}")
}

fn entry(id: u64, query: &str, paths: &[&str]) -> Value {
    json!({"id": id, "endpoint": "search", "query": query, "hit_paths": paths,
           "hit_dists": paths.iter().map(|_| 0.5).collect::<Vec<_>>()})
}

fn long_body() -> String {
    "줄".repeat(1400)
}

fn g4_cases() -> Vec<Value> {
    let notes_ab = json!({
        "wiki-0001.md": "---\nid: wiki-0001\nproject: p\n---\nFirst note body about the door.\n",
        "wiki-0002.md": "---\nid: wiki-0002\nproject: p\n---\nSecond note body about labels.\n",
    });
    let two = vec![
        entry(
            12,
            "how does the door relay",
            &["/vault/wiki/wiki-0001.md", "/vault/wiki/wiki-0002.md"],
        ),
        entry(
            11,
            "what labels exist",
            &["/host/Users/x/vault/wiki/wiki-0002.md"],
        ),
    ];
    let base = |name: &str| {
        json!({"name": name, "args": ["--queries", "5", "--hits", "3"], "entries": two,
               "labels": [], "notes": notes_ab})
    };
    let with = |name: &str, patch: Value| {
        let mut c = base(name);
        for (k, v) in patch.as_object().unwrap() {
            c[k] = v.clone();
        }
        c
    };
    vec![
        with(
            "normal-three-verdicts",
            json!({"llm": [
            {"contains": "labels", "content": "{\"verdict\": \" Irrelevant \", \"why\": \"no\"}"},
            {"contains": "Second note", "content": "{\"verdict\": \"unsure\"}"}]}),
        ),
        with(
            "note-missing-skipped",
            json!({"notes": {
            "wiki-0001.md": "---\nid: wiki-0001\n---\nonly one\n"}}),
        ),
        with(
            "unparseable-verdicts-skipped",
            json!({"llm": [
            {"contains": "First note", "content": "not json at all"},
            {"contains": "Second note body about labels.\n", "content": "[\"relevant\"]"},
            {"contains": "labels", "content": "{\"verdict\": \"maybe\"}"}]}),
        ),
        with(
            "llm-500-skips-label",
            json!({"llm": [
            {"contains": "First note", "status": 500, "raw": "boom"}]}),
        ),
        with(
            "llm-body-is-not-json-or-lacks-choices",
            json!({"llm": [
            {"contains": "First note", "raw": "<html>"},
            {"contains": "Second note", "raw": "{\"choices\": []}"}]}),
        ),
        with("llm-drops-the-connection", json!({"llm_endpoint": "drop"})),
        with(
            "llm-refuses-the-connection",
            json!({"llm_endpoint": "dead"}),
        ),
        with(
            "door-query-log-500-exits-1",
            json!({"query_log": [500, "{}"]}),
        ),
        with(
            "door-query-log-not-json-exits-1",
            json!({"query_log": [200, "nope"]}),
        ),
        with(
            "door-recall-labels-get-400-exits-1",
            json!({"labels_get": [400, "{}"]}),
        ),
        with("door-dead-exits-1", json!({"door_endpoint": "dead"})),
        with(
            "recall-labels-post-400-exits-1",
            json!({"post": [400, "{}"]}),
        ),
        with(
            "recall-labels-post-not-json-exits-1",
            json!({"post": [200, "garbled"]}),
        ),
        with(
            "already-labelled-hit-skipped",
            json!({"labels": [
            {"query_log_id": 12, "hit_index": 0, "judge": "llm", "verdict": "relevant"},
            {"query_log_id": 12, "hit_index": 1, "judge": "human", "verdict": "relevant"}]}),
        ),
        with(
            "endpoint-and-empty-query-skipped",
            json!({"entries": [
            {"id": 30, "endpoint": "recall", "query": "wrong endpoint", "hit_paths": ["/v/wiki/wiki-0001.md"]},
            {"id": 29, "endpoint": "search", "query": "   ", "hit_paths": ["/v/wiki/wiki-0001.md"]},
            {"id": 28, "endpoint": "search", "hit_paths": ["/v/wiki/wiki-0001.md"]},
            {"id": 27, "endpoint": "search", "query": "no hits"},
            entry(26, "kept", &["/v/wiki/wiki-0002.md"])]}),
        ),
        with(
            "dry-run-stores-nothing",
            json!({"args": ["--queries", "5", "--hits", "3", "--dry-run"]}),
        ),
        with(
            "dry-run-skips-still-print",
            json!({"args": ["--queries", "5", "--hits", "3", "--dry-run"],
            "llm": [{"contains": "First note", "content": "{}"}]}),
        ),
        with("no-entries-nothing-to-label", json!({"entries": []})),
        with(
            "everything-already-labelled",
            json!({"labels": [
            {"query_log_id": 12, "hit_index": 0, "judge": "llm", "verdict": "relevant"},
            {"query_log_id": 12, "hit_index": 1, "judge": "llm", "verdict": "relevant"},
            {"query_log_id": 11, "hit_index": 0, "judge": "llm", "verdict": "relevant"}]}),
        ),
        with(
            "korean-and-escapes-in-query-and-body",
            json!({
            "entries": [entry(7, "도어 \"릴레이\" \\ 경로\n둘째 줄 \t탭 😀 é", &["/vault/wiki/wiki-0003.md"])],
            "notes": {"wiki-0003.md": "---\nid: wiki-0003\n---\n본문 \"따옴표\" \\ 역슬래시\n한글 😀 \u{7f} \u{1} end\n"},
            "llm": [{"contains": "본문", "content": "{\"verdict\": \"relevant\"}"}]}),
        ),
        with(
            "excerpt-cap-1200-chars-and-crlf-body",
            json!({
            "entries": [entry(8, "long note", &["/vault/wiki/wiki-0004.md", "/vault/wiki/wiki-0005.md", "/vault/wiki/wiki-0006.md"])],
            "notes": {
                "wiki-0004.md": format!("---\nid: wiki-0004\n---\n\n  {}\n", long_body()),
                "wiki-0005.md": "---\r\nid: wiki-0005\r\n---\r\nline one\r\nline two\r\n",
                "wiki-0006.md": "\u{feff}no frontmatter here, whole text is the excerpt\n"}}),
        ),
        with(
            "caps-queries-and-hits-and-reports-them",
            json!({
            "args": ["--queries", "2", "--hits", "1", "--scan", "50"],
            "entries": [entry(5, "q5", &["/v/wiki/wiki-0001.md", "/v/wiki/wiki-0002.md"]),
                        entry(4, "q4", &["/v/wiki/wiki-0002.md"]),
                        entry(3, "q3", &["/v/wiki/wiki-0001.md"])]}),
        ),
        // The newest query is fully labelled by the llm judge: it must not count toward --queries,
        // so the older query still gets its turn.
        with(
            "fully-labelled-newest-query-does-not-use-the-cap",
            json!({"args": ["--queries", "1", "--hits", "3"],
            "labels": [
            {"query_log_id": 12, "hit_index": 0, "judge": "llm", "verdict": "relevant"},
            {"query_log_id": 12, "hit_index": 1, "judge": "llm", "verdict": "relevant"}]}),
        ),
        with(
            "hit-path-without-slash-and-vault-subdir-name",
            json!({
            "entries": [entry(2, "bare name", &["wiki-0001.md", "/v/wiki/"])]}),
        ),
        with(
            "config-file-llm-block-bearer-and-docker-host-rewrite",
            json!({
            "llm_via_config": true, "api_key": "sk-test-123"}),
        ),
        with(
            "env-llm-model-and-trailing-slash-base",
            json!({
            "llm_trailing_slash": true}),
        ),
    ]
}

fn build_g4_world(world: &Path, case: &Value, llm_url: &str) {
    let wiki = world.join("vault/wiki");
    std::fs::create_dir_all(&wiki).unwrap();
    for (name, text) in case["notes"].as_object().unwrap() {
        std::fs::write(wiki.join(name), text.as_str().unwrap()).unwrap();
    }
    let mut config = json!({"schema_version": 2});
    if case.get("llm_via_config").is_some() {
        let port = llm_url.rsplit(':').next().unwrap();
        config["llm"] = json!({
            "base_url": format!("http://host.docker.internal:{port}/v1"),
            "model": "config-model",
            "api_key_env": "MAINT_PARITY_KEY",
        });
    }
    std::fs::write(world.join("boring.json"), config.to_string()).unwrap();
}

fn script_of(case: &Value) -> DoorScript {
    let pair = |key: &str, default: Value| {
        let v = case.get(key).cloned().unwrap_or(default);
        v.as_array().map(|a| {
            (
                u16::try_from(a[0].as_u64().unwrap()).unwrap(),
                a[1].as_str().unwrap().to_owned(),
            )
        })
    };
    let ql = pair(
        "query_log",
        json!([200, json!({"entries": case["entries"]}).to_string()]),
    );
    let labels = pair(
        "labels_get",
        json!([200, json!({"entries": case["labels"]}).to_string()]),
    );
    let post = pair("post", json!([200, "{\"ok\": true}"]));
    DoorScript {
        query_log: ql,
        labels,
        post,
    }
}

struct G4Run {
    out: Out,
    door: Vec<DoorSeen>,
    llm: Vec<LlmSeen>,
}

#[allow(clippy::too_many_arguments)]
fn run_g4(
    world: &Path,
    case: &Value,
    python_side: bool,
    door_url: &str,
    llm_url: &str,
    door: &Door,
    llm: &Llm,
) -> G4Run {
    let args: Vec<String> = case["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_owned())
        .collect();
    let mut cmd = if python_side {
        let mut c = Command::new(python());
        c.arg(root().join("scripts/label-recall.py")).arg("--judge");
        c.env("PYTHONDONTWRITEBYTECODE", "1");
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.arg("label-judge");
        c
    };
    cmd.args(&args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", world)
        .env("BORING_DOOR_URL", door_url)
        .env("BORING_VAULT_DIR", world.join("vault"))
        .env("BORING_CONFIG", world.join("boring.json"))
        .current_dir(world)
        .stdin(Stdio::null());
    if python_side {
        cmd.env("PYTHONDONTWRITEBYTECODE", "1");
    }
    if case.get("llm_via_config").is_some() {
        cmd.env("MAINT_PARITY_KEY", case["api_key"].as_str().unwrap());
    } else if case.get("llm_trailing_slash").is_some() {
        cmd.env("BORING_LLM_BASE_URL", format!("{llm_url}/v1///"))
            .env("BORING_LLM_MODEL", "env-model");
    } else {
        cmd.env("BORING_LLM_BASE_URL", format!("{llm_url}/v1"))
            .env("BORING_LLM_MODEL", "test-model");
    }
    door.seen.lock().unwrap().clear();
    llm.seen.lock().unwrap().clear();
    let out = collect(cmd.output().unwrap_or_else(|e| {
        panic!(
            "cannot start the {} side: {e}",
            if python_side { "python" } else { "rust" }
        )
    }));
    G4Run {
        out,
        door: door.seen.lock().unwrap().clone(),
        llm: llm.seen.lock().unwrap().clone(),
    }
}

/// Prefixes of the lines whose tail is a library's own wording; an HTTP status line is ours.
fn stderr_g4(text: &str) -> Vec<String> {
    const OPEN: [&str; 2] = [
        "[label-recall] judge call failed:",
        "[label-recall] engine unreachable:",
    ];
    text.lines()
        .map(|l| {
            for p in OPEN {
                if let Some(rest) = l.strip_prefix(p) {
                    return if rest.trim_start().starts_with("HTTP Error") {
                        l.to_owned()
                    } else {
                        p.to_owned()
                    };
                }
            }
            l.to_owned()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn label_judge_answers_like_label_recall_judge() {
    let door = Door::default();
    let llm = Llm::default();
    let door_ok = serve(Router::new().fallback(door_answer).with_state(door.clone())).await;
    let llm_ok = serve(Router::new().fallback(llm_answer).with_state(llm.clone())).await;
    let dropping = dropping_listener();
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };

    let work = tempfile::tempdir().unwrap();
    let cases = g4_cases();
    let mut failures = Vec::new();
    for case in &cases {
        let name = case["name"].as_str().unwrap().to_owned();
        let world = work.path().join(&name);
        std::fs::create_dir_all(&world).unwrap();
        let world = world.canonicalize().unwrap();
        let door_url = if case.get("door_endpoint").and_then(Value::as_str) == Some("dead") {
            dead.clone()
        } else {
            door_ok.clone()
        };
        let llm_url = match case.get("llm_endpoint").and_then(Value::as_str) {
            Some("drop") => dropping.clone(),
            Some("dead") => dead.clone(),
            _ => llm_ok.clone(),
        };
        build_g4_world(&world, case, &llm_url);
        *door.script.lock().unwrap() = script_of(case);
        llm.script.lock().unwrap().rules = case
            .get("llm")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let side = |python_side: bool| {
            let (world, case, door_url, llm_url, door, llm) = (
                world.clone(),
                case.clone(),
                door_url.clone(),
                llm_url.clone(),
                door.clone(),
                llm.clone(),
            );
            tokio::task::spawn_blocking(move || {
                run_g4(&world, &case, python_side, &door_url, &llm_url, &door, &llm)
            })
        };
        let py = side(true).await.unwrap();
        let rs = side(false).await.unwrap();

        let mut diffs = Vec::new();
        if py.out.stdout != rs.out.stdout {
            diffs.push(format!(
                "stdout\n  py: {}\n  rs: {}",
                String::from_utf8_lossy(&py.out.stdout),
                String::from_utf8_lossy(&rs.out.stdout)
            ));
        }
        if py.out.code != rs.out.code {
            diffs.push(format!("exit py={} rs={}", py.out.code, rs.out.code));
        }
        if py.door != rs.door {
            diffs.push(format!(
                "door requests\n  py: {:?}\n  rs: {:?}",
                py.door, rs.door
            ));
        }
        if py.llm != rs.llm {
            diffs.push(format!(
                "llm requests\n  py: {:?}\n  rs: {:?}",
                py.llm, rs.llm
            ));
        }
        if stderr_g4(&py.out.stderr) != stderr_g4(&rs.out.stderr) {
            diffs.push(format!(
                "stderr\n  py: {:?}\n  rs: {:?}",
                py.out.stderr, rs.out.stderr
            ));
        }
        if diffs.is_empty() {
            println!(
                "PASS G4 {name:56} exit {} stdout {}B door {} llm {}",
                rs.out.code,
                rs.out.stdout.len(),
                rs.door.len(),
                rs.llm.len()
            );
        } else {
            failures.push(format!("FAIL G4 {name}\n{}", diffs.join("\n")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("PASS maint parity G4: {} label-judge cases", cases.len());
}

// ───────────────────── G4: where the judge's LLM is, resolved ─────────────────────

/// `ohmyboring.config.llm_base_url()` in a fresh interpreter with exactly this environment.
fn python_llm_base_url(world: &Path, pairs: &[(&str, &str)]) -> String {
    let mut cmd = Command::new(python());
    cmd.args([
        "-c",
        "import sys; sys.path.insert(0, sys.argv[1]); \
         from ohmyboring import config; print(config.llm_base_url())",
    ])
    .arg(root().join("src"))
    .env_clear()
    .env("PATH", std::env::var("PATH").unwrap_or_default())
    .env("PYTHONDONTWRITEBYTECODE", "1")
    .envs(pairs.iter().copied())
    .current_dir(world)
    .stdin(Stdio::null());
    let out = cmd.output().expect("start python");
    assert!(
        out.status.success(),
        "python llm_base_url failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

/// A resolution test, not a request test: with no `BORING_LLM_BASE_URL` and no `llm.base_url` the
/// answer inside a container is `localhost:11434`, the live model port, which a test must never
/// call. So both sides are asked where they would go, and the answers are compared.
#[test]
fn judge_llm_address_resolves_like_omb_env() {
    let work = tempfile::tempdir().unwrap();
    let files: [(&str, Option<Value>); 4] = [
        ("no-llm-block", None),
        ("llm-without-base-url", Some(json!({"llm": {"model": "m"}}))),
        (
            "base-url-docker-host",
            Some(json!({"llm": {"base_url": "http://host.docker.internal:1234/v1"}})),
        ),
        (
            "base-url-plain",
            Some(json!({"llm": {"base_url": "http://example.test:5/v1"}})),
        ),
    ];
    let envs: [(&str, Option<&str>); 3] = [
        ("env-unset", None),
        (
            "env-docker-host",
            Some("http://host.docker.internal:9999/v1"),
        ),
        ("env-plain", Some("http://env.test:7/v1")),
    ];
    let mut failures = Vec::new();
    let mut count = 0;
    for (file_name, file) in &files {
        let world = work.path().join(file_name);
        std::fs::create_dir_all(&world).unwrap();
        let world = world.canonicalize().unwrap();
        let config = world.join("boring.json");
        let mut doc = json!({"schema_version": 2});
        if let Some(extra) = file {
            doc.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
        }
        std::fs::write(&config, doc.to_string()).unwrap();
        let cfg = drudge::config::BoringConfig::load(Some(&config)).unwrap();
        for container in [false, true] {
            for (env_name, env_value) in &envs {
                let mut pairs: Vec<(&str, &str)> = vec![
                    ("HOME", world.to_str().unwrap()),
                    ("BORING_CONFIG", config.to_str().unwrap()),
                ];
                if container {
                    pairs.push(("BORING_IN_CONTAINER", "1"));
                }
                if let Some(v) = env_value {
                    pairs.push(("BORING_LLM_BASE_URL", v));
                }
                let py = python_llm_base_url(&world, &pairs);
                let rs = drudge::label_judge::LlmSettings::resolve(
                    &cfg,
                    &drudge::hook::Env::from_pairs(&pairs),
                )
                .base_url;
                let label = format!(
                    "{file_name} / {env_name} / {}",
                    if container { "container" } else { "host" }
                );
                count += 1;
                if py == rs {
                    println!("PASS G4 llm-address {label:56} {rs}");
                } else {
                    failures.push(format!(
                        "FAIL G4 llm-address {label}\n  py: {py}\n  rs: {rs}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("PASS maint parity G4 llm-address: {count} resolution cases");
}
