//! The cwd → (origin, repo) table (`agents/shared/repo_table.py` + `distill_core.record_repo`).
//!
//! The ingest worker runs in a container with no `/Users/...` mounted, so it cannot ask git about
//! a transcript's cwd; the host hook can, and leaves the answer here as one file per cwd under
//! `~/.cache/boring-distill`. The recall hook fills a missing entry after it has printed.
//!
//! Repo rules come from `boring.json` read as loose JSON, the way `boring_config.load()` does —
//! not through `crate::config`, whose matching order differs (it tries every remote before any
//! cwd) and whose loader refuses what Python tolerates.

use super::{Env, pyfmt};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(5);

fn mark_dir(env: &Env) -> String {
    env.under_home(".cache/boring-distill")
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
    let dir = mark_dir(env);
    std::fs::create_dir_all(&dir)?;
    // `tempfile.mkstemp(prefix=".repo-", suffix=".tmp")` names it `.repo-<8 random chars>.tmp`;
    // same shape here (pid and clock only feed the randomness, they are not in the name).
    let seed = format!(
        "{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let random = &hex::encode(Sha256::digest(seed.as_bytes()))[..8];
    let tmp = Path::new(&dir).join(format!(".repo-{random}.tmp"));
    let body = pyfmt::dumps(
        &pyfmt::J::obj([
            ("cwd", pyfmt::J::str(cwd)),
            ("origin", pyfmt::J::str(origin)),
            ("repo", pyfmt::J::str(repo)),
        ]),
        true,
        false,
    );
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // mkstemp creates 0600; the entry keeps that mode through the rename.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(body.as_bytes())?;
    }
    std::fs::rename(&tmp, entry_path(env, cwd)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

struct Rule {
    matcher: String,
    name: String,
    origin: String,
}

/// `boring_config.load()["repos"]` — empty on a missing or unreadable file, with the same loud
/// stderr line Python prints for a file that is there and broken.
fn load_rules(env: &Env, stderr: &mut String) -> Vec<Rule> {
    let Some(path) = discover_config(env) else {
        return Vec::new();
    };
    let doc = match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(
                    stderr,
                    "[boring_config] {} is not valid JSON ({}:{}) — using empty policy",
                    path.display(),
                    e.line(),
                    e.column()
                );
                return Vec::new();
            }
        },
        Err(e) => {
            let _ = writeln!(
                stderr,
                "[boring_config] cannot read {}: {e} — using empty policy",
                path.display()
            );
            return Vec::new();
        }
    };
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
async fn repo_slug(rules: &[Rule], cwd: &str) -> String {
    let url = git_remote_url(cwd).await;
    if !url.is_empty()
        && let Ok(re) = &*REMOTE_SLUG
        && let Some(caps) = re.captures(&url)
    {
        let slug = caps.get(1).map_or("", |m| m.as_str());
        if !slug.is_empty() && slug != url {
            return canonical_repo(rules, slug);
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
    canonical_repo(rules, base)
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
    let repo = repo_slug(&rules, cwd).await;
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
