//! `drudge collect codex --status [--strict]` — `_print_status` of
//! `agents/codex/collect-sessions.py`: what the queue, the markers, the hermes worker, the host
//! worker and the vault look like, without distilling anything.
//!
//! The report is the Python one line for line, because doctor reads it. Every reading is taken
//! before the first line is printed, so a crash (a hermes `jobs.json` that is not JSON, a note that
//! is not UTF-8) leaves stdout empty, as it does in Python.
//!
//! `--strict` exits 1 unless exactly one scheduler owns the ingestion and no marker is stuck.

// The report is one list of `print` calls in Python's order, and `finish` carries the pieces
// `_print_status` and the event share; a mtime far enough from now to wrap an `i64` is not a file.
#![allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::cast_possible_truncation
)]

use super::collect::{Settings, event, mtime_of, now, py_g, readiness_fields, say, session_id_of};
use super::collect_codex::{Knobs, Scan};
use super::pyfmt;
use super::{Crash, Env, Outcome, markers, transcript};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const HOST_WORKER_LABEL: &str = "com.ohmyboring.codex-ingest";
const COMPONENT: &str = "codex-collector";

/// One marker family: how many there are, the newest, and how many outlived their lifetime.
#[derive(Debug, Default)]
pub struct Family {
    pub count: usize,
    pub newest: Option<(PathBuf, f64)>,
    pub stale: usize,
}

/// `_marker_status`.
#[derive(Debug, Default)]
pub struct MarkerStatus {
    pub done: Family,
    pub pending: Family,
    pub retry: Family,
    pub dead_letter: Family,
}

/// `os.path.join(a, b)` for a relative `b`.
fn join(a: &str, b: &str) -> String {
    if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// `glob.glob(os.path.join(dir, f"{prefix}*{suffix}"))` — names only, hidden ones left out, in a
/// fixed order (Python's is the directory's).
fn glob_names(dir: &str, prefix: &str, suffix: &str) -> Vec<String> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            !n.starts_with('.')
                && n.len() >= prefix.len() + suffix.len()
                && n.starts_with(prefix)
                && n.ends_with(suffix)
        })
        .collect();
    names.sort();
    names.into_iter().map(|n| join(dir, &n)).collect()
}

/// `_format_mtime` — `%Y-%m-%d %H:%M:%S %z` in local time.
fn format_mtime(mtime: f64) -> String {
    use chrono::TimeZone as _;
    match chrono::Local.timestamp_opt(mtime.floor() as i64, 0) {
        chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => {
            t.format("%Y-%m-%d %H:%M:%S %z").to_string()
        }
        chrono::LocalResult::None => String::new(),
    }
}

/// `_marker_status`.
pub fn marker_status(view: &Env, settings: &Settings) -> Result<MarkerStatus, Crash> {
    let dir = markers::mark_dir(view).to_string_lossy().into_owned();
    let at = now();
    let family = |suffixes: &[&str], ttl: Option<f64>, skip_rollouts: bool| {
        let mut paths: Vec<String> = Vec::new();
        for suffix in suffixes {
            for p in glob_names(&dir, "codex-", &format!(".{suffix}")) {
                let base = p.rsplit('/').next().unwrap_or_default();
                if skip_rollouts && base.starts_with("codex-rollout-") {
                    continue;
                }
                paths.push(p);
            }
        }
        let mut family = Family {
            count: paths.len(),
            ..Family::default()
        };
        for p in paths {
            let mtime = mtime_of(Path::new(&p))?;
            let age = (at - mtime).max(0.0).trunc();
            if ttl.is_some_and(|t| t >= 0.0 && age > t) {
                family.stale += 1;
            }
            if family.newest.as_ref().is_none_or(|(_, best)| mtime > *best) {
                family.newest = Some((PathBuf::from(p), mtime));
            }
        }
        Ok::<Family, Crash>(family)
    };
    Ok(MarkerStatus {
        done: family(&["ts"], None, true)?,
        pending: family(&["pending"], Some(settings.pending_ttl), false)?,
        retry: family(&["retry"], Some(settings.retry_ttl), false)?,
        dead_letter: family(&["dead", "dead-letter"], Some(0.0), false)?,
    })
}

