//! The Python reader and scorer against the Rust ones on every real record of this Mac
//! (C-PORT-S8-1 AC3 and AC4). They read `~/.claude/projects`, `~/.codex/sessions` and a copy of the
//! injection ledger and write nothing there; they are `#[ignore]`d because they take minutes:
//!
//! ```text
//! cargo test --test record_parity -- --ignored --nocapture
//! ```
//!
//! `HOOK_PARITY_PYTHON` names the interpreter (default `python3.14`, the one the live hook runs).
//! Only session ids, hashes and counts are printed, never a transcript's text.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines
)]

use drudge::hook::Env;
use drudge::hook::{transcript, uptake};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const READ_PY: &str = r#"
import sys, json, hashlib, os
from datetime import datetime
root, fmt = sys.argv[1], sys.argv[2]
sys.path.insert(0, os.path.join(root, "agents", "shared"))
import transcript
def sha(text):
    try:
        return hashlib.sha256(text.encode("utf-8")).hexdigest()
    except UnicodeEncodeError:
        return "unencodable"
for p in json.load(sys.stdin):
    rec = {"path": p}
    try:
        st = os.stat(p)
        rec["before"] = [st.st_size, st.st_mtime_ns]
        text = transcript.extract(p, fmt)
        rec["len"], rec["sha"] = len(text), sha(text)
        if fmt == "claude-json":
            rec["last"] = transcript.last_timestamp(p)
            stamps = []
            with open(p, encoding="utf-8") as f:
                for line in f:
                    try:
                        obj = json.loads(line)
                    except json.JSONDecodeError:
                        continue
                    ts = obj.get("timestamp") if isinstance(obj, dict) else None
                    if isinstance(ts, str):
                        try:
                            stamps.append(datetime.fromisoformat(ts).timestamp())
                        except ValueError:
                            pass
            if stamps:
                stamps.sort()
                since = stamps[len(stamps) // 2]
                tail = transcript.extract_since(p, since)
                rec["since"] = since
                rec["tail_len"], rec["tail_sha"] = len(tail), sha(tail)
                rec["last_since"] = transcript.last_timestamp(p, since)
    except Exception as e:
        rec["error"] = type(e).__name__
    print(json.dumps(rec), flush=True)
"#;

const SCORE_PY: &str = r#"
import sys, json, os
root, ledger = sys.argv[1], sys.argv[2]
sys.path.insert(0, os.path.join(root, "agents", "shared"))
import transcript, uptake_core
for pair in json.load(sys.stdin):
    rec = {"rows": pair["rows"], "text": pair["text"]}
    try:
        records = uptake_core.load_records(pair["rows"], ledger)
        text = transcript.extract(pair["text"], uptake_core._transcript_format(pair["text"]))
        u = uptake_core.session_uptake(records, text)
        used, contested, supersedes, reasons = uptake_core.consumption_detail(records, text)
        notes, handed = uptake_core.note_detail(records, text)
        rec["value"] = {
            "uptake": list(u), "used": used, "contested": contested,
            "supersedes": [list(p) for p in supersedes],
            "reasons": sorted([k, p, r] for (k, p), r in reasons.items()),
            "notes": notes, "handed": handed,
        }
    except Exception as e:
        rec["error"] = type(e).__name__
    print(json.dumps(rec), flush=True)
"#;

fn python() -> String {
    std::env::var("HOOK_PARITY_PYTHON").unwrap_or_else(|_| "python3.14".to_owned())
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").expect("HOME"))
}

/// Run `script` under Python with `args`, `input` on stdin; one JSON object per stdout line.
fn run_python(script: &str, args: &[&str], input: &Value) -> Vec<Value> {
    let mut child = Command::new(python())
        .arg("-I")
        .arg("-c")
        .arg(script)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("python must start: a parity test that compares nothing proves nothing");
    let mut stdin = child.stdin.take().unwrap();
    let body = input.to_string();
    let writer = std::thread::spawn(move || {
        stdin.write_all(body.as_bytes()).unwrap();
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(out.status.success(), "python exited {:?}", out.status);
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// These corpora exist only on the owner's Mac. A missing or empty one is a failure that names
/// the directory: a parity run over nothing proves nothing.
fn claude_transcripts() -> Vec<PathBuf> {
    let mut found = Vec::new();
    let root = home().join(".claude/projects");
    let projects = std::fs::read_dir(&root).unwrap_or_else(|e| {
        panic!(
            "no Claude transcripts to compare at {}: {e}",
            root.display()
        )
    });
    for project in projects.flatten() {
        let Ok(entries) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "jsonl") && p.is_file() {
                found.push(p);
            }
        }
    }
    assert!(!found.is_empty(), "no *.jsonl under {}", root.display());
    found.sort();
    found
}

fn codex_transcripts() -> Vec<PathBuf> {
    let root = home().join(".codex/sessions");
    let mut found: Vec<PathBuf> = walkdir::WalkDir::new(&root)
        .into_iter()
        .flatten()
        .map(walkdir::DirEntry::into_path)
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl") && p.is_file())
        .collect();
    assert!(
        !found.is_empty(),
        "no Codex *.jsonl under {}",
        root.display()
    );
    found.sort();
    found
}

fn sha(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn stat(p: &str) -> Value {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(p).map_or(Value::Null, |m| {
        json!([
            m.size(),
            i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec())
        ])
    })
}

fn float_bits(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_f64).map(f64::to_bits)
}

/// Compare one record's Python answer with Rust's; the strings name what differed.
fn differences(py: &Value, fmt: &str, env: &Env) -> Vec<String> {
    let path = py["path"].as_str().unwrap();
    let mut diffs = Vec::new();
    let rust = if fmt == "claude-json" {
        transcript::extract_claude(path, None, env)
    } else {
        transcript::extract_codex(path, env)
    };
    if let Some(err) = py.get("error") {
        if rust.is_ok() {
            diffs.push(format!("python raised {err}, rust read it"));
        }
        return diffs;
    }
    let Ok(read) = rust else {
        return vec!["rust refused what python read".to_owned()];
    };
    if read.skipped_lines > 0 {
        diffs.push(format!("rust skipped {} line(s)", read.skipped_lines));
    }
    if py["len"].as_u64() != Some(read.text.chars().count() as u64) || py["sha"] != sha(&read.text)
    {
        diffs.push("extract".to_owned());
    }
    if fmt != "claude-json" {
        return diffs;
    }
    let last = transcript::last_timestamp(path, None).unwrap();
    if float_bits(py.get("last")) != last.map(f64::to_bits) {
        diffs.push("last_timestamp".to_owned());
    }
    if let Some(since) = py.get("since").and_then(Value::as_f64) {
        let tail = transcript::extract_claude(path, Some(since), env).unwrap();
        if py["tail_len"].as_u64() != Some(tail.text.chars().count() as u64)
            || py["tail_sha"] != sha(&tail.text)
        {
            diffs.push("extract_since".to_owned());
        }
        let last_since = transcript::last_timestamp(path, Some(since)).unwrap();
        if float_bits(py.get("last_since")) != last_since.map(f64::to_bits) {
            diffs.push("last_timestamp(since)".to_owned());
        }
    }
    diffs
}

fn compare_all(fmt: &str, paths: &[PathBuf]) {
    let listed: Vec<&str> = paths.iter().map(|p| p.to_str().unwrap()).collect();
    let root = repo_root();
    let answers = run_python(READ_PY, &[root.to_str().unwrap(), fmt], &json!(listed));
    assert_eq!(answers.len(), paths.len(), "python answered for every file");
    let env = Env::from_process();
    let (mut different, mut changed) = (Vec::new(), 0usize);
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for py in &answers {
        let path = py["path"].as_str().unwrap();
        let diffs = differences(py, fmt, &env);
        if diffs.is_empty() {
            continue;
        }
        // A live session keeps growing while the test runs: size or mtime moved, not comparable.
        if py.get("before").is_some_and(|b| *b != stat(path)) {
            changed += 1;
            continue;
        }
        for d in &diffs {
            *kinds.entry(d.clone()).or_default() += 1;
        }
        let id = Path::new(path)
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        different.push(format!("{id}: {}", diffs.join(", ")));
    }
    println!(
        "RECORDS fmt={fmt}: {} files, different {} ({} changed while running, left out)",
        answers.len(),
        different.len(),
        changed
    );
    for (k, n) in &kinds {
        println!("  {n} x {k}");
    }
    for d in different.iter().take(20) {
        println!("  {d}");
    }
    assert!(
        different.is_empty(),
        "{} file(s) read differently",
        different.len()
    );
}

#[test]
#[ignore = "reads every Claude Code transcript on this Mac"]
fn every_claude_transcript_reads_the_same() {
    compare_all("claude-json", &claude_transcripts());
}

#[test]
#[ignore = "reads every Codex transcript on this Mac"]
fn every_codex_transcript_reads_the_same() {
    compare_all("codex-jsonl", &codex_transcripts());
}

fn index_by_stem() -> BTreeMap<String, String> {
    let mut index = BTreeMap::new();
    for p in claude_transcripts().into_iter().chain(codex_transcripts()) {
        let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
        index
            .entry(stem)
            .or_insert_with(|| p.to_str().unwrap().to_owned());
    }
    index
}

/// Python's value for a pair, as the same JSON shape Rust builds below.
fn rust_value(env: &Env, sid: &str, text_path: &str) -> Option<(Value, uptake::Skipped)> {
    let (records, skipped) = uptake::load_records(env, sid).ok()?;
    let fmt = transcript::format_of(text_path);
    let text = transcript::extract(text_path, fmt, env).ok()?.text;
    let u = uptake::session_uptake(&records, &text).ok()?;
    let c = uptake::consumption_detail(&records, &text).ok()?;
    let (notes, handed) = uptake::note_detail(&records, &text).ok()?;
    let mut reasons: Vec<Value> = c
        .reasons
        .iter()
        .map(|((k, p), r)| json!([k, p, r]))
        .collect();
    reasons.sort_by_key(ToString::to_string);
    let value = json!({
        "uptake": [u.used_hits, u.total_hits, u.used_prompts, u.total_prompts,
                   u.used_controls, u.total_controls, u.used_control_prompts],
        "used": c.used, "contested": c.contested,
        "supersedes": c.supersedes.iter().map(|(n, o)| json!([n, o])).collect::<Vec<_>>(),
        "reasons": reasons,
        "notes": notes.iter().map(|n| json!({"note": n.note, "used": n.used, "handed_ts": n.handed_ts})).collect::<Vec<_>>(),
        "handed": handed,
    });
    Some((value, skipped))
}

#[test]
#[ignore = "scores every session of a copy of the live ledger against its own and another transcript"]
fn the_ledger_copy_scores_the_same_against_every_transcript() {
    let live = std::env::var("BORING_INJECTION_LEDGER").map_or_else(
        |_| home().join(".cache/boring-distill/injections.jsonl"),
        PathBuf::from,
    );
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("ledger.jsonl");
    std::fs::copy(&live, &copy)
        .unwrap_or_else(|e| panic!("no injection ledger to copy at {}: {e}", live.display()));
    let env = Env::from_pairs(&[
        ("BORING_INJECTION_LEDGER", copy.to_str().unwrap()),
        ("HOME", home().to_str().unwrap()),
    ]);
    let (rows, ledger_skipped) = uptake::rows_by_session(copy.to_str().unwrap())
        .unwrap()
        .unwrap();
    let index = index_by_stem();
    let with_text: Vec<&String> = rows
        .iter()
        .map(|(sid, _)| sid)
        .filter(|sid| index.contains_key(*sid))
        .collect();
    let mut pairs = Vec::new();
    for (i, sid) in with_text.iter().enumerate() {
        let other = with_text[(i + 1) % with_text.len()];
        pairs.push(json!({"rows": sid, "text": index[*sid]}));
        if other != *sid {
            pairs.push(json!({"rows": sid, "text": index[other]}));
        }
    }
    let root = repo_root();
    let answers = run_python(
        SCORE_PY,
        &[root.to_str().unwrap(), copy.to_str().unwrap()],
        &Value::Array(pairs.clone()),
    );
    assert_eq!(answers.len(), pairs.len());
    // A pair where Rust left rows or hits out (outside the writers' schema) is not a difference
    // of the scorer: it is counted on its own, by what Python did with the same rows.
    let mut different = Vec::new();
    let (mut skipped_py_error, mut skipped_py_value) = (Vec::new(), Vec::new());
    for py in &answers {
        let sid = py["rows"].as_str().unwrap();
        let rust = rust_value(&env, sid, py["text"].as_str().unwrap());
        let left_out = rust
            .as_ref()
            .is_some_and(|(_, skipped)| *skipped != uptake::Skipped::default());
        if left_out {
            if py.get("error").is_some() {
                skipped_py_error.push(sid.to_owned());
            } else {
                skipped_py_value.push(sid.to_owned());
            }
        } else if py.get("value") != rust.as_ref().map(|(value, _)| value) {
            different.push(sid.to_owned());
        }
    }
    println!(
        "LEDGER {} sessions in the copy, {} with a transcript, {} pairs scored, different {}, \
         rust left rows out and python raised {}, rust left rows out and python answered {}, \
         lines left out of the whole copy {} record(s) {} hit(s)",
        rows.len(),
        with_text.len(),
        answers.len(),
        different.len(),
        skipped_py_error.len(),
        skipped_py_value.len(),
        ledger_skipped.records,
        ledger_skipped.hits,
    );
    assert!(different.is_empty(), "differing sessions: {different:?}");
}
