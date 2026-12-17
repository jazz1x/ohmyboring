//! `drudge collect codex` — `agents/codex/collect-sessions.py`: Codex has no session-end hook to
//! install, so this walks `~/.codex/sessions` and queues a few not-yet-done sessions per run.
//!
//! A run is: the config (`boring.json` `collect` + env) → the walk → `--now` takes the newest
//! session whatever its markers say → a batch of `COLLECT_LIMIT` → one lock so a second scheduler
//! does not run the same batch → the write door → for each session the codex hook, in this
//! process → one `collector_run` event. Exit 0 for done, nothing to do and locked out; 1 for a
//! closed write door, a failed session or a settings error.
//!
//! The lock file is the Python one byte for byte (`pid`, host, start time, owner, one per line,
//! 900 seconds), so an old Python and this program running on the same day see each other.

#![allow(clippy::format_push_string, clippy::cast_precision_loss)]

use super::collect::{
    Settings, event, first_lines, glob_jsonl_recursive, head, limit, mtime_of, new_run_id, now,
    py_g, run_fields, say, session_id_of, size_of, write_door_closed,
};
use super::{
    Crash, Env, Outcome, codex_distill, collect_status, env_float, env_int, markers, transcript,
};
use serde_json::{Value, json};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

const COMPONENT: &str = "codex-collector";

/// What the command line asked for.
#[derive(Debug, Clone, Copy, Default)]
pub struct Args {
    pub now: bool,
    /// Report the queue, the markers and the workers instead of distilling.
    pub status: bool,
    /// With `status`: exit 1 unless one scheduler owns the ingestion and no marker is stuck.
    pub strict: bool,
}

/// What the walk found: how many of each kind it set aside, and the sessions still to do, newest first.
#[derive(Debug, Default)]
pub struct Scan {
    pub total: usize,
    pub too_old: usize,
    pub too_new: usize,
    pub too_small: usize,
    pub rollout: usize,
    pub already_marked: usize,
    pub subagent: usize,
    pub todo: Vec<PathBuf>,
}

/// The module-level constants of the Python collector.
pub struct Knobs {
    pub settings: Settings,
    pub limit: i64,
    pub clamp: i64,
    pub lock_ttl: f64,
    pub include_subagents: bool,
    pub include_rollouts: bool,
}

/// `_env_bool` — `1`, `true` or `yes` in any case; unset is the default, anything else is no.
fn env_bool(env: &Env, name: &str, default: bool) -> bool {
    env.get(name).map_or(default, |raw| {
        matches!(raw.to_lowercase().as_str(), "1" | "true" | "yes")
    })
}

/// What Python does when it imports the collector, before `main` reads an argument. `Err` is the
/// line printed to stderr and the exit code is 1.
pub(super) fn knobs(env: &Env, stderr: &mut String) -> Result<Knobs, String> {
    let crash = |c: Crash| format!("[codex-collect] crashed: {c}");
    env_int(env, "CLAUDE_TOOL_ARG_CHARS", 200).map_err(crash)?;
    env_int(env, "CODEX_TOOL_ARG_CHARS", 200).map_err(crash)?;
    let settings = Settings::load(env, stderr).map_err(|why| why.line("codex-collect"))?;
    let limit = limit(env).map_err(crash)?;
    let clamp = transcript::codex_distill_clamp(env).map_err(crash)?;
    let lock_ttl = env_float(env, "CODEX_COLLECTOR_LOCK_TTL", 900.0).map_err(crash)?;
    let include_subagents = env_bool(env, "CODEX_INCLUDE_SUBAGENTS", false);
    Ok(Knobs {
        settings,
        limit,
        clamp,
        lock_ttl,
        include_subagents,
        include_rollouts: env_bool(env, "CODEX_INCLUDE_ROLLOUTS", true) || include_subagents,
    })
}

/// `markers.set_mark_dir("/host/.cache/boring-distill")` inside the hermes container: the view of
/// the markers the collector itself reads and the lock lives in.
pub(super) fn view_of(env: &Env) -> Env {
    if env.in_container() {
        env.with_mark_dir("/host/.cache/boring-distill")
    } else {
        env.clone()
    }
}

