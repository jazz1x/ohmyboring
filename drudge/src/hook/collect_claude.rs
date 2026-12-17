//! `drudge collect claude` — `agents/schedulers/collect-sessions.py`: the SessionEnd hook only
//! fires when a session ends, so long, open and past sessions are missed. This walks the Claude
//! Code project folders and queues a few of the sessions that have no marker yet, newest first.
//!
//! No lock (one scheduler runs it). The hook runs in this process with the event `Backfill` and a
//! 180 second limit per session. `--now` queues the newest session, markers or not, and writes no
//! done marker so the live SessionEnd capture still runs.

#![allow(clippy::single_match_else)]

use super::collect::{
    Settings, event, first_lines, glob_jsonl_one_down, head, limit, mtime_of, new_run_id, now,
    run_fields, say, session_id_of, size_of, write_door_closed,
};
use super::{Crash, Env, Outcome, distill, markers, pyfmt};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

const COMPONENT: &str = "claude-collector";
const HOOK_LIMIT: Duration = Duration::from_secs(180);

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
fn source_dirs(env: &Env, stderr: &mut String) -> Result<Vec<String>, Crash> {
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
fn transcript_cwd(path: &Path) -> Value {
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
    for tp in batch {
        // The encoded folder name is for the log label only.
        let proj = tp
            .parent()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let sid = session_id_of(tp);
        // The real cwd from the transcript, not the mangled folder name, so a backfilled note
        // gets the right repo and origin.
        let payload = json!({
            "transcript_path": tp.to_string_lossy(),
            "cwd": transcript_cwd(tp),
            "session_id": sid,
            "hook_event_name": "Backfill",
        });
        match tokio::time::timeout(HOOK_LIMIT, distill::run(&payload.to_string(), &hook_env)).await
        {
            Ok(hook) => {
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
            Err(_) => {
                failed += 1;
                timed_out += 1;
                say(out, &format!("[{label}] timeout  {proj}"));
            }
        }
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
