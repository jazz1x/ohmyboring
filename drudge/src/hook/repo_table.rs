//! The cwd → (origin, repo) table (`agents/shared/repo_table.py` + `distill_core.record_repo`).
//!
//! The ingest worker runs in a container with no `/Users/...` mounted, so it cannot ask git about
//! a transcript's cwd; the host hook can, and leaves the answer here as one file per cwd under
//! `~/.cache/boring-distill`. The recall hook fills a missing entry after it has printed.
//!
//! Repo rules come from `boring.json` read as loose JSON, the way `boring_config.load()` does —
//! not through `crate::config`, whose matching order differs (it tries every remote before any
//! cwd) and whose loader refuses what Python tolerates.

use super::{Crash, Env, pyfmt};
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(5);

fn mark_dir(env: &Env) -> String {
    super::markers::mark_dir(env).to_string_lossy().into_owned()
}

fn entry_path(env: &Env, cwd: &str) -> PathBuf {
    let key = hex::encode(Sha256::digest(cwd.as_bytes()));
    Path::new(&mark_dir(env)).join(format!("repo-{}.json", &key[..24]))
}

/// One stat — the recall hook calls this on every prompt.
#[must_use]
pub fn has(env: &Env, cwd: &str) -> bool {
    !cwd.is_empty() && entry_path(env, cwd).exists()
}

/// Atomic overwrite (temp file + rename): a reader sees the old entry or the new, never half.
pub fn write(env: &Env, cwd: &str, origin: &str, repo: &str) -> std::io::Result<()> {
    let tmp = stage(env, &entry_body(&pyfmt::J::str(cwd), origin, repo))?;
    std::fs::rename(&tmp, entry_path(env, cwd)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn entry_body(cwd: &pyfmt::J, origin: &str, repo: &str) -> String {
    pyfmt::dumps(
        &pyfmt::J::obj([
            ("cwd", cwd.clone()),
            ("origin", pyfmt::J::str(origin)),
            ("repo", pyfmt::J::str(repo)),
        ]),
        true,
        false,
    )
}

/// `tempfile.mkstemp(dir=MARK_DIR, prefix=".repo-", suffix=".tmp")` holding `body`: the table
/// folder is made first, the file is `.repo-<8 random chars>.tmp` (pid and clock only feed the
/// randomness) and mode 0600.
fn stage(env: &Env, body: &str) -> std::io::Result<PathBuf> {
    let dir = mark_dir(env);
    std::fs::create_dir_all(&dir)?;
    let seed = format!(
        "{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let random = &hex::encode(Sha256::digest(seed.as_bytes()))[..8];
    let tmp = Path::new(&dir).join(format!(".repo-{random}.tmp"));
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(body.as_bytes())?;
    }
    Ok(tmp)
}

/// `repo_table.read` — `(origin, repo)` for `cwd`, or `None` when the table has no entry or an
/// unreadable one.
#[must_use]
pub fn read(env: &Env, cwd: &str) -> Option<(String, String)> {
    if cwd.is_empty() {
        return None;
    }
    let text = std::fs::read_to_string(entry_path(env, cwd)).ok()?;
    let entry: Value = serde_json::from_str(&text).ok()?;
    Some((
        pyfmt::py_str(entry.get("origin")?),
        pyfmt::py_str(entry.get("repo")?),
    ))
}

/// `repo_table.read_nearest` — the exact entry for `cwd`, else the entry of the longest table
/// folder `cwd` sits under. A subagent worktree appears mid-session and no host hook runs inside
/// it, so only its main root is in the table. The match is on path components: `/a/b` is not a
/// prefix of `/a/bc`, and a sibling folder (`x.worktrees/c21`) is not under the root.
///
/// An entry that is not a table entry (not an object, no `cwd`) is stepped over; Python raises on
/// a file that holds a list and the whole worker tick dies with it.
#[must_use]
#[allow(clippy::case_sensitive_file_extension_comparisons)]
pub fn read_nearest(env: &Env, cwd: &str) -> Option<(String, String)> {
    if cwd.is_empty() {
        return None;
    }
    if let Some(exact) = read(env, cwd) {
        return Some(exact);
    }
    let mut names: Vec<String> = std::fs::read_dir(mark_dir(env))
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("repo-") && n.ends_with(".json"))
        .collect();
    names.sort();
    let mut best: Option<(usize, (String, String))> = None;
    for name in names {
        let Ok(text) = std::fs::read_to_string(Path::new(&mark_dir(env)).join(&name)) else {
            continue;
        };
        let Ok(entry) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let (Some(folder), Some(origin), Some(repo)) =
            (entry.get("cwd"), entry.get("origin"), entry.get("repo"))
        else {
            continue;
        };
        let folder = pyfmt::py_str(folder);
        let folder = folder.trim_end_matches('/');
        let under = !folder.is_empty() && cwd.starts_with(&format!("{folder}/"));
        if under && best.as_ref().is_none_or(|(len, _)| folder.len() > *len) {
            best = Some((folder.len(), (pyfmt::py_str(origin), pyfmt::py_str(repo))));
        }
    }
    best.map(|(_, found)| found)
}

struct Rule {
    matcher: String,
    name: String,
    origin: String,
}

/// `boring_config.load()` — `None` (the empty policy) on a missing or unreadable file, with the
/// same loud stderr line Python prints for a file that is there and broken. Python reads the file
/// on every call, so a caller that wants the same number of lines calls this the same number of
/// times.
pub(crate) fn load_doc(env: &Env, stderr: &mut String) -> Option<Value> {
    let path = discover_config(env)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) => Some(v),
            Err(e) => {
                let _ = writeln!(
                    stderr,
                    "[boring_config] {} is not valid JSON ({}:{}) — using empty policy",
                    path.display(),
                    e.line(),
                    e.column()
                );
                None
            }
        },
        Err(e) => {
            let _ = writeln!(
                stderr,
                "[boring_config] cannot read {}: {e} — using empty policy",
                path.display()
            );
            None
        }
    }
}