/// `_source_dir`.
pub(super) fn source_dir(env: &Env) -> String {
    if env.in_container() {
        "/host/.codex/sessions".to_owned()
    } else {
        env.under_home(".codex/sessions")
    }
}

fn lock_owner(env: &Env) -> &'static str {
    if env.in_container() {
        "container"
    } else {
        "host"
    }
}

fn lock_path(view: &Env) -> PathBuf {
    markers::mark_dir(view).join("codex-collector.lock")
}

/// `platform.node()`.
fn node_name() -> String {
    std::process::Command::new("uname")
        .arg("-n")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

/// `_pid_alive` — `kill(pid, 0)`: a process that is there but not ours still counts.
fn pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return true;
    }
    match std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
    {
        Ok(o) if o.status.success() => true,
        Ok(o) => String::from_utf8_lossy(&o.stderr)
            .to_lowercase()
            .contains("not permitted"),
        Err(_) => false,
    }
}

struct Held {
    pid: i64,
    host: String,
    started: f64,
    owner: String,
}

/// `_read_lock` — `None` for no file or one that does not read as four lines of the right kinds.
fn read_lock(view: &Env) -> Option<Held> {
    let path = lock_path(view);
    let text = std::fs::read(&path).ok()?;
    let text = String::from_utf8_lossy(&text);
    let parts: Vec<&str> = super::pyfmt::strip(&text).split('\n').collect();
    let pid = super::pyfmt::strip(parts.first()?).parse::<i64>().ok()?;
    let started = match parts.get(2) {
        Some(raw) => super::pyfmt::strip(raw).parse::<f64>().ok()?,
        None => mtime_of(&path).ok()?,
    };
    Some(Held {
        pid,
        host: parts.get(1).map(|s| (*s).to_owned()).unwrap_or_default(),
        started,
        owner: parts.get(3).map(|s| (*s).to_owned()).unwrap_or_default(),
    })
}

/// `acquire_collector_lock` — `Err(reason)` when somebody else holds it.
fn acquire_lock(
    env: &Env,
    view: &Env,
    ttl: f64,
    out: &mut Outcome,
) -> Result<Result<(), String>, Crash> {
    std::fs::create_dir_all(markers::mark_dir(view)).map_err(|e| Crash(format!("OSError: {e}")))?;
    let path = lock_path(view);
    let at = now();
    if let Some(held) = read_lock(view) {
        let age = at - held.started;
        let mut stale = age > ttl;
        if !stale && held.owner == lock_owner(env) && !pid_alive(held.pid) {
            stale = true;
        }
        if !stale {
            return Ok(Err(format!(
                "locked by pid={} host={} owner={} age={age:.0}s (ttl={}s)",
                held.pid,
                held.host,
                held.owner,
                py_g(ttl)
            )));
        }
        out.warn(&format!(
            "[codex-collect] reclaiming stale collector lock (age={age:.0}s pid={} owner={})",
            held.pid, held.owner
        ));
        let _ = std::fs::remove_file(&path);
    }
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o777)
        .open(&path);
    let mut file = match created {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Ok(Err(
                "lost race acquiring lock (another instance just took it)".to_owned(),
            ));
        }
        Err(e) => return Err(Crash(format!("OSError: {e}"))),
    };
    file.write_all(
        format!(
            "{}\n{}\n{at:?}\n{}\n",
            std::process::id(),
            node_name(),
            lock_owner(env)
        )
        .as_bytes(),
    )
    .map_err(|e| Crash(format!("OSError: {e}")))?;
    Ok(Ok(()))
}

/// `release_collector_lock` — only a lock that is still ours; another instance may have reclaimed
/// it as stale while this one ran.
fn release_lock(env: &Env, view: &Env) {
    if let Some(held) = read_lock(view)
        && held.pid == i64::from(std::process::id())
        && held.owner == lock_owner(env)
    {
        let _ = std::fs::remove_file(lock_path(view));
    }
}

