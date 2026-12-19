//! `drudge doctor-probe hook-registrations --boring-home <checkout>` —
//! `agents/shared/agent_wiring.py --check-registrations`, answered by the engine: is a hook of ours
//! registered twice in an agent's config?
//!
//! Read from the config, not from the damage a double fire leaves in the ledger: a hook registered
//! twice halves the evidence behind the sample floor (docs/PRD.md §2) and an adapter registered
//! twice that never runs leaves no ledger row at all. Four findings, in the script's wording and
//! order on stderr, then one summary line on stdout: a `drudge hook` whose binary cannot run, the
//! same script twice under one event, a drudge hook beside the old python hook of the same role,
//! and one role registered from two checkouts. Paths are read as Python's `pathlib` reads them:
//! `~` expanded, symlinks resolved, a deleted checkout still counts as ours.

use crate::hook::pyfmt::path_str;
use crate::hook::{Env, Outcome};
use regex::Regex;
use serde::Deserialize;
use serde::de::{Deserializer, MapAccess, SeqAccess, Visitor};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// `agent_wiring._REGISTRATION_FILES`: where a hook of ours can be registered.
const REGISTRATION_FILES: [(&str, &str); 1] = [("claude-code", "~/.claude/settings.json")];

/// `agent_wiring._CLAUDE_CODE_ROLE_SCRIPTS`.
const CLAUDE_CODE_ROLE_SCRIPTS: [&str; 4] = [
    "hooks/distill-session.py",
    "hooks/recall.py",
    "hooks/rules.py",
    "agents/claude-code/session-start-recall.py",
];
/// `agent_wiring._DRUDGE_HOOK_ROLES`.
const DRUDGE_HOOK_ROLES: [(&str, &str); 4] = [
    ("recall", "hooks/recall.py"),
    ("rules", "hooks/rules.py"),
    ("distill", "hooks/distill-session.py"),
    (
        "session-start",
        "agents/claude-code/session-start-recall.py",
    ),
];
const CHECKOUT_MARKER: [&str; 3] = ["agents", "shared", "agent_wiring.py"];

/// A shape Python's code raises on.
#[derive(Debug)]
struct Raised(String);

// ───────────────────────── pathlib ─────────────────────────

/// `pathlib.PurePosixPath`: doubled slashes and `.` parts are gone, `..` stays.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PyPath {
    absolute: bool,
    parts: Vec<String>,
}

impl PyPath {
    fn parse(text: &str) -> Self {
        Self {
            absolute: text.starts_with('/'),
            parts: text
                .split('/')
                .filter(|p| !p.is_empty() && *p != ".")
                .map(str::to_owned)
                .collect(),
        }
    }

    fn text(&self) -> String {
        path_str(&format!(
            "{}{}",
            if self.absolute { "/" } else { "" },
            self.parts.join("/")
        ))
    }

    /// `Path.parts`: the root counts as the first part.
    fn py_parts(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if self.absolute {
            parts.push("/".to_owned());
        }
        parts.extend(self.parts.iter().cloned());
        parts
    }

    fn join(&self, tail: &[&str]) -> Self {
        let mut next = self.clone();
        next.parts.extend(tail.iter().map(|t| (*t).to_owned()));
        next
    }

    fn exists(&self) -> bool {
        std::path::Path::new(&self.text()).exists()
    }

    /// `Path.expanduser()`: a leading `~` part is `$HOME`; `~name` is left to a password-database
    /// lookup this does not make, which Python reports as `RuntimeError` when it finds no one.
    fn expanduser(&self, home: &str) -> Result<Self, Raised> {
        match self.parts.first() {
            Some(first) if !self.absolute && first.starts_with('~') => {
                if first != "~" {
                    return Err(Raised(
                        "RuntimeError: Could not determine home directory.".to_owned(),
                    ));
                }
                let mut at = Self::parse(home);
                at.parts.extend(self.parts[1..].iter().cloned());
                Ok(at)
            }
            _ => Ok(self.clone()),
        }
    }

