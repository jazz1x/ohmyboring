//! `drudge hook session-start` against `agents/claude-code/session-start-recall.py` — same
//! stdin, same answer.
//!
//! Each scene starts one fake door per side (`/context` and `/approved` answered from the scene),
//! then runs the Python hook and the Rust hook, each in its own empty HOME. What must be
//! identical:
//!   * stdout, byte for byte, and the exit code
//!   * the requests the door received (method, path and query, content-type, body)
//!   * the repo-table files (temp-file names masked) and the event spool
//!   * stderr, except the free-text tail of a transport error ("… failed: <library wording>")
//!     and the traceback of a crash
//!
//! Python is `$SESSION_START_PARITY_PYTHON`, else the checkout's `.venv/bin/python`, else
//! `python3`. A python that cannot start is a red test, not a skip.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::case_sensitive_file_extension_comparisons,
    clippy::assigning_clones,
    clippy::needless_pass_by_value
)]

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Seen = Arc<Mutex<Vec<Value>>>;

#[derive(Clone)]
struct Door {
    script: Arc<Map<String, Value>>,
    seen: Seen,
}

async fn answer(
    State(door): State<Door>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, String) {
    door.seen.lock().unwrap().push(json!({
        "method": method.as_str(),
        "target": uri.path_and_query().map(ToString::to_string),
        "content_type": headers.get("content-type").and_then(|v| v.to_str().ok()),
        "body": String::from_utf8_lossy(&body),
    }));
    let reply = door
        .script
        .get(uri.path().trim_start_matches('/'))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let delay = reply.get("delay_ms").and_then(Value::as_u64).unwrap_or(0);
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let status = reply.get("status").and_then(Value::as_u64).unwrap_or(200);
    let text = match reply.get("body") {
        Some(Value::String(raw)) => raw.clone(),
        Some(v) => v.to_string(),
        None => "{}".to_owned(),
    };
    (
        StatusCode::from_u16(u16::try_from(status).unwrap()).unwrap(),
        text,
    )
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn python() -> String {
    if let Ok(p) = std::env::var("SESSION_START_PARITY_PYTHON") {
        return p;
    }
    let venv = repo_root().join(".venv/bin/python");
    if venv.exists() {
        return venv.to_string_lossy().into_owned();
    }
    "python3".to_owned()
}

fn expand(v: &Value, cwd: &str) -> Value {
    match v {
        Value::String(s) => Value::String(s.replace("$CWD", cwd)),
        Value::Array(a) => Value::Array(a.iter().map(|x| expand(x, cwd)).collect()),
        Value::Object(o) => {
            Value::Object(o.iter().map(|(k, x)| (k.clone(), expand(x, cwd))).collect())
        }
        other => other.clone(),
    }
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?} failed in {}", dir.display());
}

/// The scene's cwd: a plain folder, a repo with a remote, a subfolder of it, or a linked worktree
/// (with the remote on the main checkout, or with none).
fn make_cwd(work: &Path, scene: &Value) -> String {
    let name = scene["name"].as_str().unwrap();
    let kind = scene.get("cwd").and_then(Value::as_str).unwrap_or("plain");
    let base = work.join(format!("{name}-cwd"));
    std::fs::create_dir_all(base.join("sub")).unwrap();
    if matches!(kind, "repo" | "sub" | "worktree" | "worktree_noremote") {
        git(&base, &["init", "-q"]);
        if kind != "worktree_noremote" {
            let remote = scene
                .get("git_remote")
                .and_then(Value::as_str)
                .unwrap_or("git@github.com:owner/plain-repo.git");
            git(&base, &["remote", "add", "origin", remote]);
        }
    }
    let path = match kind {
        "sub" => base.join("sub"),
        "worktree" | "worktree_noremote" => {
            git(&base, &["commit", "-q", "--allow-empty", "-m", "x"]);
            let tree = work.join(format!("{name}-tree"));
            git(
                &base,
                &["worktree", "add", "-q", "-b", "wt", tree.to_str().unwrap()],
            );
            tree
        }
        _ => base,
    };
    path.canonicalize().unwrap().to_string_lossy().into_owned()
}

struct Run {
    stdout: Vec<u8>,
    stderr: String,
    code: i32,
    requests: Vec<Value>,
    table: Map<String, Value>,
    spool: String,
}

