//! What the two session collectors share (`agents/codex/collect-sessions.py` and
//! `agents/schedulers/collect-sessions.py`): the `boring.json` `collect` block with its env
//! overrides, the file walks, the write-door check, the run events and the small Python formats
//! their stdout is made of.
//!
//! The collectors do not start a hook process per session: they call the hook in their own
//! process (`codex_distill::run`, `distill::run`). Everything a collector prints goes into an
//! [`Outcome`] and leaves in one piece when the run ends, stdout and stderr each in order.

// Python's numbers are floats here and a clock or a count never gets near 2^52; `.jsonl` is the
// one spelling the collectors write and glob (`*.jsonl`) is case-sensitive too.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::case_sensitive_file_extension_comparisons,
    clippy::format_push_string
)]

use super::engine::Client;
use super::pyfmt::{py_repr_value, strip};
use super::{Crash, Env, Outcome, events, repo_table};
use crate::workflow::{MEMORY_INGEST_GRAPH, WorkflowNode, WorkflowOutcome};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `collect` after the file and the env have both spoken (`config.Collect`).
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    pub window_hours: f64,
    pub min_bytes: i64,
    pub stable_age_seconds: f64,
    pub pending_ttl: f64,
    pub retry_ttl: f64,
}

struct Key {
    name: &'static str,
    default: Option<i64>,
    min: i64,
    envs: &'static [&'static str],
    factor: f64,
}

/// `_COLLECT_DEFAULTS`, `_MINIMUM` and `_COLLECT_ENV`, in the order `_resolve` walks them.
const KEYS: [Key; 5] = [
    Key {
        name: "window_hours",
        default: Some(720),
        min: 1,
        envs: &["COLLECT_WINDOW_HOURS"],
        factor: 1.0,
    },
    Key {
        name: "min_bytes",
        default: Some(20480),
        min: 0,
        envs: &["COLLECT_MIN_KB"],
        factor: 1024.0,
    },
    Key {
        name: "stable_age_seconds",
        default: Some(1800),
        min: 0,
        envs: &["COLLECT_STABLE_AGE_SECONDS"],
        factor: 1.0,
    },
    Key {
        name: "pending_ttl_seconds",
        default: Some(1800),
        min: 1,
        envs: &["COLLECT_PENDING_TTL", "INGEST_PENDING_TTL"],
        factor: 1.0,
    },
    Key {
        name: "retry_ttl_seconds",
        default: None,
        min: 1,
        envs: &["COLLECT_RETRY_TTL", "INGEST_RETRY_TTL"],
        factor: 1.0,
    },
];

/// `config._env_number` — the first name with a non-blank value; a number `>= 0` (`> 0` for the
/// `*_HOURS` names) times `factor`.
fn env_number(env: &Env, names: &[&str], factor: f64) -> Result<Option<f64>, String> {
    for name in names {
        let Some(raw) = env.get(name).filter(|r| !strip(r).is_empty()) else {
            continue;
        };
        let number = strip(raw).parse::<f64>().map_err(|_| {
            format!(
                "{name} must be a number, got {}",
                crate::verdict_window::py_repr(raw)
            )
        })?;
        if number < 0.0 || (number == 0.0 && name.ends_with("_HOURS")) {
            return Err(format!(
                "{name} must be > 0, got {}",
                crate::verdict_window::py_repr(raw)
            ));
        }
        return Ok(Some(number * factor));
    }
    Ok(None)
}

/// Why the settings did not load: the config refused (`sys.exit("[collect] …")`), or the file had
/// a shape Python dies on with a traceback.
#[derive(Debug)]
pub enum LoadError {
    Refused(String),
    Crash(Crash),
}

impl LoadError {
    /// The stderr line for `who`'s run.
    #[must_use]
    pub fn line(&self, who: &str) -> String {
        match self {
            Self::Refused(reason) => format!("[collect] {reason}"),
            Self::Crash(c) => format!("[{who}] crashed: {c}"),
        }
    }
}

