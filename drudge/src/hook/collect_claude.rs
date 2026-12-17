//! `drudge collect claude` — `agents/schedulers/collect-sessions.py`: the SessionEnd hook only
//! fires when a session ends, so long, open and past sessions are missed. This walks the Claude
//! Code project folders and queues a few of the sessions that have no marker yet, newest first.
//!
//! No lock (one scheduler runs it). The hook runs in this process with the event `Backfill` and a
//! 180 second limit per session. `--now` queues the newest session, markers or not, and writes no
//! done marker so the live SessionEnd capture still runs.

#![allow(clippy::single_match_else)]

use super::collect::{
    Settings, event, first_lines, flush_live, glob_jsonl_one_down, head, limit, mtime_of,
    new_run_id, now, run_fields, say, session_id_of, size_of, write_door_closed,
};
use super::{Crash, Env, Outcome, distill, markers, pyfmt, transcript};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

const COMPONENT: &str = "claude-collector";
const HOOK_LIMIT: Duration = Duration::from_secs(180);

/// The per-session limit: 180 s, as in Python. `COLLECT_HOOK_LIMIT_S` shortens it for a test; it
/// is not a knob Python has.
fn hook_limit(env: &Env) -> Duration {
    env.nonempty("COLLECT_HOOK_LIMIT_S")
        .and_then(|raw| raw.parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map_or(HOOK_LIMIT, Duration::from_secs_f64)
}

/// How one session's hook ended.
enum Ran {
    Finished(Outcome),
    /// The hook thread died before it answered: nobody wrote a marker for this session.
    Panicked(Outcome),
    TimedOut,
}

impl Ran {
    fn answer(self) -> Option<Outcome> {
        match self {
            Self::Finished(out) | Self::Panicked(out) => Some(out),
            Self::TimedOut => None,
        }
    }
}

/// The hook for one session, given up on after `limit`. A timeout that wraps the hook's future
/// cannot fire while the hook is reading a transcript (the read never yields), so the hook runs
/// on a thread of its own and this waits on its answer. When the limit passes, the hook is told
/// it is cancelled: whatever it is still reading, it writes nothing to the queue or the markers
/// afterwards.
async fn run_limited(limit: Duration, payload: String, env: &Env) -> Ran {
    run_limited_joinable(limit, payload, env).await.0
}

/// [`run_limited`], and the hook's thread too, so a test can wait for a hook that was given up on
/// to run to its end and then look at what it left behind.
async fn run_limited_joinable(
    limit: Duration,
    payload: String,
    env: &Env,
) -> (Ran, std::thread::JoinHandle<()>) {
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_env = env.with_cancel(flag.clone());
    let (tx, rx) = tokio::sync::oneshot::channel();
    let thread = std::thread::spawn(move || {
        let outcome = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map(|rt| rt.block_on(distill::run(&payload, &hook_env)));
        let _ = tx.send(outcome);
    });
    let outcome = match tokio::time::timeout(limit, rx).await {
        Ok(Ok(Ok(outcome))) => Ran::Finished(outcome),
        Ok(Ok(Err(e))) => Ran::Finished(Outcome {
            stderr: format!("[omb-distill] crashed: cannot start the hook: {e}\n"),
            exit: 1,
            ..Outcome::default()
        }),
        // The thread ended without an answer (it panicked): this session failed, not timed out.
        Ok(Err(_)) => Ran::Panicked(Outcome {
            stderr: "[omb-distill] crashed: the hook panicked\n".to_owned(),
            exit: 1,
            ..Outcome::default()
        }),
        Err(_) => {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ran::TimedOut
        }
    };
    (outcome, thread)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A Claude transcript of `turns` long user turns, big enough that reading it takes a while.
    fn transcript(dir: &std::path::Path, turns: usize) -> String {
        let text = "가".repeat(900);
        let mut body = String::new();
        for i in 0..turns {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            body.push_str(
                &json!({"type": role, "timestamp": "2026-12-01T10:00:00Z", "cwd": "",
                        "message": {"role": role, "content": format!("{i} {text}")}})
                .to_string(),
            );
            body.push('\n');
        }
        let path = dir.join("c1.jsonl");
        std::fs::write(&path, body).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn env_in(dir: &std::path::Path) -> Env {
        Env::from_pairs(&[
            ("HOME", dir.to_str().unwrap()),
            ("BORING_DOOR_URL", "http://127.0.0.1:9"),
            (
                "BORING_EVENT_LOG",
                dir.join("events.ndjson").to_str().unwrap(),
            ),
        ])
    }

    fn payload(path: &str) -> String {
        json!({"transcript_path": path, "cwd": "", "session_id": "c1",
               "hook_event_name": "Backfill"})
        .to_string()
    }

    fn left_behind(dir: &std::path::Path) -> Vec<String> {
        let root = dir.join(".cache/boring-distill");
        let mut found = Vec::new();
        let mut stack = vec![root];
        while let Some(d) = stack.pop() {
            let Ok(read) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in read.flatten() {
                if e.path().is_dir() {
                    stack.push(e.path());
                } else {
                    found.push(e.path().to_string_lossy().into_owned());
                }
            }
        }
        found
    }

    /// A control: with time to spare the hook queues the session.
    #[tokio::test]
    async fn a_hook_inside_its_limit_queues_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let path = transcript(tmp.path(), 4);
        let (out, thread) =
            run_limited_joinable(Duration::from_secs(60), payload(&path), &env_in(tmp.path()))
                .await;
        thread.join().unwrap();
        let out = out.answer().unwrap();
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert_eq!(
            left_behind(tmp.path()).len(),
            2,
            "{:?}",
            left_behind(tmp.path())
        );
    }

    /// The limit must hold while the transcript is being read (a synchronous read never yields to
    /// a timer), and a hook given up on writes nothing to the queue or the markers afterwards.
    #[tokio::test]
    async fn a_slow_read_is_given_up_on_and_leaves_nothing_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let path = transcript(tmp.path(), 40_000);
        let began = std::time::Instant::now();
        let (out, thread) = run_limited_joinable(
            Duration::from_millis(5),
            payload(&path),
            &env_in(tmp.path()),
        )
        .await;
        let waited = began.elapsed();
        assert!(
            matches!(out, Ran::TimedOut),
            "the hook answered inside 5 ms"
        );
        assert!(waited < Duration::from_secs(1), "waited {waited:?}");
        thread.join().unwrap();
        assert_eq!(left_behind(tmp.path()), Vec::<String>::new());
    }
}