fn run_side(scene: &Value, door: &str, work: &Path, cwd: &str, is_python: bool) -> Run {
    let name = scene["name"].as_str().unwrap();
    let side = if is_python { "py" } else { "rs" };
    let home = work.join(format!("{name}-{side}-home"));
    std::fs::create_dir_all(&home).unwrap();
    if let Some(blocker) = scene.get("home_file").and_then(Value::as_str) {
        std::fs::write(home.join(blocker), "not a folder").unwrap();
    }
    let spool = home.join("events.ndjson");
    let config = home.join("boring.json");
    let config_text = match scene.get("config") {
        Some(Value::String(raw)) => raw.clone(),
        Some(v) => v.to_string(),
        None => json!({"repos": [{"match": "acme", "origin": "Company", "name": "acme-tool"}]})
            .to_string(),
    };
    std::fs::write(&config, config_text).unwrap();
    if let Some(seed) = scene.get("table_seed").and_then(Value::as_object) {
        let dir = home.join(".cache/boring-distill");
        std::fs::create_dir_all(&dir).unwrap();
        for (file, body) in seed {
            std::fs::write(dir.join(file), body.as_str().unwrap()).unwrap();
        }
    }

    let mut cmd = if is_python {
        let mut c = Command::new(python());
        c.arg(repo_root().join("agents/claude-code/session-start-recall.py"));
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.args(["hook", "session-start"]);
        c
    };
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("BORING_DOOR_URL", door)
        .env("BORING_EVENT_LOG", &spool)
        .env("BORING_CONFIG", &config)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env) = scene.get("env").and_then(Value::as_object) {
        for (k, v) in env {
            cmd.env(k, v.as_str().unwrap().replace("$CWD", cwd));
        }
    }
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start session-start ({side}): {e}"));
    let stdin_text = match scene.get("stdin_raw") {
        Some(raw) => raw.as_str().unwrap().to_owned(),
        None => expand(&scene["stdin"], cwd).to_string(),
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

    let mut table = Map::new();
    if let Ok(entries) = std::fs::read_dir(home.join(".cache/boring-distill")) {
        for e in entries.flatten() {
            let file = e.file_name().to_string_lossy().into_owned();
            let text = std::fs::read_to_string(e.path()).unwrap();
            // A temp file left behind has a random name; its content is what must match.
            let key = if file.starts_with(".repo-") && file.ends_with(".tmp") {
                format!(".repo-<random>.tmp#{}", text.len())
            } else {
                file
            };
            table.insert(key, serde_json::from_str(&text).unwrap());
        }
    }
    Run {
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        code: out.status.code().unwrap_or(-1),
        requests: Vec::new(),
        table,
        spool: std::fs::read_to_string(&spool).unwrap_or_default(),
    }
}

/// Lines that carry the HTTP library's own wording after "failed" compare up to that word only;
/// a crash is one line however many a traceback has.
fn stderr_shape(text: &str) -> Vec<String> {
    let text = text
        .replace("-py-home", "-home")
        .replace("-rs-home", "-home");
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| {
            if l.starts_with("[drudge-hook]") || l.contains("Traceback") {
                return "<crash>".to_owned();
            }
            let l = l.replacen("invalid stdin JSON", "invalid stdin JSON failed", 1);
            match l.find("failed") {
                Some(i) if l.starts_with("[omb-") || l.starts_with("[boring_config]") => {
                    let tail = &l[i..];
                    let keep = tail.find(':').unwrap_or(tail.len());
                    format!("{}{}", &l[..i], &tail[..keep])
                }
                _ => l.clone(),
            }
        })
        .filter(|l| {
            !l.starts_with("  ")
                && !l.starts_with("File ")
                && !l.starts_with("AttributeError")
                && !l.starts_with("TypeError")
                && !l.starts_with("ValueError")
                && !l.starts_with("KeyError")
        })
        .collect();
    lines.dedup_by(|a, b| a == "<crash>" && b == "<crash>");
    lines
}

async fn serve(script: &Map<String, Value>, dead: bool) -> (String, Seen) {
    let seen: Seen = Arc::default();
    if dead {
        return ("http://127.0.0.1:1".to_owned(), seen);
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(answer).with_state(Door {
        script: Arc::new(script.clone()),
        seen: seen.clone(),
    });
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, seen)
}