/// `_frontmatter_session_id`, on the text Python's `open().read()` gives (line ends already `\n`).
fn frontmatter_session_id(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.is_empty() {
        return String::new();
    }
    let normalised = text.replace("\r\n", "\n");
    let Some((first, rest)) = normalised.split_once('\n') else {
        return String::new();
    };
    if first.trim() != "---" {
        return String::new();
    }
    let lines: Vec<&str> = rest.split('\n').collect();
    let Some(close) = lines.iter().position(|l| l.trim() == "---") else {
        return String::new();
    };
    let front = lines[..close].join("\n");
    for line in pyfmt::splitlines(&front) {
        if let Some(value) = line.strip_prefix("omb_session_id:") {
            return value
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .to_owned();
        }
    }
    String::new()
}

/// `_newest_codex_note` — `(path, session id, mtime)` of the newest `wiki-*.md` that came from
/// codex.
fn newest_codex_note(env: &Env) -> Result<Option<(String, String, f64)>, Crash> {
    let vault = env.nonempty("BORING_VAULT_DIR").map_or_else(
        || {
            let home = env
                .nonempty("BORING_HOME")
                .map_or_else(|| env.under_home("oh-my-boring"), str::to_owned);
            join(&home, "vault")
        },
        str::to_owned,
    );
    let wiki = join(&vault, "wiki");
    if !Path::new(&wiki).is_dir() {
        return Ok(None);
    }
    let mut latest: Option<(String, String, f64)> = None;
    for p in glob_names(&wiki, "wiki-", ".md") {
        let bytes = std::fs::read(&p).map_err(|e| Crash(format!("OSError: {p}: {e}")))?;
        let text = String::from_utf8(bytes).map_err(|e| {
            Crash(format!(
                "UnicodeDecodeError: 'utf-8' codec can't decode {p}: {e}"
            ))
        })?;
        // Text mode turns every line end into `\n`.
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let sid = frontmatter_session_id(&text);
        if !sid.starts_with("codex-") {
            continue;
        }
        let mtime = mtime_of(Path::new(&p))?;
        if latest.as_ref().is_none_or(|(_, _, best)| mtime > *best) {
            latest = Some((p, sid, mtime));
        }
    }
    Ok(latest)
}

/// What `_hermes_worker_status` read: the job's own values, kept as JSON so they print the way
/// Python's `str()` prints them.
#[derive(Debug, Default)]
struct Worker {
    path: String,
    found: bool,
    enabled: bool,
    state: Value,
    last_status: Value,
    last_error: Value,
    last_run_at: Value,
    next_run_at: Value,
    script: Value,
}

/// `value or ""`, as text.
fn or_empty(v: &Value) -> String {
    if !pyfmt::truthy(v) {
        String::new()
    } else if v.is_array() || v.is_object() {
        pyfmt::py_repr_value(v)
    } else {
        pyfmt::py_str(v)
    }
}

/// `_hermes_worker_status`.
fn hermes_worker(env: &Env) -> Result<Worker, Crash> {
    let path = if env.in_container() {
        "/opt/data/cron/jobs.json".to_owned()
    } else {
        env.under_home(".hermes/cron/jobs.json")
    };
    let mut worker = Worker {
        path: path.clone(),
        ..Worker::default()
    };
    if !Path::new(&path).exists() {
        return Ok(worker);
    }
    let text = std::fs::read(&path).map_err(|e| Crash(format!("OSError: {path}: {e}")))?;
    let text = String::from_utf8(text).map_err(|e| Crash(format!("UnicodeDecodeError: {e}")))?;
    let data: Value = serde_json::from_str(&text)
        .map_err(|e| Crash(format!("json.decoder.JSONDecodeError: {e}")))?;
    let Value::Object(data) = data else {
        return Err(Crash(
            "AttributeError: jobs.json is not an object".to_owned(),
        ));
    };
    let jobs = match data.get("jobs") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => {
            return Err(Crash(
                "TypeError: jobs is not iterable as a list of jobs".to_owned(),
            ));
        }
    };
    for job in &jobs {
        let Value::Object(job) = job else {
            return Err(Crash(
                "AttributeError: job has no attribute 'get'".to_owned(),
            ));
        };
        if job.get("name").and_then(Value::as_str) == Some("codex-memory-ingest-worker") {
            let get = |k: &str| job.get(k).cloned().unwrap_or(Value::Null);
            worker.found = true;
            worker.enabled = job.get("enabled").is_none_or(pyfmt::truthy);
            worker.state = get("state");
            worker.last_status = get("last_status");
            worker.last_error = get("last_error");
            worker.last_run_at = get("last_run_at");
            worker.next_run_at = get("next_run_at");
            worker.script = get("script");
            return Ok(worker);
        }
    }
    Ok(worker)
}

