//! `drudge hook recall|rules` against `hooks/recall.py|rules.py` — same stdin, same answer.
//!
//! A fake engine (axum, answering /search, /handover, /rules/match, /events from the case file)
//! is started once; for every case the Python hook and the Rust hook each run in their own empty
//! HOME against it. What must be identical:
//!   * stdout, byte for byte, and the exit code
//!   * the requests the engine received (path + body, clocks masked)
//!   * the injection ledger rows, the repo-table files and the event spool (clocks masked)
//!   * stderr, except the free-text tail of a transport error ("… failed …"), which names the
//!     HTTP library's own wording (`<urlopen error …>` vs reqwest's)
//!
//! Python is `$HOOK_PARITY_PYTHON` or `python3`. A python that cannot start is a red test, not a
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
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "hook_parity/distill.rs"]
mod distill;

const CASES: &str = include_str!("fixtures/hook_parity_cases.json");

#[derive(Clone, Default)]
struct Engine {
    script: Arc<Mutex<Map<String, Value>>>,
    seen: Arc<Mutex<Vec<(String, Value)>>>,
}

async fn answer(State(engine): State<Engine>, uri: Uri, body: Bytes) -> (StatusCode, String) {
    let path = uri.path().to_owned();
    let parsed = serde_json::from_slice::<Value>(&body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()));
    engine.seen.lock().unwrap().push((path.clone(), parsed));
    let reply = {
        let script = engine.script.lock().unwrap();
        let key = match path.as_str() {
            "/search" => "search",
            "/handover" => "handover",
            "/rules/match" => "rules",
            "/events" => "events",
            "/consumption" => "consumption",
            _ => "",
        };
        script.get(key).cloned().unwrap_or_else(|| json!({}))
    };
    let delay = reply.get("delay_ms").and_then(Value::as_u64).unwrap_or(0);
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let status = reply.get("status").and_then(Value::as_u64).unwrap_or(200);
    let body = match reply.get("body") {
        Some(Value::String(raw)) => raw.clone(),
        Some(v) => v.to_string(),
        None => "{}".to_owned(),
    };
    (
        StatusCode::from_u16(u16::try_from(status).unwrap()).unwrap(),
        body,
    )
}

/// `{rep:X:N}` → X repeated N times, so a case can carry a long snippet without being one.
fn expand_str(s: &str, cwd: &str) -> String {
    let mut out = s.replace("$CWD", cwd);
    while let Some(start) = out.find("{rep:") {
        let end = start + out[start..].find('}').unwrap();
        let spec = &out[start + 5..end];
        let (unit, n) = spec.rsplit_once(':').unwrap();
        let rep = unit.repeat(n.parse().unwrap());
        out.replace_range(start..=end, &rep);
    }
    out
}

fn expand(v: &Value, cwd: &str) -> Value {
    match v {
        Value::String(s) => Value::String(expand_str(s, cwd)),
        Value::Array(a) => Value::Array(a.iter().map(|x| expand(x, cwd)).collect()),
        Value::Object(o) => {
            Value::Object(o.iter().map(|(k, x)| (k.clone(), expand(x, cwd))).collect())
        }
        other => other.clone(),
    }
}