async fn run_scene(scene: Value, work: PathBuf) -> Result<(), String> {
    let name = scene["name"].as_str().unwrap().to_owned();
    let w = work.clone();
    let s = scene.clone();
    let cwd = tokio::task::spawn_blocking(move || make_cwd(&w, &s))
        .await
        .unwrap();
    let scene = expand(&scene, &cwd);
    let script = scene.as_object().unwrap().clone();
    let dead = script.get("door").and_then(Value::as_str) == Some("dead");
    let slash = script.get("door_slash").and_then(Value::as_bool) == Some(true);

    let mut sides = Vec::new();
    for is_python in [true, false] {
        let (mut url, seen) = serve(&script, dead).await;
        if slash {
            url.push('/');
        }
        let (scene, work, cwd) = (scene.clone(), work.clone(), cwd.clone());
        let handle =
            tokio::task::spawn_blocking(move || run_side(&scene, &url, &work, &cwd, is_python));
        sides.push((handle, seen));
    }
    let mut runs = Vec::new();
    for (handle, seen) in sides {
        let mut run = handle.await.unwrap();
        run.requests = seen.lock().unwrap().clone();
        runs.push(run);
    }
    let rs = runs.pop().unwrap();
    let py = runs.pop().unwrap();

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
    if py.table != rs.table {
        diffs.push(format!(
            "repo table\n  py: {:?}\n  rs: {:?}",
            py.table, rs.table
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
    // A scene that expects something must have it: two identical blanks prove nothing.
    if let Some(want) = scene.get("expect_stdout_contains").and_then(Value::as_str)
        && !String::from_utf8_lossy(&rs.stdout).contains(want)
    {
        diffs.push(format!("stdout lacks {want:?}"));
    }
    if let Some(want) = scene.get("expect_exit").and_then(Value::as_i64)
        && i64::from(rs.code) != want
    {
        diffs.push(format!("exit {} is not the expected {want}", rs.code));
    }
    if let Some(want) = scene.get("expect_table_files").and_then(Value::as_u64)
        && rs.table.len() as u64 != want
    {
        diffs.push(format!(
            "repo table has {} files, expected {want}",
            rs.table.len()
        ));
    }
    if let Some(want) = scene.get("expect_requests").and_then(Value::as_u64)
        && rs.requests.len() as u64 != want
    {
        diffs.push(format!("{} requests, expected {want}", rs.requests.len()));
    }
    if diffs.is_empty() {
        println!(
            "PASS {name} (exit {}, {} bytes stdout, {} requests, {} table files)",
            rs.code,
            rs.stdout.len(),
            rs.requests.len(),
            rs.table.len()
        );
        Ok(())
    } else {
        Err(format!("FAIL {name}\n{}", diffs.join("\n")))
    }
}

fn start(extra: Value) -> Value {
    let mut base = json!({"hook_event_name": "SessionStart", "cwd": "$CWD", "source": "startup"});
    base.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    base
}

fn card() -> Value {
    json!({
        "decisions": [
            {"subject": "door", "predicate": "stays", "value": "one door", "kind": "decision", "confidence": "high"},
            {"subject": "한글", "predicate": "도", "value": "\"quoted\" \\ and emoji 🙂", "kind": "decision", "confidence": 0.9}
        ],
        "risks": [{"subject": "ci", "predicate": "flaky", "value": "yes", "kind": "risk", "confidence": "med"}],
        "facts": [{"subject": "a", "predicate": "b", "value": "c", "kind": "fact", "confidence": "high"}],
        "glossary": [{"subject": "g", "predicate": "means", "value": "term", "kind": "glossary", "confidence": "high"}],
        "language": "ko"
    })
}

fn approved() -> Value {
    json!({"approved": [{"note": "ship the hook"}, {"note": "한글 노트"}]})
}

fn scene(name: &str, extra: Value) -> Value {
    let mut base = json!({
        "name": name,
        "stdin": start(json!({})),
        "context": {"body": card()},
        "approved": {"body": approved()},
    });
    base.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    base
}

fn scenes() -> Vec<Value> {
    let ok = |body: Value| json!({"body": body});
    let status = |code: u64| json!({"status": code, "body": {"detail": "x"}});
    let mut v = vec![
        // ---- the normal opening, by place
        scene(
            "plain_folder_unknown_project",
            json!({"expect_stdout_contains": "recent work", "expect_table_files": 1, "expect_requests": 2}),
        ),
        scene(
            "repo_with_remote",
            json!({"cwd": "repo", "expect_stdout_contains": "plain-repo", "expect_table_files": 1}),
        ),
        scene(
            "repo_remote_matches_a_named_rule",
            json!({"cwd": "repo", "git_remote": "git@github.com:acme/widget.git", "expect_stdout_contains": "acme-tool"}),
        ),
        scene(
            "subfolder_of_repo_writes_both_entries",
            json!({"cwd": "sub", "expect_table_files": 2}),
        ),
        scene(
            "linked_worktree_with_remote",
            json!({"cwd": "worktree", "expect_table_files": 2}),
        ),
        scene(
            "linked_worktree_without_remote_names_the_main_folder",
            json!({"cwd": "worktree_noremote", "expect_table_files": 2}),
        ),
        scene("no_rules_in_config", json!({"config": {}})),
        scene(
            "rule_without_name_or_origin",
            json!({"cwd": "repo", "config": {"repos": [{"match": "plain"}]}}),
        ),
        scene(
            "repo_with_trailing_slash_cwd",
            json!({"stdin": start(json!({"cwd": "$CWD/"}))}),
        ),
        scene(
            "repo_root_with_trailing_slash_writes_one_entry",
            json!({"cwd": "repo", "stdin": start(json!({"cwd": "$CWD/"})), "expect_table_files": 1}),
        ),
        scene(
            "repo_root_with_two_trailing_slashes_writes_one_entry",
            json!({"cwd": "repo", "stdin": start(json!({"cwd": "$CWD//"})), "expect_table_files": 1}),
        ),
        scene(
            "relative_cwd",
            json!({"stdin": start(json!({"cwd": "rel/dir"}))}),
        ),
        scene(
            "door_url_with_trailing_slash",
            json!({"door_slash": true, "expect_requests": 2}),
        ),
        scene(
            "table_entry_is_overwritten",
            json!({
                "cwd": "repo",
                "table_seed": {"unrelated.json": "{\"keep\": true}"},
            }),
        ),
        // ---- sources: the hook reads none of them
        scene(
            "source_resume",
            json!({"stdin": start(json!({"source": "resume"}))}),
        ),
        scene(
            "source_clear",
            json!({"stdin": start(json!({"source": "clear"}))}),
        ),
        scene(
            "source_compact",
            json!({"stdin": start(json!({"source": "compact"}))}),
        ),
        scene(
            "source_missing",
            json!({"stdin": {"hook_event_name": "SessionStart", "cwd": "$CWD"}}),
        ),
        scene(
            "source_unknown_value",
            json!({"stdin": start(json!({"source": 7}))}),
        ),
        // ---- the event name
        scene(
            "event_lowercase",
            json!({"stdin": start(json!({"hook_event_name": "sessionstart"}))}),
        ),
        scene(
            "event_mixed_case",
            json!({"stdin": start(json!({"hook_event_name": "SESSIONstart"}))}),
        ),
        scene(
            "event_other_is_silent_and_writes_nothing",
            json!({"stdin": start(json!({"hook_event_name": "UserPromptSubmit"})), "expect_table_files": 0, "expect_requests": 0}),
        ),
        scene(
            "event_missing",
            json!({"stdin": {"cwd": "$CWD"}, "expect_table_files": 0}),
        ),
        scene(
            "event_null",
            json!({"stdin": start(json!({"hook_event_name": null})), "expect_requests": 0}),
        ),
        scene(
            "event_empty_list",
            json!({"stdin": start(json!({"hook_event_name": []})), "expect_exit": 0}),
        ),
        scene(
            "event_number_crashes",
            json!({"stdin": start(json!({"hook_event_name": 5})), "expect_exit": 1}),
        ),
        scene(
            "event_object_crashes",
            json!({"stdin": start(json!({"hook_event_name": {"a": 1}})), "expect_exit": 1}),
        ),
        // ---- stdin
        scene(
            "stdin_not_json",
            json!({"stdin_raw": "{nope", "expect_exit": 0, "expect_requests": 0}),
        ),
        scene("stdin_empty", json!({"stdin_raw": "", "expect_exit": 0})),
        scene(
            "stdin_list_crashes",
            json!({"stdin_raw": "[1]", "expect_exit": 1}),
        ),
        scene(
            "stdin_null_crashes",
            json!({"stdin_raw": "null", "expect_exit": 1}),
        ),
        scene(
            "stdin_string_crashes",
            json!({"stdin_raw": "\"SessionStart\"", "expect_exit": 1}),
        ),
        scene(
            "stdin_number_crashes",
            json!({"stdin_raw": "3", "expect_exit": 1}),
        ),
        scene(
            "stdin_empty_object",
            json!({"stdin_raw": "{}", "expect_requests": 0}),
        ),
        // ---- cwd
        scene(
            "cwd_missing",
            json!({"stdin": {"hook_event_name": "SessionStart"}, "expect_table_files": 0, "expect_requests": 2}),
        ),
        scene(
            "cwd_empty",
            json!({"stdin": start(json!({"cwd": ""})), "expect_table_files": 0}),
        ),
        scene(
            "cwd_null",
            json!({"stdin": start(json!({"cwd": null})), "expect_table_files": 0}),
        ),
        scene(
            "cwd_zero",
            json!({"stdin": start(json!({"cwd": 0})), "expect_table_files": 0}),
        ),
        scene(
            "cwd_empty_list",
            json!({"stdin": start(json!({"cwd": []})), "expect_table_files": 0}),
        ),
        scene(
            "cwd_number_crashes_and_leaves_a_temp_file",
            json!({"stdin": start(json!({"cwd": 5})), "expect_exit": 1, "expect_table_files": 1, "config": {}}),
        ),
        scene(
            "cwd_list_crashes_and_leaves_a_temp_file",
            json!({"stdin": start(json!({"cwd": ["a", 1]})), "expect_exit": 1, "expect_table_files": 1, "config": {}}),
        ),
        scene(
            "cwd_object_crashes_and_leaves_a_temp_file",
            json!({"stdin": start(json!({"cwd": {"a": "é"}})), "expect_exit": 1, "expect_table_files": 1, "config": {}}),
        ),
        scene(
            "cwd_true_crashes",
            json!({"stdin": start(json!({"cwd": true})), "expect_exit": 1, "config": {}}),
        ),
        scene(
            "cwd_number_with_a_matching_rule_crashes_before_the_file",
            json!({"stdin": start(json!({"cwd": 5})), "expect_exit": 1, "expect_table_files": 0}),
        ),
        scene(
            "cwd_not_a_folder",
            json!({"stdin": start(json!({"cwd": "/nonexistent/folder/x"})), "expect_table_files": 1}),
        ),
        // ---- the door
        scene("door_down", json!({"door": "dead", "expect_exit": 0})),
        scene(
            "context_500_is_retried",
            json!({"context": status(500), "expect_requests": 2}),
        ),
        scene(
            "context_404_is_not",
            json!({"context": status(404), "expect_requests": 1}),
        ),
        scene("context_not_json", json!({"context": {"body": "<html>"}})),
        scene(
            "context_empty_object",
            json!({"context": ok(json!({})), "expect_stdout_contains": "_Language: ko_"}),
        ),
        scene(
            "context_list_crashes",
            json!({"context": ok(json!([1, 2])), "expect_exit": 1}),
        ),
        scene(
            "context_null_crashes",
            json!({"context": ok(Value::Null), "expect_exit": 1}),
        ),
        scene(
            "context_string_crashes",
            json!({"context": ok(json!("\"hi\"")), "expect_exit": 1}),
        ),
        scene(
            "context_times_out",
            json!({"context": {"delay_ms": 9000, "body": card()}, "expect_exit": 0}),
        ),
        scene(
            "context_with_project_sends_it",
            json!({"cwd": "repo", "expect_requests": 2}),
        ),
        // ---- 「오늘 승인한 것」
        scene(
            "approved_500_is_not_retried",
            json!({"approved": status(500), "expect_requests": 2}),
        ),
        scene("approved_404", json!({"approved": status(404)})),
        scene("approved_not_json", json!({"approved": {"body": "nope"}})),
        scene(
            "approved_times_out",
            json!({"approved": {"delay_ms": 6500, "body": approved()}}),
        ),
        scene(
            "approved_empty_list",
            json!({"approved": ok(json!({"approved": []}))}),
        ),
        scene("approved_key_missing", json!({"approved": ok(json!({}))})),
        scene(
            "approved_null",
            json!({"approved": ok(json!({"approved": null}))}),
        ),
        scene(
            "approved_item_without_note_drops_the_section",
            json!({"approved": ok(json!({"approved": [{"note": "a"}, {"x": 1}]}))}),
        ),
        scene(
            "approved_odd_note_values",
            json!({"approved": ok(json!({"approved": [{"note": null}, {"note": 3}, {"note": 2.50}, {"note": true}, {"note": ["a", "b'c"]}, {"note": {"k": "v"}}, {"note": ""}]}))}),
        ),
        scene(
            "approved_item_not_object_crashes",
            json!({"approved": ok(json!({"approved": ["x"]})), "expect_exit": 1}),
        ),
        scene(
            "approved_missing_note_before_a_bad_item",
            json!({"approved": ok(json!({"approved": [{}, 5]}))}),
        ),
        scene(
            "approved_bad_item_before_missing_note_crashes",
            json!({"approved": ok(json!({"approved": [5, {}]})), "expect_exit": 1}),
        ),
        scene(
            "approved_payload_list_crashes",
            json!({"approved": ok(json!([1])), "expect_exit": 1}),
        ),
        scene(
            "approved_text_crashes",
            json!({"approved": ok(json!({"approved": "abc"})), "expect_exit": 1}),
        ),
        scene(
            "approved_number_crashes",
            json!({"approved": ok(json!({"approved": 4})), "expect_exit": 1}),
        ),
        scene(
            "approved_down_but_context_ok",
            json!({"approved": status(503), "expect_stdout_contains": "Project context"}),
        ),
        // ---- the card's shapes
        scene(
            "card_all_sections_empty",
            json!({"context": ok(json!({"decisions": [], "risks": [], "facts": [], "glossary": []}))}),
        ),
        scene(
            "card_only_one_section",
            json!({"context": ok(json!({"risks": [{"subject": "s"}]}))}),
        ),
        scene(
            "card_item_missing_fields",
            json!({"context": ok(json!({"decisions": [{}]}))}),
        ),
        scene(
            "card_item_odd_values",
            json!({"context": ok(json!({"facts": [
                {"subject": null, "predicate": 1, "value": 1.0, "kind": true, "confidence": false},
                {"subject": [1, "a", null, true, 2.5], "predicate": {"k": ["v"]}, "value": 1e-7, "kind": 1e22, "confidence": 123_456_789.125},
                {"subject": 0.0001, "predicate": 0.00001, "value": 1e16, "kind": -0.0, "confidence": 100}
            ]}))}),
        ),
        scene(
            "card_section_not_a_list_crashes",
            json!({"context": ok(json!({"decisions": "text"})), "expect_exit": 1}),
        ),
        scene(
            "card_section_object_crashes",
            json!({"context": ok(json!({"risks": {"a": 1}})), "expect_exit": 1}),
        ),
        scene(
            "card_section_number_crashes",
            json!({"context": ok(json!({"facts": 3})), "expect_exit": 1}),
        ),
        scene(
            "card_falsy_sections_are_skipped",
            json!({"context": ok(json!({"decisions": null, "risks": 0, "facts": "", "glossary": {}}))}),
        ),
        scene(
            "card_item_not_object_crashes",
            json!({"context": ok(json!({"decisions": [{"subject": "ok"}, "x"]})), "expect_exit": 1}),
        ),
        scene(
            "card_language_null",
            json!({"context": ok(json!({"language": null}))}),
        ),
        scene(
            "card_language_en",
            json!({"context": ok(json!({"language": "en"})), "expect_stdout_contains": "_Language: en_"}),
        ),
        scene(
            "card_language_number",
            json!({"context": ok(json!({"language": 7}))}),
        ),
        scene(
            "card_language_list",
            json!({"context": ok(json!({"language": ["ko"]}))}),
        ),
        scene(
            "card_extra_unknown_keys",
            json!({"context": ok(json!({"surprise": [1], "decisions": []}))}),
        ),
        scene(
            "card_control_and_unicode_text",
            json!({"context": ok(json!({"facts": [{"subject": "tab\there", "predicate": "nl\nhere", "value": "\u{7f} \u{2028} \u{1F600} \u{10ffff}", "kind": "k", "confidence": "c"}]}))}),
        ),
        // ---- the environment
        scene(
            "recall_max_results_zero_prints_nothing_but_still_records",
            json!({"env": {"RECALL_MAX_RESULTS": "0"}, "expect_requests": 0, "expect_table_files": 1}),
        ),
        scene(
            "recall_max_results_padded_zero",
            json!({"env": {"RECALL_MAX_RESULTS": " 0 "}, "expect_requests": 0}),
        ),
        scene(
            "recall_max_results_five_is_not_off",
            json!({"env": {"RECALL_MAX_RESULTS": "5"}, "expect_requests": 2}),
        ),
        scene(
            "recall_max_results_empty_means_default",
            json!({"env": {"RECALL_MAX_RESULTS": ""}, "expect_requests": 2}),
        ),
        scene(
            "recall_max_results_bad_crashes_before_reading_stdin",
            json!({"env": {"RECALL_MAX_RESULTS": "abc"}, "expect_exit": 1, "expect_table_files": 0}),
        ),
        scene(
            "recall_timeout_bad_crashes",
            json!({"env": {"RECALL_TIMEOUT": "soon"}, "expect_exit": 1}),
        ),
        scene(
            "recall_session_throttle_bad_crashes",
            json!({"env": {"RECALL_SESSION_THROTTLE_SECONDS": "x"}, "expect_exit": 1}),
        ),
        scene(
            "recall_relevance_dist_bad_crashes",
            json!({"env": {"RECALL_RELEVANCE_MAX_DIST": "far"}, "expect_exit": 1}),
        ),
        scene(
            "distill_throttle_bad_crashes",
            json!({"env": {"DISTILL_THROTTLE_MIN": "x"}, "expect_exit": 1}),
        ),
        scene(
            "claude_tool_arg_chars_bad_crashes",
            json!({"env": {"CLAUDE_TOOL_ARG_CHARS": "x"}, "expect_exit": 1}),
        ),
        scene(
            "codex_tool_arg_chars_bad_crashes",
            json!({"env": {"CODEX_TOOL_ARG_CHARS": "x"}, "expect_exit": 1}),
        ),
        scene(
            "gate_stale_days_bad_crashes",
            json!({"env": {"BORING_GATE_STALE_DAYS": "x"}, "expect_exit": 1}),
        ),
        scene(
            "a_bad_knob_crashes_even_for_another_event",
            json!({"stdin": start(json!({"hook_event_name": "Stop"})), "env": {"RECALL_RETRIES": "x"}, "expect_exit": 1}),
        ),
        // ---- the config and the table folder
        scene(
            "config_not_json_with_a_repo",
            json!({"cwd": "repo", "config": "{broken"}),
        ),
        scene("config_not_json_plain_folder", json!({"config": "{broken"})),
        scene(
            "config_is_a_list_crashes",
            json!({"config": [1], "expect_exit": 1}),
        ),
        scene(
            "config_repos_not_a_list_crashes",
            json!({"config": {"repos": 5}, "expect_exit": 1}),
        ),
        scene("config_repos_null", json!({"config": {"repos": null}})),
        scene(
            "table_folder_cannot_be_made_still_prints",
            json!({"home_file": ".cache", "expect_stdout_contains": "Project context", "expect_table_files": 0}),
        ),
    ];
    // Two scenes keep the rule list from sitting in the shared default.
    v.push(scene(
        "rule_matches_by_cwd_not_remote",
        json!({"config": {"repos": [{"match": "-cwd", "origin": "Work", "name": "by-folder"}]}, "cwd": "repo"}),
    ));
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_session_start_answers_like_the_python_hook() {
    // The Python side must start at all: a parity test that compares nothing proves nothing.
    let started = Command::new(python())
        .arg("--version")
        .output()
        .unwrap_or_else(|e| panic!("cannot start python {}: {e}", python()));
    assert!(started.status.success());

    let work = tempfile::tempdir().unwrap();
    let all = scenes();
    let total = all.len();
    let gate = Arc::new(tokio::sync::Semaphore::new(6));
    let mut tasks = Vec::new();
    for s in all {
        let (work, gate) = (work.path().to_owned(), gate.clone());
        tasks.push(tokio::spawn(async move {
            let _permit = gate.acquire().await.unwrap();
            run_scene(s, work).await
        }));
    }
    let mut failures = Vec::new();
    for t in tasks {
        if let Err(f) = t.await.unwrap() {
            failures.push(f);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("PASS session-start parity: {total} of {total} scenes");
}