/// `_host_worker_status`.
#[derive(Debug, Default)]
struct HostWorker {
    kind: String,
    found: bool,
    loaded: bool,
    path: String,
}

fn host_worker(env: &Env) -> Result<HostWorker, Crash> {
    match std::env::consts::OS {
        "macos" => {
            let path = env.under_home(&format!("Library/LaunchAgents/{HOST_WORKER_LABEL}.plist"));
            let uid = std::process::Command::new("id")
                .arg("-u")
                .output()
                .map_err(|e| Crash(format!("FileNotFoundError: id: {e}")))?;
            let uid = String::from_utf8_lossy(&uid.stdout).trim().to_owned();
            let loaded = std::process::Command::new("launchctl")
                .args(["print", &format!("gui/{uid}/{HOST_WORKER_LABEL}")])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map_err(|e| Crash(format!("FileNotFoundError: launchctl: {e}")))?
                .success();
            Ok(HostWorker {
                kind: "launchd".to_owned(),
                found: Path::new(&path).exists(),
                loaded,
                path,
            })
        }
        "linux" => {
            let out = std::process::Command::new("crontab")
                .arg("-l")
                .output()
                .map_err(|e| Crash(format!("FileNotFoundError: crontab: {e}")))?;
            let text = if out.status.success() {
                String::from_utf8_lossy(&out.stdout).into_owned()
            } else {
                String::new()
            };
            let has = text.contains(HOST_WORKER_LABEL);
            Ok(HostWorker {
                kind: "cron".to_owned(),
                found: has,
                loaded: has,
                path: "user crontab".to_owned(),
            })
        }
        other => Ok(HostWorker {
            kind: other.to_owned(),
            ..HostWorker::default()
        }),
    }
}

/// `_scheduler_ownership_issues` — exactly one of the launchd host worker and the hermes cron
/// worker may own the ingestion.
fn ownership_issues(host: &HostWorker, hermes: &Worker) -> Vec<String> {
    let host_active = host.found && host.loaded;
    let hermes_active = hermes.found && hermes.enabled;
    match (host_active, hermes_active) {
        (true, true) => vec![
            "dual codex scheduler active: launchd host worker AND hermes cron worker \
             are both enabled — pick one owner (launchd is canonical; disable the hermes job)"
                .to_owned(),
        ],
        (false, true) => vec![
            "non-canonical codex scheduler owns ingestion: hermes cron is active but \
             launchd (the canonical owner) is not loaded"
                .to_owned(),
        ],
        (false, false) => vec![
            "no codex ingestion scheduler active: neither launchd nor hermes cron is enabled"
                .to_owned(),
        ],
        (true, false) => Vec::new(),
    }
}

/// `_worker_readiness_issues` — only while hermes is the active scheduler.
fn worker_issues(worker: &Worker) -> Vec<String> {
    if !worker.enabled {
        return Vec::new();
    }
    let mut issues = Vec::new();
    let last = or_empty(&worker.last_status).to_lowercase();
    if last != "ok" && last != "success" {
        issues.push(format!(
            "hermes codex worker last_status={}",
            if last.is_empty() { "missing" } else { &last }
        ));
    }
    if pyfmt::truthy(&worker.last_error) {
        issues.push("hermes codex worker last_error set".to_owned());
    }
    let raw = or_empty(&worker.next_run_at).replace('Z', "+00:00");
    match (!raw.is_empty())
        .then(|| transcript::iso_epoch(&raw))
        .flatten()
    {
        None => issues.push("hermes codex worker next_run_at missing_or_invalid".to_owned()),
        Some(next) => {
            if next < now() {
                issues.push("hermes codex worker schedule stale".to_owned());
            }
        }
    }
    issues
}