/// Clock fields differ between two runs by construction; everything else must not.
fn mask_clocks(v: &mut Value) {
    match v {
        Value::Object(o) => {
            for (k, x) in o.iter_mut() {
                if matches!(
                    k.as_str(),
                    "ts" | "observed_at" | "observed_timestamp" | "time_unix_nano"
                ) {
                    *x = Value::String("<clock>".to_owned());
                } else {
                    mask_clocks(x);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(mask_clocks),
        _ => {}
    }
}

struct Run {
    stdout: Vec<u8>,
    stderr: String,
    code: i32,
    requests: Vec<(String, Value)>,
    ledger: Vec<Value>,
    repo_table: Map<String, Value>,
    spool: Vec<Value>,
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut v: Value =
                serde_json::from_str(l).unwrap_or_else(|_| Value::String(l.to_owned()));
            mask_clocks(&mut v);
            v
        })
        .collect()
}

fn run_one(
    which: &str,
    case: &Value,
    engine: &Engine,
    door: &str,
    work: &Path,
    cwd: &str,
    python: bool,
) -> Run {
    let name = case["name"].as_str().unwrap();
    let side = if python { "py" } else { "rs" };
    let home = work.join(format!("{name}-{side}-home"));
    std::fs::create_dir_all(&home).unwrap();
    let ledger = home.join("ledger.jsonl");
    let spool = home.join("events.ndjson");
    if let Some(rows) = case.get("ledger_seed").and_then(Value::as_array) {
        // A string seed is written as a raw line (so it can be invalid JSON), anything else as JSON.
        let text: String = rows
            .iter()
            .map(|r| match r {
                Value::String(raw) => format!("{raw}\n"),
                other => format!("{other}\n"),
            })
            .collect();
        std::fs::write(&ledger, text).unwrap();
    }
    let config = home.join("boring.json");
    std::fs::write(
        &config,
        json!({"repos": [{"match": "acme", "origin": "Company", "name": "acme-tool"}]}).to_string(),
    )
    .unwrap();

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut cmd = if python {
        let py = std::env::var("HOOK_PARITY_PYTHON").unwrap_or_else(|_| "python3".to_owned());
        let mut c = Command::new(py);
        c.arg(root.join(format!("hooks/{which}.py")));
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.args(["hook", which]);
        c
    };
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("BORING_DOOR_URL", door)
        .env("BORING_INJECTION_LEDGER", &ledger)
        .env("BORING_EVENT_LOG", &spool)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The third place boring.json is looked for is the checkout's own, so a case about that place
    // must leave BORING_CONFIG and BORING_HOME unset.
    if !case
        .get("checkout_config")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        cmd.env("BORING_CONFIG", &config);
    }
    if let Some(env) = case.get("env").and_then(Value::as_object) {
        for (k, v) in env {
            cmd.env(k, expand_str(v.as_str().unwrap(), cwd));
        }
    }
    engine.seen.lock().unwrap().clear();
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start {which} ({side}): {e}"));
    let stdin_text = match &case["stdin"] {
        Value::String(raw) => expand_str(raw, cwd),
        other => expand(other, cwd).to_string(),
    };
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin_text.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();

    let mut requests = engine.seen.lock().unwrap().clone();
    for (_, body) in &mut requests {
        mask_clocks(body);
    }
    let mut repo_table = Map::new();
    let dir = home.join(".cache/boring-distill");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let fname = e.file_name().to_string_lossy().into_owned();
            let text = std::fs::read_to_string(e.path()).unwrap();
            repo_table.insert(fname, serde_json::from_str(&text).unwrap());
        }
    }
    Run {
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        code: out.status.code().unwrap_or(-1),
        requests,
        ledger: read_jsonl(&ledger),
        repo_table,
        spool: read_jsonl(&spool),
    }
}

/// Lines that carry the HTTP library's own wording after "failed" compare up to that word only.
fn stderr_shape(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| {
            if l.starts_with("[drudge-hook]") || l.contains("Traceback") {
                return "<crash>".to_owned();
            }
            // "invalid stdin JSON: <parser wording>" is the same free-text tail.
            let l = l.replacen("invalid stdin JSON", "invalid stdin JSON failed", 1);
            let l = l.as_str();
            match l.find("failed") {
                Some(i) if l.starts_with("[omb-") || l.starts_with("[event-log]") => {
                    // keep the part that is ours, drop the library's tail
                    let tail = &l[i..];
                    let keep = tail.find(':').unwrap_or(tail.len());
                    format!("{}{}", &l[..i], &tail[..keep])
                }
                _ => l.to_owned(),
            }
        })
        // Python prints a traceback over many lines; only its existence matters.
        .filter(|l| {
            !l.starts_with("  ")
                && !l.starts_with("AttributeError")
                && !l.starts_with("TypeError")
                && !l.starts_with("ValueError")
        })
        .collect();
    lines.dedup_by(|a, b| a == "<crash>" && b == "<crash>");
    lines.retain(|l| !l.starts_with("File "));
    lines
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?} failed in {}", dir.display());
}