    /// `Path.resolve()` (not strict): symlinks followed as far as they exist, the rest kept.
    fn resolve(&self) -> Self {
        let mut pending: Vec<String> = self.parts.iter().rev().cloned().collect();
        let mut done: Vec<String> = Vec::new();
        if !self.absolute
            && let Ok(cwd) = std::env::current_dir()
        {
            done = Self::parse(&cwd.to_string_lossy()).parts;
        }
        let mut hops = 0;
        while let Some(name) = pending.pop() {
            if name == ".." {
                done.pop();
                continue;
            }
            let candidate = format!("/{}/{name}", done.join("/"));
            let link = std::fs::symlink_metadata(path_str(&candidate))
                .ok()
                .filter(|m| m.file_type().is_symlink());
            match link {
                Some(_) if hops < 255 => {
                    hops += 1;
                    let Ok(target) = std::fs::read_link(path_str(&candidate)) else {
                        done.push(name);
                        continue;
                    };
                    let target = target.to_string_lossy().into_owned();
                    if target.starts_with('/') {
                        done.clear();
                    }
                    pending.extend(Self::parse(&target).parts.into_iter().rev());
                }
                _ => done.push(name),
            }
        }
        Self {
            absolute: true,
            parts: done,
        }
    }
}

/// Python orders paths by their text split at `/`, not by the text itself.
fn path_order(text: &str) -> Vec<&str> {
    text.split('/').collect()
}

// ───────────────────────── the config ─────────────────────────