/// `_is_subagent` — the first line says this session belongs to another one.
fn is_subagent(path: &Path, stderr: &mut String) -> Result<bool, Crash> {
    let first = match first_lines(path, 1) {
        Ok(lines) => lines.into_iter().next(),
        Err(e) => {
            stderr.push_str(&format!(
                "[codex-collect] cannot read transcript header {}: {e}\n",
                path.display()
            ));
            return Ok(false);
        }
    };
    let Some(first) = first else {
        return Ok(false);
    };
    let row = match serde_json::from_str::<Value>(&first) {
        Ok(v) => v,
        Err(e) => {
            stderr.push_str(&format!(
                "[codex-collect] malformed transcript header {}: {e}\n",
                path.display()
            ));
            return Ok(false);
        }
    };
    let Value::Object(row) = row else {
        return Err(Crash(
            "AttributeError: header row has no attribute 'get'".to_owned(),
        ));
    };
    let meta = match row.get("payload") {
        None => serde_json::Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Err(Crash(
                "AttributeError: header payload has no attribute 'get'".to_owned(),
            ));
        }
    };
    if meta.get("thread_source").and_then(Value::as_str) == Some("subagent") {
        return Ok(true);
    }
    Ok(match meta.get("source") {
        Some(Value::Object(source)) => source.get("subagent").is_some_and(super::pyfmt::truthy),
        _ => false,
    })
}

/// `_marked` — done, queued a moment ago, retrying a moment ago, or given up on.
fn marked(view: &Env, session_id: &str, pending_ttl: f64) -> bool {
    let prefixed = format!("codex-{session_id}");
    markers::is_done(view, &prefixed)
        || markers::is_pending(view, &prefixed, Some(pending_ttl))
        || markers::is_retry(view, &prefixed, Some(pending_ttl))
        || markers::is_dead(view, &prefixed)
}

/// `_scan_sessions`.
pub(super) fn scan_sessions(
    view: &Env,
    knobs: &Knobs,
    source: &Path,
    cutoff: f64,
    stderr: &mut String,
) -> Result<Scan, Crash> {
    let paths = glob_jsonl_recursive(source);
    let at = now();
    let mut scan = Scan {
        total: paths.len(),
        ..Scan::default()
    };
    let mut todo: Vec<(PathBuf, f64)> = Vec::new();
    for p in paths {
        let mtime = mtime_of(&p)?;
        if mtime < cutoff {
            scan.too_old += 1;
            continue;
        }
        let stable = knobs.settings.stable_age_seconds;
        if stable > 0.0 && mtime > at - stable {
            scan.too_new += 1;
            continue;
        }
        if !knobs.settings.big_enough(size_of(&p)?) {
            scan.too_small += 1;
            continue;
        }
        let sid = session_id_of(&p);
        if !knobs.include_rollouts && sid.starts_with("rollout-") {
            scan.rollout += 1;
            continue;
        }
        if !knobs.include_subagents && is_subagent(&p, stderr)? {
            scan.subagent += 1;
            continue;
        }
        if marked(view, &sid, knobs.settings.pending_ttl) {
            scan.already_marked += 1;
            continue;
        }
        todo.push((p, mtime));
    }
    todo.sort_by(|a, b| b.1.total_cmp(&a.1));
    scan.todo = todo.into_iter().map(|(p, _)| p).collect();
    Ok(scan)
}

/// `_transcript_cwd` — the cwd of the `session_meta` row among the first ten.
fn transcript_cwd(path: &Path, stderr: &mut String) -> Result<Value, Crash> {
    let lines = match first_lines(path, 10) {
        Ok(l) => l,
        Err(e) => {
            stderr.push_str(&format!(
                "[codex-collect] cannot read transcript cwd {}: {e}\n",
                path.display()
            ));
            return Ok(json!(""));
        }
    };
    for line in lines {
        let Ok(row) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Value::Object(row) = row else {
            return Err(Crash(
                "AttributeError: row has no attribute 'get'".to_owned(),
            ));
        };
        if row.get("type").and_then(Value::as_str) == Some("session_meta") {
            return match row.get("payload") {
                None => Ok(json!("")),
                Some(Value::Object(p)) => Ok(p.get("cwd").cloned().unwrap_or_else(|| json!(""))),
                Some(_) => Err(Crash(
                    "AttributeError: payload has no attribute 'get'".to_owned(),
                )),
            };
        }
    }
    Ok(json!(""))
}