/// What the command line asked for.
#[derive(Debug, Clone, Copy, Default)]
pub struct Args {
    pub now: bool,
}

/// `os.path.expanduser` for the one shape boring.json writes (`~` or `~/…`).
fn expand_user(env: &Env, raw: &str) -> String {
    match raw.strip_prefix("~/") {
        Some(rest) => env.under_home(rest),
        None if raw == "~" => env.home(),
        None => raw.to_owned(),
    }
}

/// `boring_config.source_dirs(adapter="session-end")` — enabled agents' folders, `~` expanded,
/// each once.
pub(crate) fn source_dirs(env: &Env, stderr: &mut String) -> Result<Vec<String>, Crash> {
    let cfg = match super::repo_table::load_doc(env, stderr) {
        None => serde_json::Map::new(),
        Some(Value::Object(m)) => m,
        Some(_) => {
            return Err(Crash(
                "AttributeError: boring.json is not an object".to_owned(),
            ));
        }
    };
    let agents = match cfg.get("agents") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(v) if !pyfmt::truthy(v) => Vec::new(),
        Some(_) => return Err(Crash("TypeError: agents is not a list".to_owned())),
    };
    let mut dirs: Vec<String> = Vec::new();
    for agent in &agents {
        let Some(agent) = agent.as_object() else {
            return Err(Crash(
                "AttributeError: agent entry is not an object".to_owned(),
            ));
        };
        if !agent.get("enabled").is_none_or(pyfmt::truthy)
            || agent.get("adapter").and_then(Value::as_str) != Some("session-end")
        {
            continue;
        }
        let paths = match agent.get("paths") {
            None => Vec::new(),
            Some(Value::Array(p)) => p.clone(),
            Some(v) if !pyfmt::truthy(v) => Vec::new(),
            Some(_) => return Err(Crash("TypeError: paths is not a list".to_owned())),
        };
        for p in &paths {
            let Some(p) = p.as_str() else {
                return Err(Crash("TypeError: path is not a string".to_owned()));
            };
            let expanded = expand_user(env, p);
            if !dirs.contains(&expanded) {
                dirs.push(expanded);
            }
        }
    }
    Ok(dirs)
}

/// `_marked` — done, queued a moment ago, retrying a moment ago, or given up on.
fn marked(env: &Env, session_id: &str, pending_ttl: f64) -> bool {
    markers::is_done(env, session_id)
        || markers::is_pending(env, session_id, Some(pending_ttl))
        || markers::is_retry(env, session_id, Some(pending_ttl))
        || markers::is_dead(env, session_id)
}

/// `transcript_cwd` — the real working directory Claude Code records on a line among the first
/// fifty; empty when there is none, which is better than the mangled folder name.
pub(crate) fn transcript_cwd(path: &Path) -> Value {
    let Ok(lines) = first_lines(path, 50) else {
        return json!("");
    };
    for line in lines {
        let cwd = serde_json::from_str::<Value>(&line)
            .ok()
            .and_then(|row| row.get("cwd").cloned());
        if let Some(cwd) = cwd.filter(pyfmt::truthy) {
            return cwd;
        }
    }
    json!("")
}

