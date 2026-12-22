//! The four event probes doctor runs, `drudge events …` against `src/ohmyboring/adapters/events.py`,
//! same input, same answer.
//!
//! Both sides get the same environment, the same fake engine (an axum server started here) and the
//! same fake `gh` (a shell script). Compared: stdout bytes, exit code, every request the engine
//! received (method, path and query, body, whether a content-type rode along), the spool file the
//! run left, the `gh` calls it made, and stderr by its line tags (the tail of a transport error
//! names the HTTP library's own wording). Timestamps a run stamps itself are blanked first.
//!
//! Python is `$EVENTS_PARITY_PYTHON` or the first `python3` on PATH. A python that cannot start is
//! a red test, not a skip: a parity test that quietly compares nothing proves nothing.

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
use chrono::{Duration, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

type Seen = (String, String, String, bool);

#[derive(Clone, Default)]
struct Engine {
    /// (status, body) for POST and for GET; `None` = 200 with `{}`
    post: Arc<Mutex<Option<(u16, String)>>>,
    get: Arc<Mutex<Option<(u16, String)>>>,
    /// a GET answered with these bytes as they are (200), for a body that is not text
    get_raw: Arc<Mutex<Option<Vec<u8>>>>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

async fn engine_answer(
    State(engine): State<Engine>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Vec<u8>) {
    engine.seen.lock().unwrap().push((
        method.to_string(),
        uri.path_and_query()
            .map(ToString::to_string)
            .unwrap_or_default(),
        String::from_utf8_lossy(&body).into_owned(),
        headers.contains_key("content-type"),
    ));
    if method != Method::POST
        && let Some(raw) = engine.get_raw.lock().unwrap().clone()
    {
        return (StatusCode::OK, raw);
    }
    let scripted = if method == Method::POST {
        engine.post.lock().unwrap().clone()
    } else {
        engine.get.lock().unwrap().clone()
    };
    let (status, text) = scripted.unwrap_or((200, "{}".to_owned()));
    (StatusCode::from_u16(status).unwrap(), text.into_bytes())
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn dead_url() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", l.local_addr().unwrap())
}

fn python() -> PathBuf {
    if let Ok(p) = std::env::var("EVENTS_PARITY_PYTHON") {
        return PathBuf::from(p);
    }
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':')
        .map(|d| Path::new(d).join("python3"))
        .find(|p| p.is_file())
        .expect("no python3 on PATH — a parity test with nothing to compare against must fail")
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

struct Run {
    stdout: String,
    code: i32,
    stderr_tags: Vec<String>,
    seen: Vec<Seen>,
    spool: String,
    gh_log: String,
}

/// What a case hands both sides.
#[derive(Clone, Default)]
struct Spec {
    /// flags after the program (python) / after `events` (rust), kept apart because the spellings differ
    py_args: Vec<String>,
    rs_args: Vec<String>,
    env: Vec<(String, String)>,
    /// spool file content before the run
    spool_before: Option<String>,
    /// fake `gh` files: (file name, content) written into its fixture dir
    gh_files: Vec<(String, String)>,
    /// `true` = a `gh` is on PATH
    gh: bool,
    post: Option<(u16, String)>,
    get: Option<(u16, String)>,
    get_raw: Option<Vec<u8>>,
}

fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

const FAKE_GH: &str = r#"#!/bin/sh
printf '%s\n' "$*" >>"$GH_LOG"
case "$2" in
  *workflows/ci.yml/runs*)
    if [ -f "$GH_DIR/runs.rc" ]; then cat "$GH_DIR/runs.err" >&2; exit "$(cat "$GH_DIR/runs.rc")"; fi
    cat "$GH_DIR/runs.json" ;;
  *actions/runs/*/jobs)
    id="${2#*actions/runs/}"; id="${id%/jobs}"
    if [ -f "$GH_DIR/jobs-$id.rc" ]; then cat "$GH_DIR/jobs-$id.err" >&2; exit "$(cat "$GH_DIR/jobs-$id.rc")"; fi
    cat "$GH_DIR/jobs-$id.json" ;;
  *) echo "fake gh: unmodelled call: $*" >&2; exit 9 ;;
esac
"#;

fn blank_times(text: &str) -> String {
    let ts = regex::Regex::new(r#""(ts|observed_timestamp)": "[^"]*""#).unwrap();
    let nano = regex::Regex::new(r#""time_unix_nano": \d+"#).unwrap();
    nano.replace_all(
        &ts.replace_all(text, r#""$1": "T""#),
        r#""time_unix_nano": N"#,
    )
    .into_owned()
}

fn tags(stderr: &str) -> Vec<String> {
    let mut found: Vec<String> = stderr
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            [
                "[event-log] DB sink failed",
                "[event-log] DB read failed",
                "[event-log] write failed",
            ]
            .iter()
            .find(|t| l.starts_with(**t))
            .map_or_else(|| "other".to_owned(), |t| (*t).to_owned())
        })
        .collect();
    // a Python traceback is many lines, the engine's refusal one
    found.dedup();
    found
}

fn run_side(world: &Path, spec: &Spec, engine: &Engine, url: &str, python_side: bool) -> Run {
    let spool = world.join("log/events.ndjson");
    let _ = std::fs::remove_dir_all(world.join("log"));
    std::fs::create_dir_all(world.join("log")).unwrap();
    if let Some(before) = &spec.spool_before {
        std::fs::write(&spool, before).unwrap();
    }
    let gh_dir = world.join("gh");
    let _ = std::fs::remove_dir_all(&gh_dir);
    std::fs::create_dir_all(&gh_dir).unwrap();
    for (name, content) in &spec.gh_files {
        std::fs::write(gh_dir.join(name), content).unwrap();
    }
    let gh_log = world.join("gh.log");
    let _ = std::fs::remove_file(&gh_log);
    let bin = world.join("bin");
    let nobin = world.join("nobin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&nobin).unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        let gh = bin.join("gh");
        std::fs::write(&gh, FAKE_GH).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    engine.post.lock().unwrap().clone_from(&spec.post);
    engine.get.lock().unwrap().clone_from(&spec.get);
    engine.get_raw.lock().unwrap().clone_from(&spec.get_raw);
    engine.seen.lock().unwrap().clear();

    let path = if spec.gh {
        format!("{}:/usr/bin:/bin", bin.display())
    } else {
        nobin.display().to_string()
    };
    let mut cmd = if python_side {
        let mut c = Command::new(python());
        c.arg(root().join("src/ohmyboring/adapters/events.py"))
            .args(&spec.py_args);
        c
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_drudge"));
        c.arg("events").args(&spec.rs_args);
        c
    };
    cmd.env_clear()
        .current_dir(world)
        .env("PATH", path)
        .env("HOME", world.join("home"))
        .env("BORING_EVENT_LOG", &spool)
        .env("BORING_EVENT_SINK_URL", format!("{url}/events"))
        .env("GH_LOG", &gh_log)
        .env("GH_DIR", &gh_dir);
    for (k, v) in &spec.env {
        if v == "<unset>" {
            cmd.env_remove(k);
        } else {
            cmd.env(k, v);
        }
    }
    let out = cmd.output().unwrap();
    Run {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        code: out.status.code().unwrap_or(-1),
        stderr_tags: tags(&String::from_utf8_lossy(&out.stderr)),
        seen: engine
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(m, p, b, c)| (m.clone(), p.clone(), blank_times(b), *c))
            .collect(),
        spool: blank_times(&std::fs::read_to_string(&spool).unwrap_or_default())
            .replace(&world.display().to_string(), "<W>"),
        gh_log: std::fs::read_to_string(&gh_log).unwrap_or_default(),
    }
}

fn diff(py: &Run, rs: &Run, world: &Path) -> Vec<String> {
    let w = world.display().to_string();
    let mut diffs = Vec::new();
    if py.stdout.replace(&w, "<W>") != rs.stdout.replace(&w, "<W>") {
        diffs.push(format!(
            "stdout\n  py: {:?}\n  rs: {:?}",
            py.stdout, rs.stdout
        ));
    }
    if py.code != rs.code {
        diffs.push(format!("exit py={} rs={}", py.code, rs.code));
    }
    if py.seen != rs.seen {
        diffs.push(format!(
            "engine requests\n  py: {:?}\n  rs: {:?}",
            py.seen, rs.seen
        ));
    }
    if py.spool != rs.spool {
        diffs.push(format!("spool\n  py: {:?}\n  rs: {:?}", py.spool, rs.spool));
    }
    if py.gh_log != rs.gh_log {
        diffs.push(format!(
            "gh calls\n  py: {:?}\n  rs: {:?}",
            py.gh_log, rs.gh_log
        ));
    }
    if py.stderr_tags != rs.stderr_tags {
        diffs.push(format!(
            "stderr tags\n  py: {:?}\n  rs: {:?}",
            py.stderr_tags, rs.stderr_tags
        ));
    }
    diffs
}

struct Harness {
    work: tempfile::TempDir,
    engine: Engine,
    url: String,
}

impl Harness {
    async fn new() -> Self {
        let engine = Engine::default();
        let url = serve(
            Router::new()
                .fallback(engine_answer)
                .with_state(engine.clone()),
        )
        .await;
        Self {
            work: tempfile::tempdir().unwrap(),
            engine,
            url,
        }
    }

    /// Runs one case on both sides; `Err` = the differences.
    async fn compare(&self, name: &str, spec: &Spec) -> Result<(Run, Run), String> {
        let world = self.work.path().join(name.replace(' ', "_"));
        std::fs::create_dir_all(world.join("home")).unwrap();
        let world = world.canonicalize().unwrap();
        let url = if spec.env.iter().any(|(k, v)| k == "ENGINE" && v == "dead") {
            dead_url()
        } else {
            self.url.clone()
        };
        let mut spec = spec.clone();
        spec.env.retain(|(k, _)| k != "ENGINE");
        let side = |python_side: bool| {
            let (world, spec, engine, url) = (
                world.clone(),
                spec.clone(),
                self.engine.clone(),
                url.clone(),
            );
            tokio::task::spawn_blocking(move || run_side(&world, &spec, &engine, &url, python_side))
        };
        let py = side(true).await.unwrap();
        let rs = side(false).await.unwrap();
        let diffs = diff(&py, &rs, &world);
        if diffs.is_empty() {
            Ok((py, rs))
        } else {
            Err(format!("FAIL {name}\n{}", diffs.join("\n")))
        }
    }
}

impl Harness {
    /// A case where Rust deliberately is not Python (C-DOCTOR-D4): Python still reads the spool in
    /// place of an engine it could not read (or raises, exit 1); Rust says "cannot measure" — exit 2,
    /// nothing on stdout, and never the spool's rows. `Err` = either side left its column.
    async fn compare_intended(&self, name: &str, spec: &Spec) -> Result<(), String> {
        let world = self.work.path().join(name.replace(' ', "_"));
        std::fs::create_dir_all(world.join("home")).unwrap();
        let world = world.canonicalize().unwrap();
        let url = if spec.env.iter().any(|(k, v)| k == "ENGINE" && v == "dead") {
            dead_url()
        } else {
            self.url.clone()
        };
        let mut spec = spec.clone();
        spec.env.retain(|(k, _)| k != "ENGINE");
        let side = |python_side: bool| {
            let (world, spec, engine, url) = (
                world.clone(),
                spec.clone(),
                self.engine.clone(),
                url.clone(),
            );
            tokio::task::spawn_blocking(move || run_side(&world, &spec, &engine, &url, python_side))
        };
        let py = side(true).await.unwrap();
        let rs = side(false).await.unwrap();
        let mut bad = Vec::new();
        if py.code != 1 {
            bad.push(format!("old (python) exit {} — the table says 1", py.code));
        }
        if rs.code != 2 || !rs.stdout.is_empty() {
            bad.push(format!(
                "after (rust) exit {} stdout {:?} — wanted exit 2 and no stdout",
                rs.code, rs.stdout
            ));
        }
        if bad.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "FAIL (intended difference) {name}\n{}",
                bad.join("\n")
            ))
        }
    }
}

/// The d4 scenes where Rust is not Python on purpose: engine unreadable, so no spool read in its
/// place (old = Python, before = trunk Rust, which copied Python; after = rc 2, "cannot measure").
const D4_INTENDED: &[&str] = &[
    "engine-refuses-falls-back-to-the-spool",
    "engine-down-falls-back-to-the-spool",
    "engine-reply-not-json-falls-back",
    "engine-entries-not-a-list-falls-back",
    "sink-timeout-nan-raises-instead-of-reading-the-spool",
    "sink-timeout-negative-raises",
    "sink-timeout-infinite-raises",
    "sink-timeout-ten-billion-seconds-raises",
    "sink-timeout-first-overflowing-float-raises",
    "sink-timeout-zero-warns-and-reads-the-spool",
    "sink-timeout-negative-zero-warns-and-reads-the-spool",
    "engine-reply-not-utf8-raises-instead-of-reading-the-spool",
    "engine-reply-not-utf8-with-timeout-zero-reads-the-spool",
    "engine-reply-not-utf8-with-negative-zero-reads-the-spool",
];

fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

// ───────────────────────── --record ─────────────────────────

fn record_spec(extra: &[&str], envs: &[(&str, &str)]) -> Spec {
    let mut py = strs(&["--record", "doctor", "readiness", "ok"]);
    let mut rs = strs(&["record", "doctor", "readiness", "ok"]);
    for f in extra {
        py.extend(strs(&["--field", f]));
        rs.extend(strs(&["--field", f]));
    }
    Spec {
        py_args: py,
        rs_args: rs,
        env: env(envs),
        ..Spec::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn record_writes_the_row_events_py_writes() {
    let h = Harness::new().await;
    let spool = [("BORING_EVENT_SINK", "spool")];
    let both = [("BORING_EVENT_SINK", "both")];
    let down_500 = Spec {
        post: Some((500, "{}".to_owned())),
        ..record_spec(&["strict=1"], &[("BORING_EVENT_SINK", "db")])
    };
    let cases: Vec<(&str, Spec)> = vec![
        ("no-fields-spool", record_spec(&[], &spool)),
        (
            "doctor-shaped-fields",
            record_spec(
                &[
                    "run_id=doctor-20261210T081500-4242",
                    "strict=1",
                    "duration_s=12",
                    "failed_env=0",
                    "drudge_down=0",
                ],
                &spool,
            ),
        ),
        (
            "every-field-kind",
            record_spec(
                &[
                    "i=-3",
                    "f=1.5",
                    "t=true",
                    "n=null",
                    "s=plain text",
                    "e=",
                    "sp=   ",
                    "l=[1, \"a\", null]",
                    "o={\"b\": 2, \"a\": {\"z\": [true]}}",
                    "q=\"quoted\"",
                    "u=한글 ✓",
                    "big=12345678901234567890",
                    "lead= 7 ",
                ],
                &spool,
            ),
        ),
        (
            "session-id-defaults-run-id",
            record_spec(&["session_id=abc-123", "x=1"], &spool),
        ),
        (
            "session-id-falsy-gives-no-run-id",
            record_spec(&["session_id=", "x=1"], &spool),
        ),
        (
            "explicit-run-id-wins-and-numeric-run-key",
            record_spec(&["run_id=77", "session_id=abc"], &spool),
        ),
        (
            "duplicate-key-last-value-first-place",
            record_spec(&["a=1", "b=2", "a=3"], &spool),
        ),
        (
            "ts-field-takes-the-row-ts",
            record_spec(&["ts=\"2020-01-01T00:00:00+00:00\"", "k=v"], &spool),
        ),
        (
            "db-engine-takes-it",
            record_spec(&["k=v", "n=2"], &[("BORING_EVENT_SINK", "db")]),
        ),
        (
            "malformed-sink-timeout-is-a-value-error-on-db",
            record_spec(
                &["k=v"],
                &[
                    ("BORING_EVENT_SINK", "db"),
                    ("BORING_EVENT_SINK_TIMEOUT", "soon"),
                ],
            ),
        ),
        (
            "malformed-sink-timeout-is-never-read-on-spool",
            record_spec(
                &["k=v"],
                &[
                    ("BORING_EVENT_SINK", "spool"),
                    ("BORING_EVENT_SINK_TIMEOUT", "soon"),
                ],
            ),
        ),
        ("db-engine-refuses-500-spools-it", down_500),
        ("both-posts-and-spools", record_spec(&["k=v"], &both)),
        (
            "db-engine-down-spools-it",
            record_spec(&["k=v"], &[("BORING_EVENT_SINK", "db"), ("ENGINE", "dead")]),
        ),
        (
            "spool-off-and-engine-refuses-leaves-nothing",
            Spec {
                post: Some((503, "{}".to_owned())),
                ..record_spec(
                    &["k=v"],
                    &[("BORING_EVENT_SINK", "db"), ("BORING_EVENT_SPOOL", "off")],
                )
            },
        ),
        (
            "spool-always-with-engine-up",
            record_spec(
                &["k=v"],
                &[
                    ("BORING_EVENT_SINK", "db"),
                    ("BORING_EVENT_SPOOL", "always"),
                ],
            ),
        ),
        (
            "legacy-mirror-off-means-spool",
            record_spec(&["k=v"], &[("BORING_EVENT_DB_MIRROR", "off")]),
        ),
        (
            "explicit-sink-url-unset-uses-the-door",
            Spec {
                env: env(&[
                    ("BORING_EVENT_SINK_URL", "<unset>"),
                    ("BORING_DOOR_URL", "http://127.0.0.1:1"),
                ]),
                ..record_spec(&["k=v"], &[])
            },
        ),
        (
            "field-named-like-a-positional-is-refused",
            record_spec(&["status=bad"], &spool),
        ),
        (
            "field-without-equals-is-a-usage-error",
            record_spec(&["novalue"], &spool),
        ),
        (
            "field-with-empty-key-is-a-usage-error",
            record_spec(&[" =1"], &spool),
        ),
        (
            "spool-dir-cannot-be-made",
            Spec {
                env: env(&[
                    ("BORING_EVENT_SINK", "spool"),
                    ("BORING_EVENT_LOG", "/dev/null/sub/e.ndjson"),
                ]),
                ..record_spec(&["k=v"], &[])
            },
        ),
    ];
    let mut failures = Vec::new();
    let mut count = 0;
    for (name, spec) in &cases {
        match h.compare(name, spec).await {
            Ok(_) => count += 1,
            Err(why) => failures.push(why),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("PASS events parity record: {count} cases");
}

// ───────────────────────── --recent-resolution-failures ─────────────────────────

fn ago(hours: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let micros = (hours * 3_600_000_000.0) as i64;
    (Utc::now() - Duration::microseconds(micros)).to_rfc3339_opts(SecondsFormat::Micros, false)
}

fn row(session: Option<&str>, resolution: &str, status: &str, hours_ago: f64) -> Value {
    let mut v = json!({
        "event": "distill_resolution", "ts": ago(hours_ago), "resolution": resolution,
        "status": status, "remember_status": "stored", "missing_fields": ["claims", "why"],
    });
    if let Some(s) = session {
        v["session_id"] = json!(s);
    }
    v
}

fn spool_of(rows: &[Value]) -> String {
    use std::fmt::Write as _;
    rows.iter().fold(String::new(), |mut s, r| {
        let _ = writeln!(s, "{r}");
        s
    })
}

fn engine_of(rows: &[Value]) -> (u16, String) {
    // the engine lists newest first; events.py reverses it
    let entries: Vec<Value> = rows
        .iter()
        .rev()
        .map(|r| json!({"attributes": r}))
        .collect();
    (200, json!({"entries": entries}).to_string())
}

fn resolution_spec(args: &[&str], rows: &[Value], via_engine: bool, envs: &[(&str, &str)]) -> Spec {
    let mut py = strs(&["--recent-resolution-failures"]);
    let mut rs = strs(&["recent-resolution-failures"]);
    py.extend(strs(args));
    rs.extend(strs(args));
    let mut spec = Spec {
        py_args: py,
        rs_args: rs,
        env: env(envs),
        ..Spec::default()
    };
    if via_engine {
        spec.get = Some(engine_of(rows));
        spec.env.push(("BORING_EVENT_SINK".into(), "db".into()));
    } else {
        spec.spool_before = Some(spool_of(rows));
        spec.env.push(("BORING_EVENT_SINK".into(), "spool".into()));
    }
    spec
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recent_resolution_failures_read_like_events_py() {
    let h = Harness::new().await;
    let failing = |s: &str, hours: f64| row(Some(s), "r", "failed", hours);
    let fine = |s: &str, hours: f64| row(Some(s), "r", "ok", hours);
    let many: Vec<Value> = (1..=6)
        .map(|i| failing(&format!("s{i}"), f64::from(i)))
        .collect();
    let mut verifier = row(Some("v1"), "r", "ok", 1.0);
    verifier["verifier_status"] = json!("failed");
    let mut other_kind = failing("k1", 1.0);
    other_kind["event"] = json!("session_end");
    let mut no_ts = failing("nots", 1.0);
    no_ts.as_object_mut().unwrap().remove("ts");
    let mut bad_ts = failing("badts", 1.0);
    bad_ts["ts"] = json!("yesterday-ish");
    let mut run_id_only = failing("x", 1.0);
    run_id_only.as_object_mut().unwrap().remove("session_id");
    run_id_only["run_id"] = json!("run-9");
    let mut string_missing = failing("ms", 1.0);
    string_missing["missing_fields"] = json!("ab");
    let mut absent_missing = failing("am", 1.0);
    absent_missing
        .as_object_mut()
        .unwrap()
        .remove("missing_fields");
    let mut numeric_session = failing("n", 1.0);
    numeric_session["session_id"] = json!(42);
    let mut bad_missing = failing("bm", 1.0);
    bad_missing["missing_fields"] = json!([1, 2]);
    let mut z_ts = failing("z", 1.0);
    z_ts["ts"] = json!(ago(1.0).replace("+00:00", "Z"));
    let mut naive_ts = failing("naive", 1.0);
    naive_ts["ts"] = json!(ago(1.0).replace("+00:00", ""));

    let cases: Vec<(&str, Spec)> = vec![
        (
            "malformed-sink-timeout-is-a-value-error-on-the-engine-read",
            resolution_spec(&[], &[failing("s1", 1.0)], true, &[("BORING_EVENT_SINK_TIMEOUT", "soon")]),
        ),
        (
            "malformed-sink-timeout-is-never-read-on-the-spool",
            resolution_spec(&[], &[failing("s1", 1.0)], false, &[("BORING_EVENT_SINK_TIMEOUT", "soon")]),
        ),
        ("engine-no-rows-zero", resolution_spec(&[], &[], true, &[])),
        ("spool-no-file-zero", resolution_spec(&[], &[], false, &[])),
        ("engine-one-failure", resolution_spec(&[], &[failing("s1", 1.0)], true, &[])),
        ("spool-one-failure", resolution_spec(&[], &[failing("s1", 1.0)], false, &[])),
        (
            "default-keeps-the-newest-three",
            resolution_spec(&[], &many, true, &[]),
        ),
        ("max-one", resolution_spec(&["--max", "1"], &many, true, &[])),
        ("max-zero-is-everything", resolution_spec(&["--max", "0"], &many, true, &[])),
        ("max-negative-drops-from-the-front", resolution_spec(&["--max", "-2"], &many, true, &[])),
        ("max-larger-than-the-list", resolution_spec(&["--max", "50"], &many, false, &[])),
        (
            "hours-window-drops-the-old",
            resolution_spec(&["--hours", "2"], &[failing("old", 5.0), failing("new", 1.0)], true, &[]),
        ),
        (
            "hours-from-env",
            resolution_spec(&[], &[failing("old", 5.0), failing("new", 1.0)], true, &[("BORING_EVENT_RECENT_HOURS", "3")]),
        ),
        (
            "default-hours-is-a-day",
            resolution_spec(&[], &[failing("old", 30.0), failing("new", 23.0)], false, &[]),
        ),
        (
            "bad-hours-env-fails",
            resolution_spec(&[], &[failing("s", 1.0)], false, &[("BORING_EVENT_RECENT_HOURS", "soon")]),
        ),
        (
            "later-ok-for-the-same-session-and-resolution-clears-it",
            resolution_spec(&[], &[failing("s1", 3.0), fine("s1", 1.0)], true, &[]),
        ),
        (
            "later-failure-after-an-ok-is-newest",
            resolution_spec(&[], &[fine("s1", 3.0), failing("s1", 1.0)], true, &[]),
        ),
        (
            "same-session-other-resolution-is-its-own-key",
            resolution_spec(&[], &[failing("s1", 3.0), row(Some("s1"), "other", "ok", 1.0)], false, &[]),
        ),
        (
            "anonymous-failures-never-clear",
            resolution_spec(&[], &[row(None, "r", "failed", 3.0), row(None, "r", "ok", 1.0)], true, &[]),
        ),
        ("run-id-names-the-session", resolution_spec(&[], &[run_id_only], false, &[])),
        ("verifier-status-failed-counts", resolution_spec(&[], &[verifier], true, &[])),
        ("other-event-kinds-are-ignored", resolution_spec(&[], &[other_kind], true, &[])),
        ("no-ts-is-kept-despite-the-window", resolution_spec(&["--hours", "1"], &[no_ts], false, &[])),
        ("unparseable-ts-is-kept", resolution_spec(&["--hours", "1"], &[bad_ts], false, &[])),
        ("z-suffix-and-naive-ts", resolution_spec(&["--hours", "2"], &[z_ts, naive_ts], false, &[])),
        ("missing-fields-as-a-string", resolution_spec(&[], &[string_missing], false, &[])),
        ("missing-fields-absent", resolution_spec(&[], &[absent_missing], false, &[])),
        ("numeric-session-id-prints-as-text", resolution_spec(&[], &[numeric_session], false, &[])),
        ("missing-fields-not-strings-crashes", resolution_spec(&[], &[bad_missing], false, &[])),
        (
            "engine-refuses-falls-back-to-the-spool",
            Spec {
                get: Some((500, "{}".to_owned())),
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[])
            },
        ),
        (
            "engine-down-falls-back-to-the-spool",
            Spec {
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[("ENGINE", "dead")])
            },
        ),
        (
            "engine-reply-not-json-falls-back",
            Spec {
                get: Some((200, "<html>".to_owned())),
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[])
            },
        ),
        (
            "engine-entries-not-a-list-falls-back",
            Spec {
                get: Some((200, "{\"entries\": 3}".to_owned())),
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[])
            },
        ),
        (
            "engine-rows-flat-and-event-name-spelling",
            Spec {
                get: Some((
                    200,
                    json!({"entries": [
                        {"event_name": "distill_resolution", "observed_at": ago(1.0), "session_id": "e1",
                         "resolution": "r", "status": "failed"},
                        "not an object",
                        {"attributes": {"event": "distill_resolution", "ts": ago(1.0), "session_id": "e2", "status": "failed"},
                         "status": "failed"}
                    ]})
                    .to_string(),
                )),
                ..resolution_spec(&[], &[], true, &[])
            },
        ),
        (
            "sink-spool-never-asks-the-engine",
            resolution_spec(&[], &[failing("s", 1.0)], false, &[]),
        ),
        (
            "spool-skips-blank-garbage-and-non-objects",
            Spec {
                spool_before: Some(format!(
                    "\n   \nnot json\n[1,2]\n{}\n",
                    failing("good", 1.0)
                )),
                ..resolution_spec(&[], &[], false, &[])
            },
        ),
        // A timeout urlopen cannot take raises outside the `except` (exit 1, even though the spool
        // holds a failure to fall back on); zero is the one `OSError` it does catch.
        (
            "sink-timeout-nan-raises-instead-of-reading-the-spool",
            Spec {
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[("BORING_EVENT_SINK_TIMEOUT", "nan")])
            },
        ),
        (
            "sink-timeout-negative-raises",
            Spec {
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[("BORING_EVENT_SINK_TIMEOUT", "-1")])
            },
        ),
        (
            "sink-timeout-infinite-raises",
            Spec {
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[("BORING_EVENT_SINK_TIMEOUT", "inf")])
            },
        ),
        (
            "sink-timeout-ten-billion-seconds-raises",
            Spec {
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[("BORING_EVENT_SINK_TIMEOUT", "1e10")])
            },
        ),
        (
            "sink-timeout-first-overflowing-float-raises",
            Spec {
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(
                    &[],
                    &[],
                    true,
                    &[("BORING_EVENT_SINK_TIMEOUT", "9223372036.854776")],
                )
            },
        ),
        (
            "sink-timeout-last-accepted-float-reads-the-engine",
            resolution_spec(
                &[],
                &[failing("e1", 1.0)],
                true,
                &[("BORING_EVENT_SINK_TIMEOUT", "9223372036.854774")],
            ),
        ),
        (
            "sink-timeout-zero-warns-and-reads-the-spool",
            Spec {
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[("BORING_EVENT_SINK_TIMEOUT", "0")])
            },
        ),
        (
            "sink-timeout-negative-zero-warns-and-reads-the-spool",
            Spec {
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[("BORING_EVENT_SINK_TIMEOUT", "-0")])
            },
        ),
        // A reply that is not UTF-8 is a UnicodeDecodeError nobody catches: exit 1, no fallback.
        (
            "engine-reply-not-utf8-raises-instead-of-reading-the-spool",
            Spec {
                get_raw: Some(b"{\"entries\": [\xff]}".to_vec()),
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[])
            },
        ),
        (
            "engine-reply-not-utf8-with-timeout-zero-reads-the-spool",
            Spec {
                get_raw: Some(b"{\"entries\": [\xff]}".to_vec()),
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[("BORING_EVENT_SINK_TIMEOUT", "0")])
            },
        ),
        (
            "engine-reply-not-utf8-with-negative-zero-reads-the-spool",
            Spec {
                get_raw: Some(b"{\"entries\": [\xff]}".to_vec()),
                spool_before: Some(spool_of(&[failing("spooled", 1.0)])),
                ..resolution_spec(&[], &[], true, &[("BORING_EVENT_SINK_TIMEOUT", "-0")])
            },
        ),
        (
            "log-path-is-printed-normalised",
            resolution_spec(&[], &[failing("s", 1.0)], false, &[("BORING_EVENT_LOG", "<world>/log//./events.ndjson/")]),
        ),
    ];
    let mut failures = Vec::new();
    let mut count = 0;
    let mut intended = 0;
    for (name, spec) in cases {
        let mut spec = spec;
        // the one case that spells the log path itself needs the world's real directory
        for (_, v) in &mut spec.env {
            if v.starts_with("<world>") {
                let world = h.work.path().join(name.replace(' ', "_")).join("log");
                std::fs::create_dir_all(&world).unwrap();
                *v = v.replace(
                    "<world>/log",
                    &world.canonicalize().unwrap().display().to_string(),
                );
            }
        }
        if D4_INTENDED.contains(&name) {
            match h.compare_intended(name, &spec).await {
                Ok(()) => intended += 1,
                Err(why) => failures.push(why),
            }
            continue;
        }
        match h.compare(name, &spec).await {
            Ok(_) => count += 1,
            Err(why) => failures.push(why),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    assert_eq!(
        intended,
        D4_INTENDED.len(),
        "an intended-difference case is missing"
    );
    println!(
        "PASS events parity recent-resolution-failures: {count} cases equal, {intended} intended differences"
    );
}

// ───────────────────────── --stale-gates ─────────────────────────

fn runs_json(ids: &[u64]) -> String {
    json!({"workflow_runs": ids.iter().map(|i| json!({"id": i})).collect::<Vec<_>>()}).to_string()
}

fn jobs_json(conclusion: &str, completed_days_ago: Option<f64>) -> String {
    let mut gate = json!({"name": "eval-gate", "conclusion": conclusion});
    if let Some(d) = completed_days_ago {
        gate["completed_at"] = json!(ago(d * 24.0 + 12.0).replace("+00:00", "Z"));
    }
    json!({"jobs": [{"name": "lint", "conclusion": "success"}, gate]}).to_string()
}

fn gate_spec(files: Vec<(&str, String)>, envs: &[(&str, &str)], gh: bool) -> Spec {
    Spec {
        py_args: strs(&["--stale-gates"]),
        rs_args: strs(&["stale-gates"]),
        env: env(envs),
        gh,
        gh_files: files.into_iter().map(|(n, c)| (n.to_owned(), c)).collect(),
        ..Spec::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_gates_read_like_events_py() {
    let h = Harness::new().await;
    let cases: Vec<(&str, Spec)> = vec![
        (
            "fresh",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[11])),
                    ("jobs-11.json", jobs_json("success", Some(2.0))),
                ],
                &[],
                true,
            ),
        ),
        (
            "stale",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[11])),
                    ("jobs-11.json", jobs_json("success", Some(10.0))),
                ],
                &[],
                true,
            ),
        ),
        (
            "limit-from-env-turns-stale-into-fresh",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[11])),
                    ("jobs-11.json", jobs_json("success", Some(10.0))),
                ],
                &[("BORING_GATE_STALE_DAYS", "30")],
                true,
            ),
        ),
        (
            "exactly-the-limit-is-fresh",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[11])),
                    ("jobs-11.json", jobs_json("success", Some(7.0))),
                ],
                &[],
                true,
            ),
        ),
        (
            "failure-is-red-with-its-age",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[11])),
                    ("jobs-11.json", jobs_json("failure", Some(1.0))),
                ],
                &[],
                true,
            ),
        ),
        (
            "newest-cancelled-skips-to-an-older-success",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[12, 11])),
                    ("jobs-12.json", jobs_json("cancelled", Some(0.0))),
                    ("jobs-11.json", jobs_json("success", Some(3.0))),
                ],
                &[],
                true,
            ),
        ),
        (
            "age-limit-binds-to-the-run-picked-after-skipping",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[12, 11])),
                    ("jobs-12.json", jobs_json("skipped", Some(0.0))),
                    ("jobs-11.json", jobs_json("success", Some(9.0))),
                ],
                &[],
                true,
            ),
        ),
        (
            "every-run-cancelled-cannot-be-measured",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[12, 11])),
                    ("jobs-12.json", jobs_json("cancelled", Some(0.0))),
                    ("jobs-11.json", jobs_json("cancelled", Some(1.0))),
                ],
                &[],
                true,
            ),
        ),
        (
            "no-runs-at-all",
            gate_spec(vec![("runs.json", runs_json(&[]))], &[], true),
        ),
        (
            "runs-reply-is-not-an-object-with-runs",
            gate_spec(vec![("runs.json", "[1,2]".to_owned())], &[], true),
        ),
        ("gh-not-installed", gate_spec(vec![], &[], false)),
        (
            "gh-fails-on-the-runs-call",
            gate_spec(
                vec![
                    ("runs.rc", "1".to_owned()),
                    ("runs.err", "gh: HTTP 401: Bad credentials\n".to_owned()),
                ],
                &[],
                true,
            ),
        ),
        (
            "gh-fails-on-the-jobs-call",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[11])),
                    ("jobs-11.rc", "4".to_owned()),
                    ("jobs-11.err", "x".repeat(300)),
                ],
                &[],
                true,
            ),
        ),
        (
            "runs-reply-is-not-json",
            gate_spec(
                vec![("runs.json", "<html>nope</html>".to_owned())],
                &[],
                true,
            ),
        ),
        (
            "jobs-reply-is-not-json",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[11])),
                    ("jobs-11.json", "oops".to_owned()),
                ],
                &[],
                true,
            ),
        ),
        (
            "gate-job-has-no-completed-at",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[11])),
                    ("jobs-11.json", jobs_json("success", None)),
                ],
                &[],
                true,
            ),
        ),
        (
            "run-without-the-gate-job-is-passed-over",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[12, 11])),
                    (
                        "jobs-12.json",
                        json!({"jobs": [{"name": "lint", "conclusion": "success"}]}).to_string(),
                    ),
                    ("jobs-11.json", jobs_json("success", Some(1.0))),
                ],
                &[],
                true,
            ),
        ),
        (
            "bad-limit-env-fails",
            gate_spec(
                vec![
                    ("runs.json", runs_json(&[11])),
                    ("jobs-11.json", jobs_json("success", Some(1.0))),
                ],
                &[("BORING_GATE_STALE_DAYS", "weekly")],
                true,
            ),
        ),
    ];
    let mut failures = Vec::new();
    let mut count = 0;
    for (name, spec) in &cases {
        match h.compare(name, spec).await {
            Ok(_) => count += 1,
            Err(why) => failures.push(why),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("PASS events parity stale-gates: {count} cases");
}

// ───────────────────────── --sink-mode ─────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sink_mode_reads_like_events_py() {
    let h = Harness::new().await;
    let table: &[&[(&str, &str)]] = &[
        &[],
        &[("BORING_EVENT_SINK", "db")],
        &[("BORING_EVENT_SINK", "spool")],
        &[("BORING_EVENT_SINK", "both")],
        &[("BORING_EVENT_SINK", "  SPOOL ")],
        &[("BORING_EVENT_SINK", "bogus")],
        &[
            ("BORING_EVENT_SINK", "bogus"),
            ("BORING_EVENT_DB_MIRROR", "off"),
        ],
        &[("BORING_EVENT_DB_MIRROR", "0")],
        &[("BORING_EVENT_DB_MIRROR", "No")],
        &[("BORING_EVENT_DB_MIRROR", "1")],
        &[("BORING_EVENT_DB_MIRROR", "on")],
        &[("BORING_EVENT_DB_MIRROR", "maybe")],
        &[
            ("BORING_EVENT_SINK", "db"),
            ("BORING_EVENT_DB_MIRROR", "off"),
        ],
    ];
    let mut failures = Vec::new();
    for (i, envs) in table.iter().enumerate() {
        let spec = Spec {
            py_args: strs(&["--sink-mode"]),
            rs_args: strs(&["sink-mode"]),
            env: env(envs),
            ..Spec::default()
        };
        if let Err(why) = h.compare(&format!("sink-mode-{i}"), &spec).await {
            failures.push(why);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("PASS events parity sink-mode: {} cases", table.len());
}

// ───────────────────────── --verdict-spool-loss ─────────────────────────

fn spool_row(event: &str, session: &str, ts: &str) -> String {
    format!(r#"{{"event": "{event}", "session_id": "{session}", "ts": "{ts}"}}"#)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verdict_spool_loss_reads_like_events_py() {
    let h = Harness::new().await;
    let lines = |rows: &[&str]| Some(rows.join("\n") + "\n");
    let row = spool_row;
    // Window: [2026-12-03, 2026-12-09) on the owner's +09:00 calendar.
    let table: Vec<(&str, Option<String>)> = vec![
        ("no-spool-file", None),
        ("empty-spool", Some(String::new())),
        (
            "all-three-kinds-inside-and-a-kind-the-verdict-does-not-read",
            lines(&[
                &row("injection_uptake", "a", "2026-12-05T01:00:00+09:00"),
                &row("distill_resolution", "b", "2026-12-05T02:00:00+09:00"),
                &row("session_end", "c", "2026-12-05T03:00:00+09:00"),
                &row("doctor", "d", "2026-12-05T04:00:00+09:00"),
            ]),
        ),
        (
            "until-midnight-the-second-before-is-inside",
            lines(&[&row("session_end", "a", "2026-12-08T23:59:59+09:00")]),
        ),
        (
            "until-midnight-itself-is-outside",
            lines(&[&row("session_end", "a", "2026-12-09T00:00:00+09:00")]),
        ),
        (
            "until-midnight-written-in-utc",
            lines(&[
                &row("session_end", "in", "2026-12-08T14:59:59Z"),
                &row("session_end", "out", "2026-12-08T15:00:00Z"),
            ]),
        ),
        (
            "since-midnight-is-inside-and-the-second-before-is-not",
            lines(&[
                &row("session_end", "in", "2026-12-03T00:00:00+09:00"),
                &row("session_end", "out", "2026-12-02T23:59:59+09:00"),
            ]),
        ),
        (
            "since-midnight-written-in-utc",
            lines(&[
                &row("injection_uptake", "in", "2026-12-02T15:00:00+00:00"),
                &row("injection_uptake", "out", "2026-12-02T14:59:59+00:00"),
            ]),
        ),
        (
            "a-stamp-that-will-not-parse-counts-outside-and-is-undated",
            lines(&[
                &row("session_end", "a", "garbage"),
                r#"{"event": "session_end", "session_id": "b"}"#,
                r#"{"event": "session_end", "session_id": "c", "ts": null}"#,
                r#"{"event": "session_end", "session_id": "d", "ts": 1796223600}"#,
            ]),
        ),
        (
            "an-unparseable-stamp-beside-a-dated-one",
            lines(&[
                &row("session_end", "a", "not a time"),
                &row("session_end", "b", "2026-11-30T20:00:00+00:00"),
                &row("session_end", "c", "2026-11-20T20:00:00+00:00"),
            ]),
        ),
        (
            "no-offset-reads-as-utc-and-a-date-alone-as-midnight",
            lines(&[
                &row("session_end", "a", "2026-12-02T15:00:00"),
                &row("session_end", "b", "2026-12-08"),
                &row("session_end", "c", "20261205"),
            ]),
        ),
        (
            "oldest-is-the-owners-calendar-day-not-utc",
            lines(&[&row("injection_uptake", "a", "2026-11-30T20:00:00+00:00")]),
        ),
        (
            "sessions-count-once-and-empty-ones-not-at-all",
            lines(&[
                &row("session_end", "a", "2026-12-05T01:00:00+09:00"),
                &row("session_end", "a", "2026-12-05T02:00:00+09:00"),
                &row("session_end", "", "2026-12-05T03:00:00+09:00"),
                r#"{"event": "session_end", "ts": "2026-12-05T04:00:00+09:00"}"#,
                r#"{"event": "session_end", "session_id": null, "ts": "2026-12-05T05:00:00+09:00"}"#,
                r#"{"event": "session_end", "ts": "2026-12-05T06:00:00+09:00", "attributes": {"session_id": "viaattr"}}"#,
                r#"{"event": "session_end", "ts": "2026-12-05T07:00:00+09:00", "attributes": {"session_id": "a"}}"#,
                r#"{"event": "session_end", "session_id": 7, "ts": "2026-12-05T08:00:00+09:00"}"#,
            ]),
        ),
        (
            "an-attributes-that-is-not-an-object",
            lines(&[
                r#"{"event": "session_end", "ts": "2026-12-05T06:00:00+09:00", "attributes": [1]}"#,
            ]),
        ),
        (
            "an-attributes-that-is-empty-text-is-no-attributes",
            lines(&[
                r#"{"event": "session_end", "ts": "2026-12-05T06:00:00+09:00", "attributes": ""}"#,
            ]),
        ),
        (
            "lines-that-are-not-objects-are-skipped",
            Some(format!(
                "not json\n\n[1]\n\"text\"\n5\n{}\n",
                row("session_end", "a", "2026-12-05T01:00:00+09:00")
            )),
        ),
        (
            "only-rows-of-other-kinds",
            lines(&[
                &row("doctor", "a", "2026-12-05T01:00:00+09:00"),
                r#"{"component": "x"}"#,
            ]),
        ),
    ];
    let mut failures = Vec::new();
    for (name, spool) in &table {
        let spec = Spec {
            py_args: strs(&["--verdict-spool-loss"]),
            rs_args: strs(&["verdict-spool-loss"]),
            spool_before: spool.clone(),
            ..Spec::default()
        };
        if let Err(why) = h.compare(&format!("spool-loss-{name}"), &spec).await {
            failures.push(why);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!(
        "PASS events parity verdict-spool-loss: {} cases",
        table.len()
    );
}

/// C-VERDICT-UNREPORTED1: the verdict reads `injection_unreported`, so a spool row of that kind
/// inside the window is a row the verdict could lose. Both sides agree with each other either way
/// (the table above would have passed with the kind missing from both), so this pins the count.
/// The row carries no session: rows go up, sessions do not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verdict_spool_loss_counts_the_unreported_kind_inside_the_window() {
    let h = Harness::new().await;
    let spool = [
        spool_row("injection_uptake", "a", "2026-12-23T01:00:00+09:00"),
        r#"{"event": "injection_unreported", "ts": "2026-12-23T02:00:00+09:00", "attributes": {"aged_sessions": 2, "aged_rows": 9}}"#
            .to_owned(),
    ]
    .join("\n")
        + "\n";
    let spec = Spec {
        py_args: strs(&["--verdict-spool-loss"]),
        rs_args: strs(&["verdict-spool-loss"]),
        spool_before: Some(spool),
        ..Spec::default()
    };
    let (py, rs) = h
        .compare("spool-loss-unreported-inside", &spec)
        .await
        .unwrap_or_else(|why| panic!("{why}"));
    for (side, run) in [("python", &py), ("rust", &rs)] {
        assert!(
            run.stdout
                .contains("in_window_rows=2 in_window_sessions=1 "),
            "{side}: 2 rows (uptake + unreported), 1 session: {:?}",
            run.stdout
        );
    }
}