/// `--now` — every session in the window, big enough and of the wanted kind, newest first,
/// whatever its markers say.
fn now_todo(
    knobs: &Knobs,
    source: &Path,
    cutoff: f64,
    stderr: &mut String,
) -> Result<Vec<PathBuf>, Crash> {
    let mut todo: Vec<(PathBuf, f64)> = Vec::new();
    for p in glob_jsonl_recursive(source) {
        let mtime = mtime_of(&p)?;
        if mtime >= cutoff
            && knobs.settings.big_enough(size_of(&p)?)
            && (knobs.include_rollouts || !session_id_of(&p).starts_with("rollout-"))
            && (knobs.include_subagents || !is_subagent(&p, stderr)?)
        {
            todo.push((p, mtime));
        }
    }
    todo.sort_by(|a, b| b.1.total_cmp(&a.1));
    Ok(todo.into_iter().map(|(p, _)| p).collect())
}

pub async fn run(args: Args, env: &Env) -> Outcome {
    let mut out = Outcome::default();
    let knobs = match knobs(env, &mut out.stderr) {
        Ok(k) => k,
        Err(line) => {
            out.warn(&line);
            out.exit = 1;
            return out;
        }
    };
    match main(args, env, &knobs, &mut out).await {
        Ok(code) => out.exit = code,
        Err(crash) => {
            out.warn(&format!("[codex-collect] crashed: {crash}"));
            out.exit = 1;
        }
    }
    out
}