/// The case's cwd: a plain folder, a repo with a remote, or a subfolder of one.
fn make_cwd(work: &Path, case: &Value) -> String {
    let name = case["name"].as_str().unwrap();
    let kind = case.get("cwd").and_then(Value::as_str).unwrap_or("plain");
    let base = work.join(format!("{name}-cwd"));
    let remote = case.get("git_remote").and_then(Value::as_str);
    std::fs::create_dir_all(base.join("sub")).unwrap();
    if let Some(remote) = remote {
        git(&base, &["init", "-q"]);
        git(&base, &["remote", "add", "origin", remote]);
    }
    let path: PathBuf = if kind == "sub" {
        base.join("sub")
    } else {
        base
    };
    path.canonicalize().unwrap().to_string_lossy().into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_hooks_answer_like_the_python_hooks() {
    let engine = Engine::default();
    let app = Router::new().fallback(answer).with_state(engine.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let door = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    // A port nothing listens on: bind, note, drop.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };

    let work = tempfile::tempdir().unwrap();
    let cases: Vec<Value> = serde_json::from_str(CASES).unwrap();
    let (mut recall_n, mut rules_n) = (0, 0);
    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap().to_owned();
        let which = case["hook"].as_str().unwrap().to_owned();
        let cwd = make_cwd(work.path(), &case);
        let case = expand(&case, &cwd);
        let url = if case.get("door").and_then(Value::as_str) == Some("dead") {
            dead.clone()
        } else {
            door.clone()
        };
        *engine.script.lock().unwrap() = case.as_object().unwrap().clone();
        // A boring.json at the checkout root (gitignored) for the cases that read it from there;
        // removed again when the case is done, and never over a file that was already there.
        let checkout_config = case
            .get("checkout_config")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .then(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../boring.json"));
        if let Some(path) = &checkout_config {
            assert!(
                !path.exists(),
                "{} exists; refusing to overwrite it",
                path.display()
            );
            std::fs::write(
                path,
                json!({"repos": [{"match": "acme", "origin": "Company", "name": "acme-tool"}]})
                    .to_string(),
            )
            .unwrap();
        }

        let py = {
            let (case, engine, url, wp, cwd, which) = (
                case.clone(),
                engine.clone(),
                url.clone(),
                work.path().to_owned(),
                cwd.clone(),
                which.clone(),
            );
            tokio::task::spawn_blocking(move || {
                run_one(&which, &case, &engine, &url, &wp, &cwd, true)
            })
            .await
            .unwrap()
        };
        let rs = {
            let (case, engine, url, wp, cwd, which) = (
                case.clone(),
                engine.clone(),
                url.clone(),
                work.path().to_owned(),
                cwd.clone(),
                which.clone(),
            );
            tokio::task::spawn_blocking(move || {
                run_one(&which, &case, &engine, &url, &wp, &cwd, false)
            })
            .await
            .unwrap()
        };

        if let Some(path) = &checkout_config {
            let _ = std::fs::remove_file(path);
        }

        let mut diffs = Vec::new();
        if py.stdout != rs.stdout {
            diffs.push(format!(
                "stdout\n  py: {}\n  rs: {}",
                String::from_utf8_lossy(&py.stdout),
                String::from_utf8_lossy(&rs.stdout)
            ));
        }
        if py.code != rs.code {
            diffs.push(format!("exit py={} rs={}", py.code, rs.code));
        }
        if py.requests != rs.requests {
            diffs.push(format!(
                "requests\n  py: {:?}\n  rs: {:?}",
                py.requests, rs.requests
            ));
        }
        if py.ledger != rs.ledger {
            diffs.push(format!(
                "ledger\n  py: {:?}\n  rs: {:?}",
                py.ledger, rs.ledger
            ));
        }
        if py.repo_table != rs.repo_table {
            diffs.push(format!(
                "repo table\n  py: {:?}\n  rs: {:?}",
                py.repo_table, rs.repo_table
            ));
        }
        if py.spool != rs.spool {
            diffs.push(format!("spool\n  py: {:?}\n  rs: {:?}", py.spool, rs.spool));
        }
        if stderr_shape(&py.stderr) != stderr_shape(&rs.stderr) {
            diffs.push(format!(
                "stderr\n  py: {:?}\n  rs: {:?}",
                py.stderr, rs.stderr
            ));
        }
        if diffs.is_empty() {
            println!(
                "PASS {which:6} {name} (exit {}, {} bytes stdout, {} requests)",
                rs.code,
                rs.stdout.len(),
                rs.requests.len()
            );
            if which == "recall" {
                recall_n += 1;
            } else {
                rules_n += 1;
            }
        } else {
            failures.push(format!("FAIL {which} {name}\n{}", diffs.join("\n")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("PASS hook parity: recall {recall_n} cases, rules {rules_n} cases");
}