fn object_or_empty(doc: Option<Value>) -> Result<Map<String, Value>, String> {
    match doc {
        None => Ok(Map::new()),
        Some(Value::Object(m)) => Ok(m),
        Some(_) => Err("AttributeError: boring.json is not an object".to_owned()),
    }
}

/// What both distill hooks' imports do before they read stdin: the LLM adapter's module constants
/// and `note_lang()` each load `boring.json`.
pub(crate) fn import_time_notes(env: &Env, stderr: &mut String) -> Result<(), String> {
    // The LLM adapter's module constants read the `llm` block first: base url, model, api key,
    // each only when no environment variable answers before the file does.
    let answered = |names: &[&str]| names.iter().any(|n| env.nonempty(n).is_some());
    if !answered(&["BORING_DISTILL_BASE_URL", "BORING_LLM_BASE_URL"]) {
        load_doc(env, stderr);
    }
    if !answered(&["BORING_DISTILL_MODEL", "BORING_LLM_MODEL"]) {
        load_doc(env, stderr);
    }
    if !answered(&["BORING_DISTILL_API_KEY"]) {
        load_doc(env, stderr);
    }
    let cfg = object_or_empty(load_doc(env, stderr))?;
    let lang = cfg.get("note_lang").filter(|v| pyfmt::truthy(v));
    if let Some(raw) = lang
        && !matches!(raw.as_str(), Some("auto" | "ko" | "en" | "ja"))
    {
        let _ = writeln!(
            stderr,
            "[boring_config] note_lang {} is not one of en/ko/ja/auto — using auto",
            pyfmt::py_repr_value(raw)
        );
    }
    Ok(())
}

/// What the Claude distill hook's imports do before it reads stdin: the shared ones, then
/// `agent_config("claude-code")` loads `boring.json` once more. Returns the transcript format.
pub(crate) fn import_time_format(env: &Env, stderr: &mut String) -> Result<String, String> {
    import_time_notes(env, stderr)?;
    let cfg = object_or_empty(load_doc(env, stderr))?;
    let agents = match cfg.get("agents") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(v) if !pyfmt::truthy(v) => Vec::new(),
        Some(_) => return Err("TypeError: agents is not a list".to_owned()),
    };
    for agent in &agents {
        let Some(agent) = agent.as_object() else {
            return Err("AttributeError: agent entry is not an object".to_owned());
        };
        let enabled = agent.get("enabled").is_none_or(pyfmt::truthy);
        if agent.get("id").and_then(Value::as_str) == Some("claude-code") && enabled {
            return Ok(match agent.get("format") {
                Some(Value::String(f)) if !f.is_empty() => f.clone(),
                _ => "claude-json".to_owned(),
            });
        }
    }
    Ok("claude-json".to_owned())
}

