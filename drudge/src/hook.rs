//! `drudge hook <recall|rules>` — the Claude Code UserPromptSubmit hooks, answered by the engine
//! binary instead of `hooks/recall.py` and `hooks/rules.py`.
//!
//! The Python hooks stay the reference: same stdin JSON in, same stdout bytes and exit code out,
//! same requests to the door, same side files (the injection ledger, the repo table, the event
//! spool). `tests/hook_parity.rs` runs both on one recorded corpus against a fake engine.
//!
//! The hook never opens a database and never reads `boring.json` through [`crate::config`]:
//! it speaks HTTP to the door like every other client, and the one config read it needs
//! (repo rules for the repo table) is the loose one the Python `boring_config.load()` does.

pub mod codex_distill;
pub mod collect;
pub mod collect_claude;
pub mod collect_codex;
pub mod collect_status;
pub mod distill;
pub mod engine;
pub mod events;
pub mod hermes_card;
pub mod hermes_memory;
pub mod ledger;
pub mod markers;
pub mod pyfmt;
pub mod queue;
pub mod recall;
pub mod repo_table;
pub mod rules;
pub mod session_start;
pub mod transcript;
pub mod uptake;

use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::LazyLock;

/// A hook run's result: the bytes for stdout, the lines for stderr, the process exit code.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub stdout: String,
    pub stderr: String,
    pub exit: i32,
}

impl Outcome {
    pub(crate) fn warn(&mut self, line: &str) {
        self.stderr.push_str(line);
        self.stderr.push('\n');
    }

    /// Python dies with a traceback and exit 1 where the payload has a shape the hook does not
    /// handle (a JSON list as stdin, a non-string prompt). Same exit code, no stdout.
    pub(crate) fn crashed(crash: &Crash) -> Self {
        Self {
            stdout: String::new(),
            stderr: format!("[drudge-hook] {crash}\n"),
            exit: 1,
        }
    }
}

/// A shape Python raises on and Rust refuses the same way: the run ends with exit 1.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Crash(pub String);

/// The environment the hook reads, captured once so tests can hand it a fake one.
#[derive(Debug, Clone, Default)]
pub struct Env {
    vars: HashMap<String, String>,
    /// The checkout this binary sits in (`<root>/drudge/target/<profile>/drudge`), the place
    /// Python's `_repo_root()` names. `None` when the binary is somewhere else.
    checkout_root: Option<std::path::PathBuf>,
    /// Where the markers live when it is not under `$HOME` — the hermes container mirrors the
    /// host's cache at `/host/.cache/boring-distill` (`markers.set_mark_dir`).
    mark_dir: Option<std::path::PathBuf>,
    /// Where the host's home is mounted inside the hermes container; `/host` unless a test says
    /// otherwise, since a test cannot make a folder at the root.
    host_mount: Option<std::path::PathBuf>,
    /// Set by a caller that gave up on this run (a time limit): from then on the run writes
    /// nothing to the queue or the markers, whatever it was still in the middle of reading.
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

/// `<root>` of an executable path shaped `<root>/drudge/target/<profile>/drudge`.
fn checkout_root_of(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let profile_dir = exe.parent()?;
    let target = profile_dir.parent()?;
    let drudge = target.parent()?;
    let named = |p: &std::path::Path, n: &str| p.file_name().is_some_and(|f| f == n);
    (named(target, "target") && named(drudge, "drudge"))
        .then(|| drudge.parent().map(std::path::Path::to_path_buf))
        .flatten()
}

impl Env {
    #[must_use]
    pub fn from_process() -> Self {
        let checkout_root = std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .ok()
            .and_then(|exe| checkout_root_of(&exe));
        Self {
            vars: std::env::vars().collect(),
            checkout_root,
            mark_dir: None,
            host_mount: None,
            cancel: None,
        }
    }

    /// This environment tied to `flag`: once the flag is set, [`Env::cancelled`] is true.
    #[must_use]
    pub fn with_cancel(&self, flag: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Self {
        let mut next = self.clone();
        next.cancel = Some(flag);
        next
    }

    /// The caller of this run has given up on it: write nothing more.
    #[must_use]
    pub fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|f| f.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// This environment with one more variable set — `env = dict(os.environ); env[name] = value`
    /// for a collector that runs the hook in its own process.
    #[must_use]
    pub fn with_var(&self, name: &str, value: &str) -> Self {
        let mut next = self.clone();
        next.vars.insert(name.to_owned(), value.to_owned());
        next
    }

    /// This environment reading and writing its markers in `dir` (`markers.set_mark_dir`).
    #[must_use]
    pub fn with_mark_dir(&self, dir: &str) -> Self {
        let mut next = self.clone();
        next.mark_dir = Some(std::path::PathBuf::from(dir));
        next
    }

    /// The checkout root derived from the executable path, if it has that shape.
    #[must_use]
    pub fn checkout_root(&self) -> Option<&std::path::Path> {
        self.checkout_root.as_deref()
    }

    #[must_use]
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        Self {
            vars: pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            checkout_root: None,
            mark_dir: None,
            host_mount: None,
            cancel: None,
        }
    }