/// `_marker_readiness_issues`.
fn marker_issues(marker: &MarkerStatus) -> Vec<String> {
    let mut issues = Vec::new();
    if marker.pending.stale > 0 {
        issues.push(format!(
            "stale codex pending markers={}",
            marker.pending.stale
        ));
    }
    if marker.retry.stale > 0 {
        issues.push(format!("stale codex retry markers={}", marker.retry.stale));
    }
    if marker.dead_letter.count > 0 {
        issues.push(format!(
            "codex dead-letter markers={}",
            marker.dead_letter.count
        ));
    }
    issues
}

/// `f"{size / 1024:.1f}"` for a byte count, exact (a tie rounds to the even tenth, as Python's
/// does on the same exact value).
fn size_kb(size: u64) -> String {
    let scaled = size * 10;
    let (mut tenths, rest) = (scaled / 1024, scaled % 1024);
    if rest > 512 || (rest == 512 && tenths % 2 == 1) {
        tenths += 1;
    }
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn lower(b: bool) -> &'static str {
    if b { "true" } else { "false" }
}

/// `_print_status` — `Ok(true)` when nothing needs attention.
pub fn print_status(
    env: &Env,
    view: &Env,
    knobs: &Knobs,
    source: &str,
    scan: &Scan,
    unmeasured: Option<&str>,
    out: &mut Outcome,
) -> Result<bool, Crash> {
    let marker = marker_status(view, &knobs.settings)?;
    let hermes = hermes_worker(env)?;
    let host = host_worker(env)?;
    let note = newest_codex_note(env)?;
    let next = match scan.todo.first() {
        Some(p) => Some((
            p,
            mtime_of(p)?,
            std::fs::metadata(p)
                .map_err(|e| Crash(e.to_string()))?
                .len(),
        )),
        None => None,
    };

    let s = &knobs.settings;
    say(out, &format!("[codex-status] source_dir={source}"));
    say(
        out,
        &format!(
            "[codex-status] marker_dir={}",
            markers::mark_dir(view).display()
        ),
    );
    say(
        out,
        &format!(
            "[codex-status] config window_h={} min_kb={} limit={} distill_clamp={} \
             stable_age_s={} include_rollouts={} include_subagents={}",
            py_g(s.window_hours),
            py_g(s.min_kb()),
            knobs.limit,
            knobs.clamp,
            py_g(s.stable_age_seconds),
            lower(knobs.include_rollouts),
            lower(knobs.include_subagents),
        ),
    );
    say(
        out,
        &format!(
            "[codex-status] sessions total={} queue_pending={} skipped_old={} skipped_new={} \
             skipped_small={} skipped_rollout={} skipped_marked={} skipped_subagent={}",
            scan.total,
            scan.todo.len(),
            scan.too_old,
            scan.too_new,
            scan.too_small,
            scan.rollout,
            scan.already_marked,
            scan.subagent,
        ),
    );
    match next {
        Some((path, mtime, size)) => say(
            out,
            &format!(
                "[codex-status] next_session id={} mtime={} size_kb={} path={}",
                session_id_of(path),
                format_mtime(mtime),
                size_kb(size),
                path.display()
            ),
        ),
        None => say(out, "[codex-status] next_session none"),
    }
    say(
        out,
        &format!(
            "[codex-status] markers done={} pending={} retry={} dead_letter={} \
             stale_pending={} stale_retry={}",
            marker.done.count,
            marker.pending.count,
            marker.retry.count,
            marker.dead_letter.count,
            marker.pending.stale,
            marker.retry.stale,
        ),
    );
    for (label, family) in [
        ("done", &marker.done),
        ("pending", &marker.pending),
        ("retry", &marker.retry),
        ("dead_letter", &marker.dead_letter),
    ] {
        if let Some((path, mtime)) = &family.newest {
            say(
                out,
                &format!(
                    "[codex-status] newest_{label} mtime={} path={}",
                    format_mtime(*mtime),
                    path.display()
                ),
            );
        }
    }
    say(
        out,
        &format!(
            "[codex-status] worker found={} enabled={} state={} last_status={} last_error={} \
             last_run_at={} next_run_at={} script={} path={}",
            lower(hermes.found),
            lower(hermes.enabled),
            or_empty(&hermes.state),
            or_empty(&hermes.last_status),
            or_empty(&hermes.last_error),
            or_empty(&hermes.last_run_at),
            or_empty(&hermes.next_run_at),
            or_empty(&hermes.script),
            hermes.path,
        ),
    );
    say(
        out,
        &format!(
            "[codex-status] host_worker found={} loaded={} kind={} path={}",
            lower(host.found),
            lower(host.loaded),
            host.kind,
            host.path
        ),
    );
    let mut issues = ownership_issues(&host, &hermes);
    issues.extend(worker_issues(&hermes));
    issues.extend(marker_issues(&marker));
    // Not measured is not zero: a session folder that could not be read says so, in red.
    issues.extend(unmeasured.map(str::to_owned));
    // A lock nobody released and nobody reclaimed: the next run takes it over, but a collector
    // that never runs leaves it for ever, and green would hide that.
    issues.extend(super::collect_codex::stale_lock_issue(view, knobs.lock_ttl));
    for issue in &issues {
        say(out, &format!("[codex-status] readiness_issue {issue}"));
    }
    match note {
        Some((path, sid, mtime)) => say(
            out,
            &format!(
                "[codex-status] newest_note session_id={sid} mtime={} path={path}",
                format_mtime(mtime)
            ),
        ),
        None => say(out, "[codex-status] newest_note none"),
    }
    Ok(issues.is_empty())
}