/// A JSON value in file order — `serde_json::Value` sorts keys, and the order the commands are
/// met in decides which missing binary is named first.
enum Node {
    Object(Vec<(String, Node)>),
    List(Vec<Node>),
    Text(String),
    Other,
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Node;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_str<E>(self, v: &str) -> Result<Node, E> {
                Ok(Node::Text(v.to_owned()))
            }
            fn visit_string<E>(self, v: String) -> Result<Node, E> {
                Ok(Node::Text(v))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Node, E> {
                Ok(Node::Other)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Node, E> {
                Ok(Node::Other)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Node, E> {
                Ok(Node::Other)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Node, E> {
                Ok(Node::Other)
            }
            fn visit_unit<E>(self) -> Result<Node, E> {
                Ok(Node::Other)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Node, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<Node>()? {
                    items.push(item);
                }
                Ok(Node::List(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Node, A::Error> {
                let mut pairs: Vec<(String, Node)> = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, Node>()? {
                    // A repeated key keeps its first place and takes the last value.
                    match pairs.iter_mut().find(|(pk, _)| *pk == k) {
                        Some(slot) => slot.1 = v,
                        None => pairs.push((k, v)),
                    }
                }
                Ok(Node::Object(pairs))
            }
        }
        d.deserialize_any(V)
    }
}

/// `agent_wiring._registered_commands`: every `(event, command)` of a JSON config, the event being
/// the key under `hooks` (a command found elsewhere has event `""`). Unreadable or not JSON is
/// no commands; text that is not UTF-8 is the `UnicodeDecodeError` Python does not catch.
fn registered_commands(path: &str) -> Result<Vec<(String, String)>, Raised> {
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(Vec::new());
    };
    let text = String::from_utf8(bytes).map_err(|_| Raised("UnicodeDecodeError".to_owned()))?;
    let root: Node = match serde_json::from_str(&text) {
        Ok(root) => root,
        Err(_) if crate::ledger_probe::has_nonfinite_literal(&text) => {
            return Err(Raised("NaN or Infinity in the config".to_owned()));
        }
        Err(_) => return Ok(Vec::new()),
    };
    let mut found = Vec::new();
    let hooks_node = match &root {
        Node::Object(pairs) => pairs.iter().find(|(k, _)| k == "hooks").map(|(_, v)| v),
        _ => None,
    };
    walk(&root, "", hooks_node, &mut found);
    Ok(found)
}

fn walk(node: &Node, event: &str, hooks: Option<&Node>, found: &mut Vec<(String, String)>) {
    match node {
        Node::Object(pairs) => {
            if let Some((_, Node::Text(command))) = pairs.iter().find(|(k, _)| k == "command") {
                found.push((event.to_owned(), command.clone()));
            }
            let is_hooks = hooks.is_some_and(|h| std::ptr::eq(h, node));
            for (key, value) in pairs {
                walk(value, if is_hooks { key } else { event }, hooks, found);
            }
        }
        Node::List(items) => {
            for item in items {
                walk(item, event, hooks, found);
            }
        }
        Node::Text(_) | Node::Other => {}
    }
}

// ───────────────────────── commands ─────────────────────────

struct Wiring {
    home: String,
    script_token: Regex,
    drudge_hook: Regex,
}

impl Wiring {
    fn new(home: String) -> Option<Self> {
        Some(Self {
            home,
            script_token: Regex::new(r"\S+\.(?:py|sh|mjs|js)\b").ok()?,
            drudge_hook: Regex::new(
                r"(\S+)/drudge/target/release/drudge\s+hook\s+(recall|rules|distill|session-start)\b",
            )
            .ok()?,
        })
    }

    /// `_drudge_hooks`: (root as written, `~` expanded, hook name) of every `drudge hook` in a command.
    fn drudge_hooks(&self, command: &str) -> Result<Vec<(PyPath, String)>, Raised> {
        self.drudge_hook
            .captures_iter(command)
            .map(|c| {
                let root =
                    PyPath::parse(c.get(1).map_or("", |m| m.as_str())).expanduser(&self.home)?;
                Ok((
                    root,
                    c.get(2).map_or_else(String::new, |m| m.as_str().to_owned()),
                ))
            })
            .collect()
    }

    fn marker_or_gone(root: &PyPath) -> bool {
        root.join(&CHECKOUT_MARKER).exists() || !root.exists()
    }

    /// `_command_roles`: (resolved checkout root, owned role) pairs of a command's script tokens.
    fn command_roles(
        &self,
        command: &str,
        roles: &[&str],
    ) -> Result<BTreeSet<(String, String)>, Raised> {
        let mut out = BTreeSet::new();
        for token in self.script_token.find_iter(command) {
            let Ok(parts) = PyPath::parse(token.as_str()).expanduser(&self.home) else {
                continue;
            };
            let parts = parts.py_parts();
            for role in roles {
                let role_parts: Vec<&str> = role.split('/').collect();
                if parts.len() > role_parts.len()
                    && parts[parts.len() - role_parts.len()..] == role_parts[..]
                {
                    let kept = &parts[..parts.len() - role_parts.len()];
                    let root = PyPath {
                        absolute: kept.first().is_some_and(|p| p == "/"),
                        parts: kept.iter().filter(|p| *p != "/").cloned().collect(),
                    };
                    if Self::marker_or_gone(&root) {
                        out.insert((root.resolve().text(), (*role).to_owned()));
                    }
                }
            }
        }
        for (root, name) in self.drudge_hooks(command)? {
            let Some((_, role)) = DRUDGE_HOOK_ROLES.iter().find(|(n, _)| *n == name) else {
                continue;
            };
            if roles.contains(role) && Self::marker_or_gone(&root) {
                out.insert((root.resolve().text(), (*role).to_owned()));
            }
        }
        Ok(out)
    }

    /// `_hook_scripts`: the real files a command runs, through `~` and symlinks.
    fn hook_scripts(&self, command: &str) -> Result<BTreeSet<String>, Raised> {
        let mut out = BTreeSet::new();
        for token in self.script_token.find_iter(command) {
            out.insert(
                PyPath::parse(token.as_str())
                    .expanduser(&self.home)?
                    .resolve()
                    .text(),
            );
        }
        Ok(out)
    }
}

/// `agent_wiring._drudge_bin_runs`: an executable regular file.
fn binary_runs(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `agent_wiring._report_duplicate_registrations` for `boring_home`.
pub fn hook_registrations(env: &Env, boring_home: &str) -> Outcome {
    let home = env.home();
    let Some(wiring) = Wiring::new(home.clone()) else {
        return crashed("regex");
    };
    match report(&wiring, &home, boring_home) {
        Ok(out) => out,
        Err(Raised(why)) => crashed(&why),
    }
}

fn crashed(why: &str) -> Outcome {
    Outcome {
        stdout: String::new(),
        stderr: format!("[doctor-probe] {why}\n"),
        exit: 1,
    }
}

#[allow(clippy::too_many_lines)] // one pass over the config, then the four findings in order
fn report(wiring: &Wiring, user_home: &str, boring_home: &str) -> Result<Outcome, Raised> {
    let checkout = PyPath::parse(boring_home).resolve();
    let (mut duplicates, mut checked) = (0usize, 0usize);
    let mut stderr = String::new();
    for (agent_id, spelling) in REGISTRATION_FILES {
        let config = PyPath::parse(spelling).expanduser(user_home)?;
        if !config.exists() {
            continue;
        }
        checked += 1;
        // (event, script) -> how many registrations
        let mut counts: BTreeMap<(String, Vec<String>, String), usize> = BTreeMap::new();
        let mut role_roots: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        // (event, root, hook name) -> `drudge hook` registrations, and python ones of the same role
        let mut drudge_counts: BTreeMap<(String, Vec<String>, String, String), usize> =
            BTreeMap::new();
        let mut python_counts: BTreeMap<(String, String, String), usize> = BTreeMap::new();
        let mut missing: BTreeSet<String> = BTreeSet::new();
        for (event, command) in registered_commands(&config.text())? {
            let drudge = wiring.drudge_hooks(&command)?;
            for (root, name) in &drudge {
                let resolved = root.resolve().text();
                let key = (
                    event.clone(),
                    path_order(&resolved)
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                    name.clone(),
                    resolved,
                );
                *drudge_counts.entry(key).or_default() += 1;
                let binary = format!("{}/drudge/target/release/drudge", root.text());
                if !missing.contains(&binary) && !binary_runs(&binary) {
                    missing.insert(binary.clone());
                    duplicates += 1;
                    let _ = writeln!(
                        stderr,
                        "hook_binary_missing agent={agent_id} hook={name} binary={binary}"
                    );
                }
            }
            if drudge.is_empty() {
                let drudge_roles: Vec<&str> = DRUDGE_HOOK_ROLES.iter().map(|(_, r)| *r).collect();
                for (root, role) in wiring.command_roles(&command, &drudge_roles)? {
                    let name = DRUDGE_HOOK_ROLES
                        .iter()
                        .find(|(_, r)| *r == role)
                        .map_or_else(String::new, |(n, _)| (*n).to_owned());
                    *python_counts
                        .entry((event.clone(), root, name))
                        .or_default() += 1;
                }
            }
            for (root, role) in wiring.command_roles(&command, &CLAUDE_CODE_ROLE_SCRIPTS)? {
                role_roots.entry(role).or_default().insert(root);
            }
            for script in wiring.hook_scripts(&command)? {
                let candidate = PyPath::parse(&script);
                if !candidate.absolute || !candidate.exists() {
                    continue;
                }
                let resolved = candidate.resolve();
                if !resolved.parts.starts_with(&checkout.parts) {
                    continue;
                }
                let order = path_order(&script).into_iter().map(str::to_owned).collect();
                *counts.entry((event.clone(), order, script)).or_default() += 1;
            }
        }
        for ((event, _, script), count) in &counts {
            if *count > 1 {
                duplicates += 1;
                let _ = writeln!(
                    stderr,
                    "hook_registered_twice agent={agent_id} count={count} event={event} script={script}"
                );
            }
        }
        for ((event, _, name, root), count) in &drudge_counts {
            let total = count
                + python_counts
                    .get(&(event.clone(), root.clone(), name.clone()))
                    .copied()
                    .unwrap_or(0);
            if total > 1 {
                duplicates += 1;
                let _ = writeln!(
                    stderr,
                    "hook_registered_twice agent={agent_id} count={total} script={root}/drudge/target/release/drudge hook {name}"
                );
            }
        }
        for (role, roots) in &role_roots {
            if roots.len() > 1 {
                duplicates += 1;
                let joined = roots.iter().cloned().collect::<Vec<_>>().join(",");
                let _ = writeln!(
                    stderr,
                    "hook_registered_twice agent={agent_id} count={} role={role} roots={joined}",
                    roots.len()
                );
            }
        }
    }
    Ok(Outcome {
        stdout: format!("hook_registrations checked_configs={checked} duplicates={duplicates}\n"),
        stderr,
        exit: i32::from(duplicates > 0),
    })
}
