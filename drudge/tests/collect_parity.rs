//! `drudge hook codex-distill`, `drudge collect codex|claude` and `drudge collect codex --status`
//! against the Python they replace (C-PORT-S8-3): `agents/codex/distill-session.py`,
//! `agents/codex/collect-sessions.py` and `agents/schedulers/collect-sessions.py`.
//!
//! Each scene builds the same HOME twice — made-up transcripts, markers, queue files, a lock, a
//! vault note, a hermes job list, stub `launchctl` and `crontab` — and runs the Python program and
//! the Rust one against one fake engine. What must be identical: the exit code, stdout, stderr (the
//! free-text tails of exceptions and of the HTTP library aside), the requests the engine got
//! (`/health` and the events, clocks and run ids masked), the event spool, every file left under
//! `~/.cache/boring-distill` (clocks masked), and the lock file as it looked when the collector
//! asked the engine for `/health`.
//!
//! Never the real `~/.codex` or `~/.claude`: every path is under a scene's own HOME.
//! Python is `$HOOK_PARITY_PYTHON` or `python3`; it needs only the standard library.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::case_sensitive_file_extension_comparisons,
    clippy::assigning_clones,
    clippy::return_self_not_must_use,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[path = "collect_parity/codex_hook.rs"]
mod codex_hook;
#[path = "collect_parity/collectors.rs"]
mod collectors;
#[path = "collect_parity/fuzz.rs"]
mod fuzz;

/// Which program a scene runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Prog {
    CodexHook,
    CodexCollect,
    ClaudeCollect,
}

/// A file a scene puts under its HOME, `ago` seconds before the test's clock (`None`: now).
#[derive(Clone)]
pub struct File {
    pub path: String,
    pub body: String,
    pub ago: Option<f64>,
    /// Bytes written instead of `body` (a file that is not UTF-8).
    pub raw: Option<Vec<u8>>,
    /// Permission bits set after writing (a file nobody may read).
    pub mode: Option<u32>,
}

impl File {
    pub fn raw(mut self, bytes: &[u8]) -> Self {
        self.raw = Some(bytes.to_vec());
        self
    }
    pub fn mode(mut self, mode: u32) -> Self {
        self.mode = Some(mode);
        self
    }
}

pub fn file(path: &str, body: &str) -> File {
    File {
        path: path.to_owned(),
        body: body.to_owned(),
        ago: None,
        raw: None,
        mode: None,
    }
}

pub fn aged(path: &str, body: &str, ago: f64) -> File {
    File {
        ago: Some(ago),
        ..file(path, body)
    }
}