pub async fn run(args: Args, env: &Env) -> Outcome {
    let mut out = Outcome::default();
    let settings = match Settings::load(env, &mut out.stderr) {
        Ok(s) => s,
        Err(why) => {
            out.warn(&why.line("claude-collect"));
            out.exit = 1;
            return out;
        }
    };
    let limit = match limit(env) {
        Ok(l) => l,
        Err(crash) => {
            out.warn(&format!("[claude-collect] crashed: {crash}"));
            out.exit = 1;
            return out;
        }
    };
    match main(args, env, settings, limit, &mut out).await {
        Ok(code) => out.exit = code,
        Err(crash) => {
            out.warn(&format!("[claude-collect] crashed: {crash}"));
            out.exit = 1;
        }
    }
    out
}

#[allow(clippy::too_many_lines)]
async fn main(
    args: Args,
    env: &Env,
    settings: Settings,
    limit: i64,
    out: &mut Outcome,
) -> Result<i32, Crash> {
    let run_id = new_run_id(COMPONENT);
    let cutoff = now() - settings.window_hours * 3600.0;
    let mut dirs = source_dirs(env, &mut out.stderr)?;
    if dirs.is_empty() {
        dirs.push(env.under_home(".claude/projects"));
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for d in &dirs {
        paths.extend(glob_jsonl_one_down(Path::new(d)));
    }
    // Within the window and big enough; a backfill also skips what has a marker, `--now` does not.
    let mut todo: Vec<(PathBuf, f64)> = Vec::new();
    for p in paths {
        let mtime = mtime_of(&p)?;
        if mtime >= cutoff
            && settings.big_enough(size_of(&p)?)
            && (args.now || !marked(env, &session_id_of(&p), settings.pending_ttl))
        {
            todo.push((p, mtime));
        }
    }
    todo.sort_by(|a, b| b.1.total_cmp(&a.1));
    let todo: Vec<PathBuf> = todo.into_iter().map(|(p, _)| p).collect();
    // `--now` is a single shot on the newest session, not a batch drain.
    let batch = if args.now {
        head(&todo, 1)
    } else {
        head(&todo, limit)
    };
    let label = if args.now { "distill-now" } else { "collect" };
    say(
        out,
        &format!(
            "[{label}] pending={} this_batch={} (LIMIT={})",
            todo.len(),
            batch.len(),
            if args.now { 1 } else { limit }
        ),
    );
    if batch.is_empty() {
        say(out, &format!("[{label}] nothing to do"));
        let fields = vec![
            ("run_id", json!(run_id)),
            ("agent", json!("claude-code")),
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

    // Distilling costs a full model pass and remembering needs the database: a degraded engine
    // leaves the session pending instead of burning the model on input that cannot be stored.
    if let Some(failure) = write_door_closed(env).await? {
        out.warn(&format!("[claude-collect] write door closed: {failure}"));
        let fields = vec![
            ("run_id", json!(run_id)),
            ("agent", json!("claude-code")),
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

    // `make distill-now`: the hook only queues; the worker drains it right away.
    let hook_env = if args.now {
        env.with_var("BORING_DISTILL_NO_MARK", "1")
    } else {
        env.clone()
    };
    let (mut done, mut failed, mut timed_out) = (0usize, 0usize, 0usize);
    let mut waiting = 0usize;
    for tp in batch {
        // The encoded folder name is for the log label only.
        let proj = tp
            .parent()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let sid = session_id_of(tp);
        if transcript::still_being_written(tp, settings.stable_age_seconds) {
            waiting += 1;
            say(
                out,
                &format!("[{label}] waiting (still being written)  {proj}"),
            );
            continue;
        }
        // The real cwd from the transcript, not the mangled folder name, so a backfilled note
        // gets the right repo and origin.
        let payload = json!({
            "transcript_path": tp.to_string_lossy(),
            "cwd": transcript_cwd(tp),
            "session_id": sid,
            "hook_event_name": "Backfill",
        });
        let ran = run_limited(hook_limit(env), payload.to_string(), &hook_env).await;
        if matches!(ran, Ran::Panicked(_))
            && let Err(crash) = distill::mark_retry(&hook_env, &sid, "the hook panicked", out)
        {
            out.warn(&format!("[claude-collect] {sid}: no retry marker: {crash}"));
        }
        match ran.answer() {
            Some(hook) => {
                out.stderr.push_str(&hook.stderr);
                if hook.exit == 0 {
                    done += 1;
                } else {
                    failed += 1;
                }
                say(
                    out,
                    &format!(
                        "[{label}] {}  {proj}",
                        if hook.exit == 0 { "ok" } else { "fail" }
                    ),
                );
            }
            None => {
                failed += 1;
                timed_out += 1;
                say(out, &format!("[{label}] timeout  {proj}"));
            }
        }
        flush_live(out);
    }
    say(
        out,
        &format!(
            "[{label}] done={done}/{}  remaining={}",
            batch.len(),
            todo.len() - done
        ),
    );
    let status = if done + waiting == batch.len() {
        "ok"
    } else {
        "failed"
    };
    let fields = vec![
        ("run_id", json!(run_id)),
        ("agent", json!("claude-code")),
        ("pending", json!(todo.len())),
        ("batch", json!(batch.len())),
        ("processed", json!(done)),
        ("failed", json!(failed)),
        ("timed_out", json!(timed_out)),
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