impl Settings {
    /// `config.collect()`.
    pub fn load(env: &Env, stderr: &mut String) -> Result<Self, LoadError> {
        let cfg = match repo_table::load_doc(env, stderr) {
            None => Map::new(),
            Some(Value::Object(m)) => m,
            Some(_) => {
                return Err(LoadError::Crash(Crash(
                    "AttributeError: boring.json is not an object".to_owned(),
                )));
            }
        };
        let given = match cfg.get("collect") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(other) => {
                return Err(LoadError::Refused(format!(
                    "boring.json collect must be an object, got {}",
                    py_repr_value(other)
                )));
            }
        };
        let mut unknown: Vec<&String> = given
            .keys()
            .filter(|k| !KEYS.iter().any(|key| key.name == k.as_str()))
            .collect();
        unknown.sort();
        for key in unknown {
            stderr.push_str(&format!(
                "[boring_config] warning: unknown field '{key}' in boring.json collect\n"
            ));
        }
        let mut resolved: Vec<Option<f64>> = Vec::new();
        for key in &KEYS {
            let mut value = match given.get(key.name) {
                None => key.default.map(|d| d as f64),
                Some(Value::Null) => None,
                Some(v) => {
                    let whole = match v {
                        Value::Number(n) => n.as_i64().filter(|n| *n >= key.min),
                        _ => None,
                    };
                    let Some(whole) = whole else {
                        return Err(LoadError::Refused(format!(
                            "boring.json collect.{} must be an integer >= {}, got {}",
                            key.name,
                            key.min,
                            py_repr_value(v)
                        )));
                    };
                    Some(whole as f64)
                }
            };
            if let Some(number) =
                env_number(env, key.envs, key.factor).map_err(LoadError::Refused)?
            {
                value = Some(number);
            }
            resolved.push(value);
        }
        let missing = || {
            LoadError::Crash(Crash(
                "TypeError: boring.json collect value is null".to_owned(),
            ))
        };
        let pending = resolved[3].ok_or_else(missing)?;
        Ok(Self {
            window_hours: resolved[0].ok_or_else(missing)?,
            min_bytes: resolved[1].ok_or_else(missing)? as i64,
            stable_age_seconds: resolved[2].ok_or_else(missing)?,
            pending_ttl: pending,
            retry_ttl: resolved[4].unwrap_or(pending),
        })
    }

    /// `MIN_KB = _collect.min_bytes / 1024`.
    #[must_use]
    pub fn min_kb(&self) -> f64 {
        self.min_bytes as f64 / 1024.0
    }

    /// `size >= MIN_KB * 1024`, the float way Python writes it.
    #[must_use]
    pub fn big_enough(&self, size: u64) -> bool {
        size as f64 >= self.min_kb() * 1024.0
    }
}

/// `int(os.environ.get("COLLECT_LIMIT") or "1")`.
pub fn limit(env: &Env) -> Result<i64, Crash> {
    match env.nonempty("COLLECT_LIMIT") {
        None => Ok(1),
        Some(raw) => strip(raw).parse::<i64>().map_err(|_| {
            Crash(format!(
                "ValueError: invalid literal for int() with base 10: {raw:?}"
            ))
        }),
    }
}

/// `items[:n]` with Python's reading of a negative `n` (all but the last `-n`).
#[must_use]
pub fn head<T>(items: &[T], n: i64) -> &[T] {
    let len = i64::try_from(items.len()).unwrap_or(i64::MAX);
    let end = if n >= 0 { n.min(len) } else { (len + n).max(0) };
    &items[..usize::try_from(end).unwrap_or(0)]
}

/// `format(x, "g")`.
#[must_use]
pub fn py_g(x: f64) -> String {
    if x == 0.0 {
        return "0".to_owned();
    }
    if x.is_nan() {
        return "nan".to_owned();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    let sci = format!("{x:.5e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: &str| {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            s.to_owned()
        }
    };
    if !(-4..6).contains(&exp) {
        let sign = if exp < 0 { '-' } else { '+' };
        return format!("{}e{sign}{:02}", trim(mantissa), exp.abs());
    }
    let places = usize::try_from(5 - exp).unwrap_or(0);
    trim(&format!("{x:.places$}"))
}

/// `time.time()`.
#[must_use]
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// A line of stdout.
pub fn say(out: &mut Outcome, line: &str) {
    out.stdout.push_str(line);
    out.stdout.push('\n');
}

/// Test builds only (the `test-knobs` feature, which no shipped build enables): a hook whose input
/// names `$DRUDGE_TEST_PANIC_HOOK` panics, so a test can see what a collector does with a session
/// whose hook dies. Without the feature this is nothing.
#[cfg(feature = "test-knobs")]
#[allow(clippy::panic)]
pub(super) fn test_panic(stdin: &str, env: &Env) {
    if let Some(who) = env.nonempty("DRUDGE_TEST_PANIC_HOOK")
        && stdin.contains(who)
    {
        panic!("DRUDGE_TEST_PANIC_HOOK: {who}");
    }
}