#[derive(Clone)]
pub struct Scene {
    pub name: &'static str,
    pub prog: Prog,
    pub args: Vec<&'static str>,
    /// The hook's stdin, with `$HOME` and `$CWD` filled in. Unused by the collectors.
    pub stdin: String,
    pub files: Vec<File>,
    pub env: Vec<(&'static str, String)>,
    pub script: Value,
    pub dead_door: bool,
    /// A git remote for the scene's cwd (the hook asks git who the session belongs to).
    pub remote: Option<&'static str>,
    pub boring_json: Option<String>,
    /// Does `launchctl print` (macOS) / `crontab -l` (Linux) say the host worker is loaded?
    pub host_loaded: bool,
    /// Folders under HOME whose permission bits are set once every file is written.
    pub dir_modes: Vec<(String, u32)>,
}

pub fn scene(name: &'static str, prog: Prog) -> Scene {
    Scene {
        name,
        prog,
        args: Vec::new(),
        stdin: String::new(),
        files: Vec::new(),
        env: Vec::new(),
        script: json!({}),
        dead_door: false,
        remote: None,
        boring_json: None,
        host_loaded: false,
        dir_modes: Vec::new(),
    }
}

impl Scene {
    pub fn args(mut self, a: &[&'static str]) -> Self {
        self.args = a.to_vec();
        self
    }
    pub fn stdin(mut self, s: &str) -> Self {
        self.stdin = s.to_owned();
        self
    }
    pub fn file(mut self, f: File) -> Self {
        self.files.push(f);
        self
    }
    pub fn env(mut self, k: &'static str, v: &str) -> Self {
        self.env.push((k, v.to_owned()));
        self
    }
    pub fn script(mut self, s: Value) -> Self {
        self.script = s;
        self
    }
    pub fn dead_door(mut self) -> Self {
        self.dead_door = true;
        self
    }
    pub fn remote(mut self, r: &'static str) -> Self {
        self.remote = Some(r);
        self
    }
    pub fn boring_json(mut self, s: &str) -> Self {
        self.boring_json = Some(s.to_owned());
        self
    }
    pub fn dir_mode(mut self, path: &str, mode: u32) -> Self {
        self.dir_modes.push((path.to_owned(), mode));
        self
    }
    pub fn host_loaded(mut self) -> Self {
        self.host_loaded = true;
        self
    }
}

/// The fake engine: answers `/health` and `/events` from the scene's script, remembers what it was
/// asked, and copies the collector's lock file each time `/health` is asked for.
#[derive(Clone, Default)]
pub struct Engine {
    script: Arc<Mutex<Map<String, Value>>>,
    seen: Arc<Mutex<Vec<(String, Value)>>>,
    lock_path: Arc<Mutex<Option<PathBuf>>>,
    locks: Arc<Mutex<Vec<Option<String>>>>,
}

async fn answer(State(engine): State<Engine>, uri: Uri, body: Bytes) -> (StatusCode, String) {
    let path = uri.path().to_owned();
    let parsed = serde_json::from_slice::<Value>(&body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()));
    engine.seen.lock().unwrap().push((path.clone(), parsed));
    let key = match path.as_str() {
        "/health" => {
            let lock = engine.lock_path.lock().unwrap().clone();
            let held = lock.and_then(|p| std::fs::read_to_string(p).ok());
            engine.locks.lock().unwrap().push(held);
            // A scene may have another collector take the lock over while this one runs: a lock
            // of a live process (this test's) on another host, so it is not ours to delete.
            let steal = engine
                .script
                .lock()
                .unwrap()
                .get("health")
                .and_then(|h| h.get("steal_lock"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if steal && let Some(p) = engine.lock_path.lock().unwrap().clone() {
                let _ = std::fs::write(
                    p,
                    format!("{}\nother-host\n{:?}\nhost\n", std::process::id(), t0()),
                );
            }
            "health"
        }
        "/events" => "events",
        _ => "",
    };
    let reply = engine
        .script
        .lock()
        .unwrap()
        .get(key)
        .cloned()
        .unwrap_or_else(|| json!({}));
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

pub async fn fake_engine() -> (Engine, String, String) {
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
    (engine, door, dead)
}

/// The test's clock: one whole second, read once, so both sides of a scene see files of the same age.
pub fn t0() -> f64 {
    static T0: OnceLock<f64> = OnceLock::new();
    *T0.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            .floor()
    })
}

fn set_mtime(path: &Path, secs: f64) {
    let whole = secs.trunc();
    let nanos = ((secs - whole) * 1e9).round() as u32;
    let when = std::time::UNIX_EPOCH + Duration::new(whole as u64, nanos);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

pub fn git(dir: &Path, args: &[&str]) {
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

fn make_cwd(work: &Path, scene: &Scene) -> String {
    let base = work.join(format!("{}-cwd", scene.name));
    std::fs::create_dir_all(&base).unwrap();
    if let Some(url) = scene.remote {
        git(&base, &["init", "-q"]);
        git(&base, &["remote", "add", "origin", url]);
    }
    base.canonicalize().unwrap().to_string_lossy().into_owned()
}

/// A pid that has exited (the lock holder that died).
fn dead_pid() -> u32 {
    static PID: OnceLock<u32> = OnceLock::new();
    *PID.get_or_init(|| {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    })
}

fn expand(text: &str, home: &Path, cwd: &str) -> String {
    let mut out = text
        .replace("$HOME", home.to_str().unwrap())
        .replace("$CWD", cwd)
        .replace("$ALIVE_PID", &std::process::id().to_string());
    if out.contains("$DEAD_PID") {
        out = out.replace("$DEAD_PID", &dead_pid().to_string());
    }
    out
}

/// `launchctl` and `crontab` that answer from the scene instead of from this machine.
fn stub_bin(work: &Path) -> PathBuf {
    let dir = work.join("stub-bin");
    if dir.exists() {
        return dir;
    }
    std::fs::create_dir_all(&dir).unwrap();
    for (name, body) in [
        ("launchctl", "#!/bin/sh\nexit \"${STUB_LAUNCHCTL_RC:-1}\"\n"),
        (
            "crontab",
            "#!/bin/sh\n[ -n \"$STUB_CRONTAB_TEXT\" ] && { printf '%s\\n' \"$STUB_CRONTAB_TEXT\"; exit 0; }\nexit 1\n",
        ),
        // `kill -0` that answers with the scene's own words when it has some, and with the shell's
        // own `kill` when it has none.
        (
            "kill",
            "#!/bin/sh\n\
             [ -n \"$STUB_KILL_MSG\" ] && { echo \"$STUB_KILL_MSG\" >&2; exit 1; }\n\
             kill \"$@\"\n",
        ),
        // The real `uname`, after leaving a file where the scene says: the collector asks for
        // its host name between looking at the markers and taking the lock, which is the moment
        // another collector could have finished a session of this batch.
        (
            "uname",
            "#!/bin/sh\n\
             [ -n \"$STUB_UNAME_TOUCH\" ] && : > \"$STUB_UNAME_TOUCH\"\n\
             [ -n \"$STUB_UNAME_REMOVE\" ] && rm -f \"$STUB_UNAME_REMOVE\"\n\
             [ -n \"$STUB_UNAME_LOCK\" ] && { [ -e \"$STUB_UNAME_LOCK\" ] && echo present || echo absent; } > \"$STUB_UNAME_LOCK.seen\"\n\
             exec /usr/bin/uname \"$@\"\n",
        ),
    ] {
        use std::os::unix::fs::PermissionsExt as _;
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// Everything one run left behind.
pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub requests: Vec<(String, Value)>,
    pub spool: Vec<Value>,
    pub files: Map<String, Value>,
    pub locks: Vec<Option<String>>,
}

pub const MASKED: [&str; 7] = [
    "ts",
    "observed_at",
    "observed_timestamp",
    "time_unix_nano",
    "run_id",
    "trace_id",
    "span_id",
];

/// Why the engine could not be reached is the HTTP library's wording, urllib's or reqwest's.
const UNREACHABLE: &str = "drudge /health unreachable:";

pub fn mask_clocks(v: &mut Value) {
    match v {
        Value::Object(o) => {
            for (k, x) in o.iter_mut() {
                if MASKED.contains(&k.as_str()) {
                    *x = Value::String("<masked>".to_owned());
                } else if k == "reason"
                    && x.as_str()
                        .is_some_and(|s| s.starts_with(UNREACHABLE) && !s.contains("HTTP Error"))
                {
                    *x = Value::String(UNREACHABLE.to_owned());
                } else if k == "reason" && x.as_str().is_some_and(|s| s.contains("age=")) {
                    // How long a lock has been held is the test's own clock.
                    static AGE: std::sync::LazyLock<regex::Regex> =
                        std::sync::LazyLock::new(|| regex::Regex::new(r"age=\d+s").unwrap());
                    let s = x.as_str().unwrap_or_default().to_owned();
                    *x = Value::String(AGE.replace_all(&s, "age=<n>s").into_owned());
                } else {
                    mask_clocks(x);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(mask_clocks),
        _ => {}
    }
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

fn collect_files(dir: &Path, prefix: &str, into: &mut Map<String, Value>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<_> = entries.flatten().collect();
    names.sort_by_key(std::fs::DirEntry::file_name);
    for e in names {
        let name = format!("{prefix}{}", e.file_name().to_string_lossy());
        if e.path().is_dir() {
            collect_files(&e.path(), &format!("{name}/"), into);
        } else {
            let body = std::fs::read_to_string(e.path()).unwrap_or_default();
            into.insert(name, Value::String(body));
        }
    }
}

pub fn run_side(
    scene: &Scene,
    engine: &Engine,
    door: &str,
    dead: &str,
    work: &Path,
    cwd: &str,
    python: bool,
) -> Out {
    let side = if python { "py" } else { "rs" };
    let home = work.join(format!("{}-{side}", scene.name));
    std::fs::create_dir_all(&home).unwrap();
    let home = home.canonicalize().unwrap();
    std::fs::write(
        home.join("boring.json"),
        scene.boring_json.clone().unwrap_or_else(|| {
            json!({"repos": [{"match": "acme", "origin": "Company", "name": "acme-tool"}]})
                .to_string()
        }),
    )
    .unwrap();
    for f in &scene.files {
        let path = home.join(&f.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        match &f.raw {
            Some(bytes) => std::fs::write(&path, bytes).unwrap(),
            None => std::fs::write(&path, expand(&f.body, &home, cwd)).unwrap(),
        }
        if let Some(ago) = f.ago {
            set_mtime(&path, t0() - ago);
        }
        if let Some(mode) = f.mode {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }
    for (dir, mode) in &scene.dir_modes {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(home.join(dir), std::fs::Permissions::from_mode(*mode)).unwrap();
    }
    if scene.host_loaded {
        let plist = home.join("Library/LaunchAgents/com.ohmyboring.codex-ingest.plist");
        std::fs::create_dir_all(plist.parent().unwrap()).unwrap();
        std::fs::write(plist, "<plist/>").unwrap();
    }
    let spool = home.join("events.ndjson");
    let root = repo_root();
    let mut cmd = match (scene.prog, python) {
        (Prog::CodexHook, true) => py_cmd(&root.join("agents/codex/distill-session.py")),
        (Prog::CodexCollect, true) => py_cmd(&root.join("agents/codex/collect-sessions.py")),
        (Prog::ClaudeCollect, true) => py_cmd(&root.join("agents/schedulers/collect-sessions.py")),
        (prog, false) => {
            let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
            c.args(match prog {
                Prog::CodexHook => vec!["hook", "codex-distill"],
                Prog::CodexCollect => vec!["collect", "codex"],
                Prog::ClaudeCollect => vec!["collect", "claude"],
            });
            c
        }
    };
    cmd.args(&scene.args);
    let path = format!(
        "{}:{}",
        stub_bin(work).display(),
        std::env::var("PATH").unwrap_or_default()
    );
    cmd.env_clear()
        .env("PATH", path)
        .env("HOME", &home)
        .env("TZ", "Asia/Seoul")
        .env("BORING_DOOR_URL", if scene.dead_door { dead } else { door })
        .env("BORING_EVENT_LOG", &spool)
        .env("BORING_CONFIG", home.join("boring.json"))
        .env("BORING_HOME", &root)
        .env("BORING_VAULT_DIR", home.join("vault"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env(
            "STUB_LAUNCHCTL_RC",
            if scene.host_loaded { "0" } else { "1" },
        )
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if scene.host_loaded {
        cmd.env(
            "STUB_CRONTAB_TEXT",
            "*/20 * * * * run # com.ohmyboring.codex-ingest",
        );
    }
    for (k, v) in &scene.env {
        cmd.env(k, expand(v, &home, cwd));
    }
    *engine.script.lock().unwrap() = scene.script.as_object().unwrap().clone();
    engine.seen.lock().unwrap().clear();
    engine.locks.lock().unwrap().clear();
    *engine.lock_path.lock().unwrap() =
        Some(home.join(".cache/boring-distill/codex-collector.lock"));
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start {} ({side}): {e}", scene.name));
    {
        use std::io::Write as _;
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(expand(&scene.stdin, &home, cwd).as_bytes());
    }
    let out = child.wait_with_output().unwrap();
    for (dir, _) in &scene.dir_modes {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(home.join(dir), std::fs::Permissions::from_mode(0o755));
    }
    let mut requests = engine.seen.lock().unwrap().clone();
    for (_, body) in &mut requests {
        mask_clocks(body);
    }
    let mut files = Map::new();
    collect_files(&home.join(".cache/boring-distill"), "", &mut files);
    let home_text = home.to_str().unwrap();
    let hide = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace(home_text, "<HOME>");
    let locks = engine.locks.lock().unwrap().clone();
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: hide(&out.stdout),
        stderr: hide(&out.stderr),
        requests,
        spool: read_jsonl(&spool),
        files,
        locks,
    }
}

/// The Python to run, as an absolute path, found once with the test process's own PATH. A scene
/// may set the child's PATH to nothing at all (no `kill`, say); on Linux a bare `python3` is looked
/// up in the child's PATH, so it must not be left to be.
fn python_path() -> &'static PathBuf {
    static PY: OnceLock<PathBuf> = OnceLock::new();
    PY.get_or_init(|| {
        let wanted = std::env::var("HOOK_PARITY_PYTHON").unwrap_or_else(|_| "python3".to_owned());
        if wanted.contains('/') {
            return PathBuf::from(wanted);
        }
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(&wanted))
            .find(|p| p.is_file())
            .unwrap_or_else(|| panic!("no {wanted} on PATH; set HOOK_PARITY_PYTHON"))
    })
}

fn py_cmd(script: &Path) -> Command {
    let mut c = Command::new(python_path());
    c.arg(script);
    c
}

/// Free-text tails that name the library or the interpreter, not the program, are not compared.
pub fn stderr_shape(text: &str) -> Vec<String> {
    let clock = regex::Regex::new(r"\(\d+:\d+\)").unwrap();
    let age = regex::Regex::new(r"age=\d+s").unwrap();
    text.lines()
        .map(|l| {
            if l.starts_with("Traceback") {
                "<crash>".to_owned()
            } else {
                l.to_owned()
            }
        })
        .filter(|l| {
            // Rust counts a line it cannot read and says so; Python skips it in silence. The
            // difference is taken out here and asserted by `unreadable_lines_are_counted_in_rust`.
            !(l.contains("] skipped ") && l.ends_with("unreadable transcript line(s)"))
                && !(l.starts_with("  ")
                    || l.starts_with("AttributeError")
                    || l.starts_with("TypeError")
                    || l.starts_with("ValueError")
                    || l.starts_with("UnicodeDecodeError")
                    || l.starts_with("json.decoder")
                    || l.starts_with("File "))
        })
        .map(|l| {
            let l = clock.replace_all(&l, "(L:C)").into_owned();
            // The age of a lock is seconds that passed between two clock reads.
            let l = age.replace_all(&l, "age=<n>s").into_owned();
            // Python dies with a traceback; Rust says so in one line.
            if [
                "[omb-distill-codex] crashed",
                "[omb-distill-codex] import failed",
                "[omb-distill] import failed",
                "[codex-collect] crashed",
                "[claude-collect] crashed",
            ]
            .iter()
            .any(|head| l.starts_with(head))
            {
                return "<crash>".to_owned();
            }
            // The wording of a JSON error is the library's.
            if let Some(at) = l.find(".jsonl: ")
                && l.starts_with("[codex-collect] malformed transcript header")
            {
                return l[..at + 7].to_owned();
            }
            for tag in [
                "[omb-distill-codex] invalid stdin JSON",
                "[event-log] write failed",
            ] {
                if l.starts_with(tag) {
                    return tag.to_owned();
                }
            }
            for head in [
                "[event-log] DB sink failed:",
                "[codex-collect] write door closed: drudge /health unreachable:",
                "[claude-collect] write door closed: drudge /health unreachable:",
            ] {
                if l.starts_with(head) && !l.contains("HTTP Error") {
                    return head.to_owned();
                }
            }
            l
        })
        .collect()
}

/// The files under `~/.cache/boring-distill`, clocks masked.
pub fn masked_files(files: &Map<String, Value>) -> Value {
    let enq = regex::Regex::new(r#""enqueued_at": [0-9.e+-]+"#).unwrap();
    let mut out = Map::new();
    for (name, body) in files {
        let text = body.as_str().unwrap_or_default();
        let masked = if name.ends_with(".json") {
            enq.replace(text, r#""enqueued_at": <clock>"#).into_owned()
        } else if (name.ends_with(".ts") || name.ends_with(".pending"))
            && text.parse::<f64>().is_ok()
        {
            "<clock>".to_owned()
        } else if name.ends_with(".retry") || name.ends_with(".dead") {
            text.lines().skip(1).collect::<Vec<_>>().join("\n")
        } else {
            text.to_owned()
        };
        out.insert(name.clone(), Value::String(masked));
    }
    Value::Object(out)
}

/// A lock file with the process and the clock taken out: `pid`, host, started, owner.
fn lock_shape(held: Option<&String>) -> String {
    let Some(text) = held else {
        return "<no lock>".to_owned();
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let started_is_a_float = lines.get(2).is_some_and(|s| s.parse::<f64>().is_ok());
    format!(
        "lines={} pid_is_int={} host={:?} started_is_float={} owner={:?} ends_with_newline={}",
        lines.len(),
        lines.first().is_some_and(|s| s.parse::<u32>().is_ok()),
        lines.get(1),
        started_is_a_float,
        lines.get(3),
        text.ends_with('\n')
    )
}

pub fn compare(py: &Out, rs: &Out) -> Vec<String> {
    let mut diffs = Vec::new();
    if py.code != rs.code {
        diffs.push(format!("exit py={} rs={}", py.code, rs.code));
    }
    if py.stdout != rs.stdout {
        diffs.push(format!(
            "stdout\n  py: {:?}\n  rs: {:?}",
            py.stdout, rs.stdout
        ));
    }
    if stderr_shape(&py.stderr) != stderr_shape(&rs.stderr) {
        diffs.push(format!(
            "stderr\n  py: {:?}\n  rs: {:?}",
            stderr_shape(&py.stderr),
            stderr_shape(&rs.stderr)
        ));
    }
    if py.requests != rs.requests {
        diffs.push(format!(
            "requests\n  py: {:?}\n  rs: {:?}",
            py.requests, rs.requests
        ));
    }
    if py.spool != rs.spool {
        diffs.push(format!("spool\n  py: {:?}\n  rs: {:?}", py.spool, rs.spool));
    }
    let shapes = |o: &Out| {
        o.locks
            .iter()
            .map(|l| lock_shape(l.as_ref()))
            .collect::<Vec<_>>()
    };
    if shapes(py) != shapes(rs) {
        diffs.push(format!(
            "lock file while running\n  py: {:?}\n  rs: {:?}",
            shapes(py),
            shapes(rs)
        ));
    }
    let (pf, rf) = (masked_files(&py.files), masked_files(&rs.files));
    if pf != rf {
        let (pm, rm) = (pf.as_object().unwrap(), rf.as_object().unwrap());
        for name in pm.keys().chain(rm.keys()) {
            let (a, b) = (pm.get(name), rm.get(name));
            if a != b {
                let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_owned);
                let tail = |t: Option<String>, from: usize| {
                    t.map_or_else(
                        || "<absent>".to_owned(),
                        |t| t.chars().skip(from).take(80).collect::<String>(),
                    )
                };
                let (ta, tb) = (text(a), text(b));
                let at = match (&ta, &tb) {
                    (Some(x), Some(y)) => {
                        x.chars().zip(y.chars()).take_while(|(p, q)| p == q).count()
                    }
                    _ => 0,
                };
                diffs.push(format!(
                    "file {name} differs at char {at}\n  py: {:?}\n  rs: {:?}",
                    tail(ta, at.saturating_sub(10)),
                    tail(tb, at.saturating_sub(10))
                ));
            }
        }
    }
    diffs
}

pub async fn both(
    scene: &Scene,
    engine: &Engine,
    door: &str,
    dead: &str,
    work: &Path,
) -> (Out, Out) {
    let cwd = make_cwd(work, scene);
    let run = |python: bool| {
        let (scene, engine, door, dead, wp, cwd) = (
            scene.clone(),
            engine.clone(),
            door.to_owned(),
            dead.to_owned(),
            work.to_owned(),
            cwd.clone(),
        );
        tokio::task::spawn_blocking(move || {
            run_side(&scene, &engine, &door, &dead, &wp, &cwd, python)
        })
    };
    let py = run(true).await.unwrap();
    let rs = run(false).await.unwrap();
    (py, rs)
}

/// Both sides of every scene, in the scenes' own order. Scenes are independent (each has a HOME of
/// its own), so they run on several workers at once, each with a fake engine of its own, because
/// an engine holds the script and the requests of the scene that is running on it.
/// `COLLECT_PARITY_JOBS` sets the workers (default 8).
pub async fn run_all(all: Vec<Scene>) -> Vec<(Scene, Out, Out)> {
    let jobs: usize = std::env::var("COLLECT_PARITY_JOBS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8)
        .max(1);
    let mut queues: Vec<Vec<(usize, Scene)>> = (0..jobs).map(|_| Vec::new()).collect();
    for (i, scene) in all.into_iter().enumerate() {
        queues[i % jobs].push((i, scene));
    }
    let mut tasks = Vec::new();
    for queue in queues.into_iter().filter(|q| !q.is_empty()) {
        tasks.push(tokio::spawn(async move {
            let (engine, door, dead) = fake_engine().await;
            let work = tempfile::tempdir().unwrap();
            let mut done = Vec::new();
            for (i, scene) in queue {
                let (py, rs) = both(&scene, &engine, &door, &dead, work.path()).await;
                done.push((i, scene, py, rs));
            }
            done
        }));
    }
    let mut all_done = Vec::new();
    for t in tasks {
        all_done.extend(t.await.unwrap());
    }
    all_done.sort_by_key(|(i, ..)| *i);
    all_done
        .into_iter()
        .map(|(_, scene, py, rs)| (scene, py, rs))
        .collect()
}

/// Run every scene on both sides and fail with the differences of each scene that has any.
pub async fn check(all: Vec<Scene>) {
    let mut failures = Vec::new();
    let mut passed = 0;
    for (scene, py, rs) in run_all(all).await {
        let diffs = compare(&py, &rs);
        if diffs.is_empty() {
            passed += 1;
            println!(
                "PASS {:46} exit {} files {} requests {} spool {} stdout {}B",
                scene.name,
                rs.code,
                rs.files.len(),
                rs.requests.len(),
                rs.spool.len(),
                rs.stdout.len()
            );
        } else {
            failures.push(format!("FAIL {}\n{}", scene.name, diffs.join("\n")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("PASS {passed} scenes equal");
}
