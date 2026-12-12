//! The injection ledger has two writers in two languages: the recall hook appends a row, SessionEnd
//! reads the file and rewrites it without the session's rows. Both take an exclusive `flock`, and
//! a prune that read before an append and wrote after it would drop the appended row. Each test
//! runs one side in Python (`uptake_core`) and the other in Rust at the same moment on a scratch
//! ledger and then counts the rows (C-PORT-S8-1 AC5). Nothing here touches the live ledger.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use drudge::hook::Env;
use drudge::hook::ledger;
use drudge::hook::pyfmt::J;
use drudge::hook::uptake;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const ROWS: usize = 400;

fn python() -> String {
    std::env::var("HOOK_PARITY_PYTHON").unwrap_or_else(|_| "python3".to_owned())
}

fn shared_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../agents/shared")
}

const APPEND_PY: &str = r#"
import sys, json, time
sys.path.insert(0, sys.argv[1])
import uptake_core
path, rows = sys.argv[2], int(sys.argv[3])
for i in range(rows):
    sid = "victim" if i % 4 == 0 else f"keep-{i}"
    uptake_core.append_record({"session_id": sid, "ts": time.time(), "n": i}, path)
"#;

const PRUNE_PY: &str = r#"
import sys, time
sys.path.insert(0, sys.argv[1])
import uptake_core
path, until = sys.argv[2], sys.argv[3]
import os
while not os.path.exists(until):
    uptake_core.prune_session("victim", path)
"#;

fn spawn(script: &str, args: &[&str]) -> Child {
    Command::new(python())
        .args(["-I", "-c", script])
        .arg(shared_dir())
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("python starts")
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn survivors(path: &Path) -> (usize, usize, usize) {
    let text = std::fs::read_to_string(path).unwrap();
    let (mut kept, mut victim, mut torn) = (0, 0, 0);
    for line in text.lines() {
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(row) if row["session_id"] == "victim" => victim += 1,
            Ok(_) => kept += 1,
            Err(_) => torn += 1,
        }
    }
    (kept, victim, torn)
}

/// The race is a window of microseconds between the append's buffered write and the lock release,
/// so one round misses it about 3 times in 8 (measured by removing the `flush()` in
/// `uptake_core._locked`); eight rounds miss it about once in 40,000.
#[test]
fn a_python_append_is_never_lost_to_a_rust_prune() {
    for _ in 0..8 {
        python_append_against_rust_prune();
    }
}

fn python_append_against_rust_prune() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_file = dir.path().join("injections.jsonl");
    std::fs::write(&ledger_file, "").unwrap();
    let env = Env::from_pairs(&[("BORING_INJECTION_LEDGER", ledger_file.to_str().unwrap())]);
    let mut writer = spawn(
        APPEND_PY,
        &[ledger_file.to_str().unwrap(), &ROWS.to_string()],
    );
    let mut prunes = 0;
    while writer.try_wait().unwrap().is_none() {
        let done = uptake::prune_session(&env, "victim", now()).unwrap();
        assert!(done.ok, "the ledger opened and locked");
        prunes += 1;
    }
    assert!(writer.wait().unwrap().success());
    uptake::prune_session(&env, "victim", now()).unwrap();
    let (kept, victim, torn) = survivors(&ledger_file);
    println!(
        "python append x rust prune: {prunes} prunes, kept {kept} of {}",
        ROWS - ROWS / 4
    );
    assert_eq!((kept, victim, torn), (ROWS - ROWS / 4, 0, 0));
}

#[test]
fn a_rust_append_is_never_lost_to_a_python_prune() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_file = dir.path().join("injections.jsonl");
    let stop = dir.path().join("stop");
    std::fs::write(&ledger_file, "").unwrap();
    let env = Env::from_pairs(&[("BORING_INJECTION_LEDGER", ledger_file.to_str().unwrap())]);
    let mut pruner = spawn(
        PRUNE_PY,
        &[ledger_file.to_str().unwrap(), stop.to_str().unwrap()],
    );
    for i in 0..ROWS {
        let sid = if i % 4 == 0 {
            "victim".to_owned()
        } else {
            format!("keep-{i}")
        };
        let row = J::obj([
            ("session_id", J::str(sid)),
            ("ts", J::Float(now())),
            ("n", J::Int(i64::try_from(i).unwrap())),
        ]);
        assert!(ledger::append_record(&env, &row));
    }
    std::fs::write(&stop, "").unwrap();
    assert!(pruner.wait().unwrap().success());
    uptake::prune_session(&env, "victim", now()).unwrap();
    let (kept, victim, torn) = survivors(&ledger_file);
    println!(
        "rust append x python prune: kept {kept} of {}",
        ROWS - ROWS / 4
    );
    assert_eq!((kept, victim, torn), (ROWS - ROWS / 4, 0, 0));
}

#[test]
fn two_rust_prunes_and_a_rust_append_do_not_tear_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_file = dir.path().join("injections.jsonl");
    std::fs::write(&ledger_file, "").unwrap();
    let env = Env::from_pairs(&[("BORING_INJECTION_LEDGER", ledger_file.to_str().unwrap())]);
    let pruners: Vec<_> = (0..2)
        .map(|_| {
            let env = env.clone();
            std::thread::spawn(move || {
                for _ in 0..150 {
                    uptake::prune_session(&env, "victim", now()).unwrap();
                }
            })
        })
        .collect();
    for i in 0..ROWS {
        let sid = if i % 4 == 0 {
            "victim".to_owned()
        } else {
            format!("keep-{i}")
        };
        let row = J::obj([("session_id", J::str(sid)), ("ts", J::Float(now()))]);
        assert!(ledger::append_record(&env, &row));
    }
    for p in pruners {
        p.join().unwrap();
    }
    uptake::prune_session(&env, "victim", now()).unwrap();
    let (kept, victim, torn) = survivors(&ledger_file);
    assert_eq!((kept, victim, torn), (ROWS - ROWS / 4, 0, 0));
}