#[allow(clippy::too_many_lines)]
async fn main(args: Args, env: &Env, knobs: &Knobs, out: &mut Outcome) -> Result<i32, Crash> {
    let view = view_of(env);
    let run_id = new_run_id(COMPONENT);
    let cutoff = now() - knobs.settings.window_hours * 3600.0;
    let source = source_dir(env);
    if !Path::new(&source).is_dir() {
        let who = if args.status {
            "codex-status"
        } else {
            "codex-collect"
        };
        out.warn(&format!("[{who}] source dir not found: {source}"));
        if args.status {
            let empty = Scan::default();
            let ready = collect_status::print_status(env, &view, knobs, &source, &empty, out)?;
            return collect_status::finish(
                env,
                &view,
                knobs,
                &run_id,
                false,
                &empty,
                ready,
                args.strict,
                out,
            )
            .await;
        }
        let fields = vec![
            ("run_id", json!(run_id)),
            ("agent", json!("codex")),
            ("source_present", json!(false)),
            ("pending", json!(0)),
            ("batch", json!(0)),
            ("processed", json!(0)),
            ("failed", json!(0)),
            ("mode", json!("collect")),
        ];
        event(
            env,
            COMPONENT,
            "collector_run",
            "ok",
            fields,
            run_fields("ok", 0),
            out,
        )
        .await;
        return Ok(0);
    }

    let todo = if args.now {
        now_todo(knobs, Path::new(&source), cutoff, &mut out.stderr)?
    } else {
        let scan = scan_sessions(&view, knobs, Path::new(&source), cutoff, &mut out.stderr)?;
        if args.status {
            let ready = collect_status::print_status(env, &view, knobs, &source, &scan, out)?;
            return collect_status::finish(
                env,
                &view,
                knobs,
                &run_id,
                true,
                &scan,
                ready,
                args.strict,
                out,
            )
            .await;
        }
        scan.todo
    };

    let batch: Vec<&PathBuf> = if args.now {
        head(&todo, 1)
    } else {
        head(&todo, knobs.limit)
    }
    .iter()
    .collect();
    let label = if args.now { "distill-now" } else { "collect" };
    say(
        out,
        &format!(
            "[{label}] pending={} this_batch={} (LIMIT={})",
            todo.len(),
            batch.len(),
            if args.now { 1 } else { knobs.limit }
        ),
    );
    if batch.is_empty() {
        say(out, &format!("[{label}] nothing to do"));
        let fields = vec![
            ("run_id", json!(run_id)),
            ("agent", json!("codex")),
            ("pending", json!(todo.len())),
            ("batch", json!(0)),
            ("processed", json!(0)),
            ("failed", json!(0)),
            ("remaining", json!(todo.len())),
            ("mode", json!(label)),
        ];
        event(
            env,
            COMPONENT,
            "collector_run",
            "ok",
            fields,
            run_fields("ok", 0),
            out,
        )
        .await;
        return Ok(0);
    }

    // The batch is what a second scheduler instance must not repeat. Take the lock before the
    // write-door check so a locked-out instance never touches the engine.
    if let Err(reason) = acquire_lock(env, &view, knobs.lock_ttl, out)? {
        out.warn(&format!("[{label}] skipped: {reason}"));
        let fields = vec![
            ("run_id", json!(run_id)),
            ("agent", json!("codex")),
            ("pending", json!(todo.len())),
            ("batch", json!(batch.len())),
            ("processed", json!(0)),
            ("failed", json!(0)),
            ("remaining", json!(todo.len())),
            ("mode", json!(label)),
            ("reason", json!(reason)),
            ("locked_out", json!(true)),
        ];
        event(
            env,
            COMPONENT,
            "collector_run",
            "ok",
            fields,
            run_fields("ok", 0),
            out,
        )
        .await;
        return Ok(0);
    }
    let result = run_batch(args, env, knobs, &todo, &batch, &run_id, label, out).await;
    release_lock(env, &view);
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_batch(
    args: Args,
    env: &Env,
    knobs: &Knobs,
    todo: &[PathBuf],
    batch: &[&PathBuf],
    run_id: &str,
    label: &str,
    out: &mut Outcome,
) -> Result<i32, Crash> {
    // Distilling costs a full model pass and remembering needs the database: a degraded engine
    // leaves the session pending instead of burning the model on input that cannot be stored.
    if let Some(failure) = write_door_closed(env).await? {
        out.warn(&format!("[codex-collect] write door closed: {failure}"));
        let fields = vec![
            ("run_id", json!(run_id)),
            ("agent", json!("codex")),
            ("pending", json!(todo.len())),
            ("batch", json!(batch.len())),
            ("processed", json!(0)),
            ("failed", json!(0)),
            ("remaining", json!(todo.len())),
            ("mode", json!(label)),
            ("reason", json!(failure)),
        ];
        event(
            env,
            COMPONENT,
            "collector_run",
            "failed",
            fields,
            run_fields("failed", batch.len()),
            out,
        )
        .await;
        return Ok(1);
    }
    let hook_env = if args.now {
        env.with_var("BORING_DISTILL_NO_MARK", "1")
    } else {
        env.clone()
    };
    let (mut done, mut failed) = (0usize, 0usize);
    for tp in batch {
        let sid = session_id_of(tp);
        let cwd = transcript_cwd(tp, &mut out.stderr)?;
        let payload = json!({
            "transcript_path": tp.to_string_lossy(),
            "cwd": cwd,
            "session_id": sid,
            "hook_event_name": "SessionEnd",
            "raw_bytes": size_of(tp)?,
            "min_raw_bytes_for_retry": knobs.settings.min_bytes,
            "distill_clamp": knobs.clamp,
        });
        let hook = codex_distill::run(&payload.to_string(), &hook_env).await;
        out.stderr.push_str(&hook.stderr);
        if hook.exit == 0 {
            done += 1;
        } else {
            failed += 1;
        }
        say(
            out,
            &format!(
                "[{label}] {}  {sid}",
                if hook.exit == 0 { "ok" } else { "fail" }
            ),
        );
    }
    say(
        out,
        &format!(
            "[{label}] done={done}/{}  remaining={}",
            batch.len(),
            todo.len() - done
        ),
    );
    let status = if done == batch.len() { "ok" } else { "failed" };
    let fields = vec![
        ("run_id", json!(run_id)),
        ("agent", json!("codex")),
        ("pending", json!(todo.len())),
        ("batch", json!(batch.len())),
        ("processed", json!(done)),
        ("failed", json!(failed)),
        ("remaining", json!(todo.len() - done)),
        ("mode", json!(label)),
    ];
    event(
        env,
        COMPONENT,
        "collector_run",
        status,
        fields,
        run_fields(status, batch.len()),
        out,
    )
    .await;
    Ok(i32::from(status != "ok"))
}