/// `boring_config.load()["repos"]`, the rules as the hooks read them.
fn load_rules(env: &Env, stderr: &mut String) -> Vec<Rule> {
    let Some(doc) = load_doc(env, stderr) else {
        return Vec::new();
    };
    rules_of(&doc)
}

/// The rules the way `boring_config.classify` iterates them: a config that is JSON but not an
/// object, or a `repos` that is neither empty nor a list, is the `AttributeError`/`TypeError`
/// Python dies on.
fn load_rules_strict(env: &Env, stderr: &mut String) -> Result<Vec<Rule>, Crash> {
    match load_doc(env, stderr) {
        None => Ok(Vec::new()),
        Some(Value::Object(m)) => match m.get("repos") {
            None => Ok(Vec::new()),
            Some(v) if !pyfmt::truthy(v) => Ok(Vec::new()),
            Some(Value::Array(_)) => Ok(rules_of(&Value::Object(m))),
            Some(_) => Err(Crash("TypeError: repos is not a list".to_owned())),
        },
        Some(_) => Err(Crash(
            "AttributeError: boring.json is not an object".to_owned(),
        )),
    }
}

fn rules_of(doc: &Value) -> Vec<Rule> {
    let text = |rule: &Value, key: &str| {
        rule.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    doc.get("repos")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|r| Rule {
            matcher: text(r, "match"),
            name: text(r, "name"),
            origin: text(r, "origin"),
        })
        .collect()
}

/// `boring_config.discover_path()`: `$BORING_CONFIG`, then `$BORING_HOME/boring.json`, then the
/// boring.json of the checkout the binary sits in.
pub(crate) fn discover_config(env: &Env) -> Option<PathBuf> {
    let expand = |raw: &str| match raw.strip_prefix("~/") {
        Some(rest) => PathBuf::from(env.under_home(rest)),
        None => PathBuf::from(raw),
    };
    if let Some(p) = env
        .nonempty("BORING_CONFIG")
        .map(expand)
        .filter(|p| p.is_file())
    {
        return Some(p);
    }
    if let Some(home) = env.nonempty("BORING_HOME") {
        let p = expand(home).join("boring.json");
        if p.is_file() {
            return Some(p);
        }
    }
    // Python's `_repo_root()` is the checkout the code sits in. The binary's own path says the
    // same (`<root>/drudge/target/<profile>/drudge`); a binary elsewhere falls back to the
    // default install dir.
    let root = env.checkout_root().map_or_else(
        || PathBuf::from(env.under_home("oh-my-boring")),
        Path::to_path_buf,
    );
    let p = root.join("boring.json");
    p.is_file().then_some(p)
}

/// `boring_config.classify(cwd, remote_url)[0]` — the first rule whose matcher is a
/// case-insensitive substring of the remote URL or, failing that, of the cwd.
fn classify(rules: &[Rule], cwd: &str, remote: Option<&str>) -> String {
    if cwd.is_empty() {
        return "personal".to_owned();
    }
    for rule in rules {
        if rule.matcher.is_empty() {
            continue;
        }
        let needle = rule.matcher.to_lowercase();
        let remote_hit =
            remote.is_some_and(|r| !r.is_empty() && r.to_lowercase().contains(&needle));
        if remote_hit || cwd.to_lowercase().contains(&needle) {
            return if rule.origin.is_empty() {
                "personal".to_owned()
            } else {
                rule.origin.to_lowercase()
            };
        }
    }
    "personal".to_owned()
}

/// `boring_config.canonical_repo`.
fn canonical_repo(rules: &[Rule], raw: &str) -> String {
    let repo = pyfmt::strip(raw);
    if repo.is_empty() {
        return String::new();
    }
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let lowered = repo.to_lowercase();
    for rule in rules {
        let matcher = pyfmt::strip(&rule.matcher);
        let name = pyfmt::strip(&rule.name);
        if !matcher.is_empty() && !name.is_empty() && lowered.contains(&matcher.to_lowercase()) {
            return name.to_owned();
        }
    }
    if repo.contains('/') {
        let last = pyfmt::strip(repo.rsplit('/').next().unwrap_or(repo));
        return if last.is_empty() { repo } else { last }.to_owned();
    }
    repo.to_owned()
}

/// stdout of `git -C <dir> <args>`, stripped; empty on any failure or after five seconds.
async fn git(dir: &str, args: &[&str]) -> String {
    // `std::process` on a blocking thread: tokio's `process` feature would add a crate for a
    // call that runs at most twice per new cwd. A hung git is abandoned, not killed — the hook
    // process exits right after.
    let dir = dir.to_owned();
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let run = tokio::task::spawn_blocking(move || {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
    });
    match tokio::time::timeout(GIT_TIMEOUT, run).await {
        Ok(Ok(Ok(out))) => pyfmt::strip(&String::from_utf8_lossy(&out.stdout)).to_owned(),
        _ => String::new(),
    }
}