/// The `collector_status` event and the `--strict` verdict; `Ok(1)` when strict and not ready.
pub async fn finish(
    env: &Env,
    view: &Env,
    knobs: &Knobs,
    run_id: &str,
    source_present: bool,
    scan: &Scan,
    ready: bool,
    strict: bool,
    out: &mut Outcome,
) -> Result<i32, Crash> {
    let status = if ready || !strict { "ok" } else { "failed" };
    let mut fields = vec![
        ("run_id", json!(run_id)),
        ("agent", json!("codex")),
        ("source_present", json!(source_present)),
        ("ready", json!(ready)),
        ("strict", json!(strict)),
        ("total", json!(scan.total)),
        ("queue_pending", json!(scan.todo.len())),
    ];
    if source_present {
        let marker = marker_status(view, &knobs.settings)?;
        fields.extend([
            ("skipped_old", json!(scan.too_old)),
            ("skipped_new", json!(scan.too_new)),
            ("skipped_small", json!(scan.too_small)),
            ("skipped_rollout", json!(scan.rollout)),
            ("skipped_marked", json!(scan.already_marked)),
            ("skipped_subagent", json!(scan.subagent)),
            ("marker_done", json!(marker.done.count)),
            ("marker_pending", json!(marker.pending.count)),
            ("marker_retry", json!(marker.retry.count)),
            ("marker_dead_letter", json!(marker.dead_letter.count)),
            ("marker_stale_pending", json!(marker.pending.stale)),
            ("marker_stale_retry", json!(marker.retry.stale)),
        ]);
    } else {
        // The missing-folder report writes zeros whatever the markers say.
        fields.extend([
            ("skipped_new", json!(0)),
            ("marker_pending", json!(0)),
            ("marker_retry", json!(0)),
            ("marker_dead_letter", json!(0)),
        ]);
    }
    event(
        env,
        COMPONENT,
        "collector_status",
        status,
        fields,
        readiness_fields(ready),
        out,
    )
    .await;
    if strict && !ready {
        out.warn("[codex-status] readiness failed: worker/marker state is not ready");
        return Ok(1);
    }
    Ok(0)
}