    /// This environment with the host's home mounted at `root` instead of `/host`.
    #[must_use]
    pub fn with_host_mount(&self, root: &str) -> Self {
        let mut next = self.clone();
        next.host_mount = Some(std::path::PathBuf::from(root));
        next
    }

    /// Where the host's home is mounted inside the container: `/host`.
    #[must_use]
    pub fn host_mount(&self) -> String {
        self.host_mount
            .as_ref()
            .map_or_else(|| "/host".to_owned(), |p| p.to_string_lossy().into_owned())
    }

    /// The marker directory set by [`Env::with_mark_dir`], if any.
    #[must_use]
    pub fn mark_dir_override(&self) -> Option<&std::path::Path> {
        self.mark_dir.as_deref()
    }

    /// `os.environ.get(name)` — empty is a value here, as in Python.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// `os.environ.get(name) or <default>` — an empty value counts as unset.
    #[must_use]
    pub fn nonempty(&self, name: &str) -> Option<&str> {
        self.get(name).filter(|v| !v.is_empty())
    }

    #[must_use]
    pub fn home(&self) -> String {
        // `os.path.expanduser("~")`: $HOME, else the password database's entry for this user.
        self.nonempty("HOME").map_or_else(
            || {
                std::env::home_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
            },
            str::to_owned,
        )
    }

    /// `os.path.expanduser("~/…")`.
    #[must_use]
    pub fn under_home(&self, rest: &str) -> String {
        format!("{}/{rest}", self.home())
    }

    /// `ohmyboring.config.door_url()` — where every hook request goes.
    #[must_use]
    pub fn door_url(&self) -> String {
        self.nonempty("BORING_DOOR_URL").map_or_else(
            || {
                if self.in_container() {
                    "http://boring-door:7710".to_owned()
                } else {
                    "http://localhost:7710".to_owned()
                }
            },
            str::to_owned,
        )
    }

    /// `ohmyboring.config._in_container()`.
    #[must_use]
    pub fn in_container(&self) -> bool {
        self.get("BORING_IN_CONTAINER")
            .is_some_and(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes"))
    }
}

/// `int(os.environ.get(name) or default)`.
pub(crate) fn env_int(env: &Env, name: &str, default: i64) -> Result<i64, Crash> {
    match env.nonempty(name) {
        None => Ok(default),
        Some(raw) => pyfmt::strip(raw)
            .parse::<i64>()
            .map_err(|_| Crash(format!("{name}={raw:?} is not an integer"))),
    }
}

/// `float(os.environ.get(name) or default)`.
pub(crate) fn env_float(env: &Env, name: &str, default: f64) -> Result<f64, Crash> {
    match env.nonempty(name) {
        None => Ok(default),
        Some(raw) => pyfmt::strip(raw)
            .parse::<f64>()
            .map_err(|_| Crash(format!("{name}={raw:?} is not a number"))),
    }
}

/// The stdin object a hook reads. `Ok(None)` is "not JSON" (a warning, exit 0, as in Python); a
/// JSON value that is not an object is a crash, because `data.get` raises on it.
pub(crate) fn parse_stdin(
    stdin: &str,
    tag: &str,
    out: &mut Outcome,
) -> Result<Option<Map<String, Value>>, Crash> {
    match serde_json::from_str::<Value>(stdin) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) => Err(Crash("stdin JSON is not an object".to_owned())),
        Err(e) => {
            out.warn(&format!("[{tag}] invalid stdin JSON: {e}"));
            Ok(None)
        }
    }
}

/// `(data.get(key) or "")` where the result must be a string: a falsy value reads as empty, a
/// truthy non-string is the `AttributeError` Python raises on `.strip()`.
pub(crate) fn str_or_empty<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str, Crash> {
    match obj.get(key) {
        Some(Value::String(s)) => Ok(s),
        Some(v) if !pyfmt::truthy(v) => Ok(""),
        None => Ok(""),
        Some(_) => Err(Crash(format!("{key} is not a string"))),
    }
}

/// The harness-injected openings the hooks skip (`agents/shared/harness_prefixes.py`).
pub(crate) const HARNESS_PREFIXES: [&str; 4] = [
    "<task-notification>",
    "Another Claude session sent a message",
    "<agent-message",
    "<cross-session-message",
];

static IMAGE_PLACEHOLDER: LazyLock<Result<regex::Regex, regex::Error>> =
    LazyLock::new(|| regex::Regex::new(r"\[Image #\d+\]"));

/// `recall._is_injection` — text the harness wrote rather than the owner typed. `prompt` is
/// already stripped.
pub(crate) fn is_injection(prompt: &str) -> bool {
    if HARNESS_PREFIXES.iter().any(|p| prompt.starts_with(p)) {
        return true;
    }
    if prompt.is_empty() {
        return false;
    }
    match &*IMAGE_PLACEHOLDER {
        Ok(re) => pyfmt::strip(&re.replace_all(prompt, "")).is_empty(),
        Err(_) => false,
    }
}