/// `distill_core.git_remote_url` — remote.origin.url of the repo root above `cwd`, or "".
async fn git_remote_url(cwd: &str) -> String {
    if cwd.is_empty() {
        return String::new();
    }
    let root = git(cwd, &["rev-parse", "--show-toplevel"]).await;
    if root.is_empty() {
        return String::new();
    }
    git(&root, &["config", "--get", "remote.origin.url"]).await
}

/// `os.path.abspath` for an already-absolute path: `.` and `..` folded without touching the disk.
fn lexical_normal(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `distill_core.git_main_worktree` — the checkout a linked worktree was created from, or "".
async fn git_main_worktree(cwd: &str) -> String {
    if cwd.is_empty() {
        return String::new();
    }
    let common = git(cwd, &["rev-parse", "--git-common-dir"]).await;
    if common.is_empty() {
        return String::new();
    }
    let common = if Path::new(&common).is_absolute() {
        PathBuf::from(&common)
    } else {
        Path::new(cwd).join(&common)
    };
    let abs = if common.is_absolute() {
        lexical_normal(&common)
    } else {
        return String::new();
    };
    match abs.parent() {
        Some(parent) if parent.is_dir() => parent.to_string_lossy().into_owned(),
        _ => String::new(),
    }
}

static REMOTE_SLUG: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"^.*[:/]([^/]+/[^/]+?)(?:\.git)?$"));

/// `distill_core.repo_slug` — the canonical repo name, or "" when there is no repo to name.
/// `canonical` is `boring_config.canonical_repo`, called at the two places Python calls it.
async fn repo_slug(canonical: &mut (dyn FnMut(&str) -> String + Send), cwd: &str) -> String {
    let url = git_remote_url(cwd).await;
    if !url.is_empty()
        && let Ok(re) = &*REMOTE_SLUG
        && let Some(caps) = re.captures(&url)
    {
        let slug = caps.get(1).map_or("", |m| m.as_str());
        if !slug.is_empty() && slug != url {
            return canonical(slug);
        }
    }
    let main = git_main_worktree(cwd).await;
    if main.is_empty() {
        return String::new();
    }
    let base = main
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    canonical(base)
}

/// What the distill hook calls `git_remote_url`, `classify` and `repo_slug` for: `(origin, repo)`
/// of a cwd. Each step reads `boring.json` again, as the Python helpers each do.
pub(crate) async fn origin_and_repo(env: &Env, cwd: &str, stderr: &mut String) -> (String, String) {
    let remote = git_remote_url(cwd).await;
    let origin = if cwd.is_empty() {
        "personal".to_owned()
    } else {
        classify(
            &load_rules(env, stderr),
            cwd,
            Some(&remote).filter(|r| !r.is_empty()).map(String::as_str),
        )
    };
    let mut canonical = |raw: &str| canonical_repo(&load_rules(env, stderr), raw);
    let repo = repo_slug(&mut canonical, cwd).await;
    (origin, repo)
}

/// `boring_config.canonical_repo` as `distill_core.repo_slug` calls it: the config is read at the
/// call, and not at all for a blank name.
fn canonical_loading(env: &Env, stderr: &mut String, raw: &str) -> String {
    if pyfmt::strip(raw).is_empty() {
        return String::new();
    }
    canonical_repo(&load_rules(env, stderr), raw)
}

/// `distill_core.repo_slug(cwd)` for a hook: the canonical repo name of a cwd, or "".
pub(crate) async fn slug(env: &Env, cwd: &str, stderr: &mut String) -> String {
    let mut canonical = |raw: &str| canonical_loading(env, stderr, raw);
    repo_slug(&mut canonical, cwd).await
}

/// Why `record` ended: a write the OS refused (Python's `OSError`, which the hook survives) or a
/// shape Python dies on.
#[derive(Debug)]
pub(crate) enum RecordError {
    Write(std::io::Error),
    Crash(Crash),
}

