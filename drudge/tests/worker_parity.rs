//! The ingest worker (`agents/hermes/ingest-worker.py`, C-PORT-S8-2b) against the Python it
//! replaces. Every scene builds the same HOME twice, runs the Python helper or program on one and
//! the Rust one on the other, and compares what they said and what they left behind.
//!
//! Python is `$DISTILL_PARITY_PYTHON`, else the checkout's `.venv/bin/python`, else `python3`. Never the real `~/.cache/boring-distill`: every path is under a scene's HOME.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines
)]

use drudge::hook::{Env, Outcome};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

#[path = "worker_parity/offer_scenes.rs"]
mod offer_scenes;
#[path = "worker_parity/queue_scenes.rs"]
mod queue_scenes;

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// The Python to run, found once: `$DISTILL_PARITY_PYTHON`, else the checkout's `.venv/bin/python`
/// (where the distill extras are), else the first `python3` on the test's PATH. A Python that
/// cannot import what the worker needs fails every scene red, naming the module.
pub fn python_path() -> &'static PathBuf {
    static PY: OnceLock<PathBuf> = OnceLock::new();
    PY.get_or_init(|| {
        let found = if let Ok(p) = std::env::var("DISTILL_PARITY_PYTHON") {
            PathBuf::from(p)
        } else if repo_root().join(".venv/bin/python").exists() {
            repo_root().join(".venv/bin/python")
        } else {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join("python3"))
                .find(|p| p.is_file())
                .unwrap_or_else(|| panic!("no python3 on PATH; set DISTILL_PARITY_PYTHON"))
        };
        python_ready(&found);
        found
    })
}

/// A missing dependency is one clear failure, not a hundred diffs.
fn python_ready(python: &Path) {
    let out = Command::new(python)
        .args([
            "-c",
            "import anthropic, httpx, langgraph, ohmyboring.distill.run",
        ])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("PYTHONPATH", repo_root().join("src"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .unwrap_or_else(|e| panic!("cannot start python ({}): {e}", python.display()));
    assert!(
        out.status.success(),
        "python ({}) cannot import what the worker needs: {}",
        python.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A file a scene puts under its HOME.
#[derive(Clone)]
pub struct File {
    pub path: String,
    pub bytes: Vec<u8>,
}

pub fn file(path: &str, body: &str) -> File {
    File {
        path: path.to_owned(),
        bytes: body.as_bytes().to_vec(),
    }
}

pub fn raw(path: &str, bytes: &[u8]) -> File {
    File {
        path: path.to_owned(),
        bytes: bytes.to_vec(),
    }
}

/// `<scene>/<side>` made into a HOME with the scene's files in it.
pub fn make_home(work: &Path, name: &str, side: &str, files: &[File]) -> PathBuf {
    let home = work.join(format!("{name}-{side}"));
    std::fs::create_dir_all(&home).unwrap();
    let home = home.canonicalize().unwrap();
    for f in files {
        let path = home.join(&f.path);
        if f.path.ends_with('/') {
            std::fs::create_dir_all(&path).unwrap();
            continue;
        }
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &f.bytes).unwrap();
    }
    home
}

/// Every file under `dir`, relative path to text (lossy), for comparing what a run left behind.
pub fn tree(dir: &Path) -> Value {
    fn walk(dir: &Path, prefix: &str, into: &mut serde_json::Map<String, Value>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut names: Vec<_> = entries.flatten().collect();
        names.sort_by_key(std::fs::DirEntry::file_name);
        for e in names {
            let name = format!("{prefix}{}", e.file_name().to_string_lossy());
            if e.path().is_dir() {
                into.insert(format!("{name}/"), Value::Null);
                walk(&e.path(), &format!("{name}/"), into);
            } else {
                let body = String::from_utf8_lossy(&std::fs::read(e.path()).unwrap()).into_owned();
                into.insert(name, Value::String(body));
            }
        }
    }
    let mut files = serde_json::Map::new();
    walk(dir, "", &mut files);
    Value::Object(files)
}

/// What one probe said: its JSON answer, its stderr with the HOME hidden, and the folder after.
#[derive(Debug, PartialEq)]
pub struct Said {
    pub answer: Value,
    pub stderr: Vec<String>,
    pub left: Value,
}

fn hide(text: &str, home: &Path) -> Vec<String> {
    text.replace(home.to_str().unwrap(), "<HOME>")
        .lines()
        .map(str::to_owned)
        .collect()
}

pub fn python_probe(home: &Path, what: &str, args: &[String]) -> Said {
    let script = repo_root().join("drudge/tests/fixtures/worker_parity/queue_probe.py");
    let out = Command::new(python_path())
        .arg(&script)
        .arg(repo_root())
        .arg(home)
        .arg(what)
        .args(args)
        .env_clear()
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("HOME", home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "python probe {what} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Said {
        answer: serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        stderr: hide(&String::from_utf8_lossy(&out.stderr), home),
        left: tree(&home.join(".cache/boring-distill")),
    }
}

pub fn rust_env(home: &Path) -> Env {
    Env::from_pairs(&[("HOME", home.to_str().unwrap())])
}

pub fn finish(home: &Path, answer: Value, out: &Outcome) -> Said {
    Said {
        answer,
        stderr: hide(&out.stderr, home),
        left: tree(&home.join(".cache/boring-distill")),
    }
}

/// A number that is one in JSON whether Python wrote it as an int or a float.
pub fn number(v: &Value) -> Value {
    v.as_f64().map_or_else(|| v.clone(), |f| json!(f))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_offer_scan_is_pythons() {
    offer_scenes::run_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_drain_is_pythons() {
    offer_scenes::run_drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_offer_scan_survives_what_kills_python() {
    offer_scenes::run_faults().await;
}

#[test]
fn queue_and_repo_table_reads_are_pythons() {
    queue_scenes::run_all();
}