#[cfg(not(feature = "test-knobs"))]
pub(super) fn test_panic(_stdin: &str, _env: &Env) {}

/// Test builds only: leave the process after the first session of a batch, as a run that is killed
/// half way does, so a test can see which lines had reached the terminal by then.
#[cfg(feature = "test-knobs")]
pub(super) fn test_exit_after_first(env: &Env, finished: usize) {
    if env.nonempty("DRUDGE_TEST_EXIT_AFTER_FIRST").is_some() && finished >= 1 {
        std::process::exit(9);
    }
}

#[cfg(not(feature = "test-knobs"))]
pub(super) fn test_exit_after_first(_env: &Env, _finished: usize) {}

static LIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The command line asks for what a collector says to reach the terminal (or the launchd log) as
/// it happens: a batch that is killed half way has still said what it finished. Tests leave it
/// off and read the whole [`Outcome`] at the end.
pub fn set_live(on: bool) {
    LIVE.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Write what the run has said so far, if live, and forget it so the end does not repeat it.
pub fn flush_live(out: &mut Outcome) {
    use std::io::Write as _;
    if !LIVE.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let _ = std::io::stderr().write_all(out.stderr.as_bytes());
    let _ = std::io::stdout().write_all(out.stdout.as_bytes());
    let _ = std::io::stdout().flush();
    out.stderr.clear();
    out.stdout.clear();
}

/// `uuid.uuid4()` — 16 random bytes with the version and variant bits set.
fn uuid4() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seed = format!(
        "{}-{}-{}-{:p}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        &COUNTER
    );
    let mut bytes: [u8; 16] = [0; 16];
    bytes.copy_from_slice(&Sha256::digest(seed.as_bytes())[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

/// `events.new_run_id(component)`.
#[must_use]
pub fn new_run_id(component: &str) -> String {
    format!("{component}-{}", uuid4())
}

/// `workflow_contract.fields(node, outcome)`.
pub(crate) fn workflow(node: WorkflowNode, outcome: WorkflowOutcome) -> Vec<(&'static str, Value)> {
    vec![
        ("workflow", json!(MEMORY_INGEST_GRAPH.name)),
        ("workflow_node", json!(node.as_str())),
        ("workflow_outcome", json!(outcome.as_str())),
    ]
}

/// `workflow_contract.readiness_fields(ready)`.
#[must_use]
pub fn readiness_fields(ready: bool) -> Vec<(&'static str, Value)> {
    workflow(
        WorkflowNode::ReadinessProjected,
        if ready {
            WorkflowOutcome::Pass
        } else {
            WorkflowOutcome::Fail
        },
    )
}

/// `workflow_contract.collector_run_fields(status, batch)`.
#[must_use]
pub fn run_fields(status: &str, batch: usize) -> Vec<(&'static str, Value)> {
    match (status, batch) {
        ("ok", 0) => readiness_fields(true),
        ("ok", _) => workflow(WorkflowNode::DoneMarked, WorkflowOutcome::Continue),
        _ => workflow(WorkflowNode::RetryMarked, WorkflowOutcome::Fail),
    }
}

/// One collector event: the given fields in the order Python's keywords have, then the workflow
/// three.
pub async fn event(
    env: &Env,
    component: &str,
    name: &str,
    status: &str,
    fields: Vec<(&'static str, Value)>,
    workflow_fields: Vec<(&'static str, Value)>,
    out: &mut Outcome,
) {
    let mut all = fields;
    all.extend(workflow_fields);
    events::try_append(env, component, name, status, &all, out).await;
}

/// `engine.check_drudge_writable(DrudgeClient())` — `None` when the door can take a write, else why
/// not (the text after `write door closed: `).
pub async fn write_door_closed(env: &Env) -> Result<Option<String>, Crash> {
    write_door_closed_with(env, Duration::from_secs(5), 1).await
}

/// [`write_door_closed`] with the client the caller builds: the ingest worker's is
/// `DrudgeClient(timeout=15.0, retries=0)`.
pub async fn write_door_closed_with(
    env: &Env,
    timeout: Duration,
    retries: u32,
) -> Result<Option<String>, Crash> {
    let health = match Client::new(&env.door_url(), timeout, retries) {
        Ok(client) => client.get("/health").await,
        Err(failure) => Err(failure),
    };
    let health = match health {
        Ok(h) => h,
        Err(failure) => return Ok(Some(format!("drudge /health unreachable: {failure}"))),
    };
    let Value::Object(health) = health else {
        return Err(Crash(
            "AttributeError: health reply has no attribute 'get'".to_owned(),
        ));
    };
    if health.get("db_healthy") == Some(&Value::Bool(false)) {
        return Ok(Some(
            "drudge reports db_healthy=false — postgres is degraded, writes would fail".to_owned(),
        ));
    }
    if health.contains_key("db_healthy")
        && health.get("status").and_then(Value::as_str) == Some("degraded")
    {
        return Ok(Some(
            "drudge reports status='degraded' — writes would fail".to_owned(),
        ));
    }
    Ok(None)
}

fn visible(name: &str) -> bool {
    !name.starts_with('.')
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !visible(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if depth < 64 {
                walk(&path, depth + 1, out);
            }
        } else if name.ends_with(".jsonl") {
            out.push(path);
        }
    }
}

/// `glob.glob(os.path.join(dir, "**", "*.jsonl"), recursive=True)` — hidden names are skipped and
/// links followed, as glob does.
#[must_use]
pub fn glob_jsonl_recursive(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk(dir, 0, &mut out);
    out
}

/// `glob.glob(os.path.join(dir, "*", "*.jsonl"))` — one folder down only.
#[must_use]
pub fn glob_jsonl_one_down(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut folders: Vec<_> = entries.flatten().collect();
    folders.sort_by_key(std::fs::DirEntry::file_name);
    let mut out = Vec::new();
    for folder in folders {
        if !visible(&folder.file_name().to_string_lossy()) || !folder.path().is_dir() {
            continue;
        }
        let Ok(inner) = std::fs::read_dir(folder.path()) else {
            continue;
        };
        let mut files: Vec<_> = inner.flatten().collect();
        files.sort_by_key(std::fs::DirEntry::file_name);
        for file in files {
            let name = file.file_name().to_string_lossy().into_owned();
            if visible(&name) && name.ends_with(".jsonl") {
                out.push(file.path());
            }
        }
    }
    out
}

/// `os.path.getmtime`.
pub fn mtime_of(path: &Path) -> Result<f64, Crash> {
    super::markers::mtime(path).ok_or_else(|| {
        Crash(format!(
            "FileNotFoundError: [Errno 2] No such file or directory: '{}'",
            path.display()
        ))
    })
}

/// `os.path.getsize`.
pub fn size_of(path: &Path) -> Result<u64, Crash> {
    std::fs::metadata(path)
        .map(|m| m.len())
        .map_err(|e| Crash(format!("OSError: {e}")))
}

/// `os.path.splitext(os.path.basename(path))[0]` for a `.jsonl` file.
#[must_use]
pub fn session_id_of(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.strip_suffix(".jsonl").unwrap_or(&name).to_owned()
}

/// The first `n` lines of a file, line ends cut off — what `readline()` called `n` times returns.
pub fn first_lines(path: &Path, n: usize) -> std::io::Result<Vec<String>> {
    let mut reader = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut lines = Vec::new();
    for _ in 0..n {
        let mut raw = Vec::new();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&raw).into_owned();
        lines.push(text.trim_end_matches(['\n', '\r']).to_owned());
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn g_format_is_pythons() {
        assert_eq!(py_g(720.0), "720");
        assert_eq!(py_g(20.0), "20");
        assert_eq!(py_g(0.5), "0.5");
        assert_eq!(py_g(1800.0), "1800");
        assert_eq!(py_g(900.0), "900");
        assert_eq!(py_g(100_000.0), "100000");
        assert_eq!(py_g(1_000_000.0), "1e+06");
        assert_eq!(py_g(1_234_567.0), "1.23457e+06");
        assert_eq!(py_g(0.0001), "0.0001");
        assert_eq!(py_g(0.00001), "1e-05");
        assert_eq!(py_g(0.0), "0");
    }

    #[test]
    fn a_slice_head_reads_negative_counts_like_python() {
        let items = [1, 2, 3, 4];
        assert_eq!(head(&items, 2), &[1, 2]);
        assert_eq!(head(&items, 0), &[] as &[i32]);
        assert_eq!(head(&items, -1), &[1, 2, 3]);
        assert_eq!(head(&items, -9), &[] as &[i32]);
        assert_eq!(head(&items, 9), &[1, 2, 3, 4]);
    }

    #[test]
    fn a_run_id_is_a_uuid4() {
        let id = new_run_id("codex-collector");
        let uuid = id.strip_prefix("codex-collector-").unwrap();
        assert_eq!(uuid.len(), 36);
        assert_eq!(&uuid[14..15], "4");
        assert_ne!(id, new_run_id("codex-collector"));
    }
}