/// `distill_core.record_repo(cwd)` — always writes (newest wins), then also the main root's
/// entry for a worktree or subfolder cwd.
pub(crate) async fn record(env: &Env, cwd: &str, stderr: &mut String) -> Result<(), RecordError> {
    let remote = git_remote_url(cwd).await;
    let rules = load_rules_strict(env, stderr).map_err(RecordError::Crash)?;
    let origin = classify(
        &rules,
        cwd,
        Some(&remote).filter(|r| !r.is_empty()).map(String::as_str),
    );
    let repo = slug(env, cwd, stderr).await;
    write(env, cwd, &origin, &repo).map_err(RecordError::Write)?;
    let root = git_main_worktree(cwd).await;
    if !root.is_empty() && root != cwd.trim_end_matches('/') {
        write(env, &root, &origin, &repo).map_err(RecordError::Write)?;
    }
    Ok(())
}

/// `record_repo(cwd)` where the payload's cwd is truthy but not text. Python reaches
/// `classify`: a rule with a matcher calls `.lower()` on the cwd and dies there; with none, it
/// stages the entry's temp file (`mkstemp`, `json.dump`) and dies hashing the cwd, leaving the
/// temp file behind.
pub(crate) fn record_non_text(
    env: &Env,
    cwd: &serde_json::Value,
    stderr: &mut String,
) -> RecordError {
    let rules = match load_rules_strict(env, stderr) {
        Ok(r) => r,
        Err(c) => return RecordError::Crash(c),
    };
    let type_name = pyfmt::py_type_name(cwd);
    if rules.iter().any(|r| !r.matcher.is_empty()) {
        return RecordError::Crash(Crash(format!(
            "AttributeError: '{type_name}' object has no attribute 'lower'"
        )));
    }
    let body = entry_body(&pyfmt::J::from_value(cwd), "personal", "");
    match stage(env, &body) {
        Ok(_) => RecordError::Crash(Crash(format!(
            "AttributeError: '{type_name}' object has no attribute 'encode'"
        ))),
        Err(e) => RecordError::Write(e),
    }
}

/// `_fill_repo_table` — a session already running gets its cwd into the table, once.
///
/// Present entry = one stat and done. A failed write is one stderr line; it never changes what the
/// hook already printed.
pub async fn fill(env: &Env, cwd: &str, stderr: &mut String) {
    if cwd.is_empty() || has(env, cwd) {
        return;
    }
    let rules = load_rules(env, stderr);
    let remote = git_remote_url(cwd).await;
    let origin = classify(
        &rules,
        cwd,
        Some(&remote).filter(|r| !r.is_empty()).map(String::as_str),
    );
    let repo = repo_slug(&mut |raw| canonical_repo(&rules, raw), cwd).await;
    let mut result = write(env, cwd, &origin, &repo);
    if result.is_ok() {
        // A worktree or subfolder cwd also gets its main root's entry: subagent worktrees are born
        // mid-session where no host hook runs, and the worker finds them by the root's prefix.
        let root = git_main_worktree(cwd).await;
        if !root.is_empty() && root != cwd.trim_end_matches('/') {
            result = write(env, &root, &origin, &repo);
        }
    }
    if let Err(e) = result {
        let _ = writeln!(stderr, "[omb-recall] repo table write failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(matcher: &str, name: &str, origin: &str) -> Rule {
        Rule {
            matcher: matcher.to_owned(),
            name: name.to_owned(),
            origin: origin.to_owned(),
        }
    }

    #[test]
    fn first_rule_wins_whether_it_matched_by_remote_or_by_cwd() {
        // Rule 1 matches the cwd, rule 2 the remote: Python returns rule 1 (rule order), which is
        // not what `config::BoringConfig::classify` does (every remote first).
        let rules = [
            rule("work", "w", "Company"),
            rule("github.com/me", "m", "personal"),
        ];
        let got = classify(
            &rules,
            "/Users/x/Work/app",
            Some("git@github.com:me/app.git"),
        );
        assert_eq!(got, "company");
    }

    #[test]
    fn canonical_repo_prefers_a_named_rule_then_strips_the_org() {
        let rules = [rule("foodspring", "fs", "company")];
        assert_eq!(
            canonical_repo(&rules, "marketboro/foodspring-front.git"),
            "fs"
        );
        assert_eq!(canonical_repo(&[], "acme/tool"), "tool");
        assert_eq!(canonical_repo(&[], "  plain "), "plain");
    }

    #[test]
    fn lexical_normal_folds_dot_dot() {
        assert_eq!(
            lexical_normal(Path::new("/a/b/../c/./.git")),
            PathBuf::from("/a/c/.git")
        );
    }
}
