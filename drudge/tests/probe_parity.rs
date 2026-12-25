//! `drudge doctor-probe uptake-sensitivity | uptake-pipeline` against `uptake_core.py
//! --sensitivity-probe | --pipeline-probe` on the same scratch ledger and transcript: same stdout
//! and same exit code (C-PORT-S8-1 AC2). Each scene builds its own HOME, so nothing live is read.

#![allow(
    clippy::expect_used,
    clippy::needless_pass_by_value,
    clippy::unwrap_used,
    clippy::panic
)]

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PHRASE: &str = "alpha beta gamma delta epsilon zeta eta theta";
const PHRASE2: &str = "iota kappa lambda mu nu xi omicron pi";

fn python() -> String {
    std::env::var("HOOK_PARITY_PYTHON").unwrap_or_else(|_| "python3".to_owned())
}

fn shared() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../agents/shared")
}

struct Scene {
    name: &'static str,
    /// Where the transcript lives under HOME, and its lines.
    transcript: (&'static str, Vec<String>),
    ledger: Vec<Value>,
    probe: &'static str,
}

fn assistant_line(text: &str) -> String {
    json!({"type": "response_item", "payload": {"type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": text}]}})
    .to_string()
}

fn user_line(text: &str) -> String {
    json!({"type": "response_item", "payload": {"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": text}]}})
    .to_string()
}

fn codex(extra: &[&str]) -> (&'static str, Vec<String>) {
    let mut lines = vec![
        user_line("please look"),
        assistant_line("sure, looking now"),
    ];
    lines.extend(extra.iter().map(|l| (*l).to_owned()));
    (".codex/sessions/2026/12/01/sid-1.jsonl", lines)
}

fn claude(extra: &[&str]) -> (&'static str, Vec<String>) {
    let mut lines = vec![
        r#"{"type":"user","timestamp":"2026-12-01T10:00:00Z","message":{"role":"user","content":"please look"}}"#.to_owned(),
        r#"{"type":"assistant","timestamp":"2026-12-01T10:00:30Z","message":{"role":"assistant","content":"sure, looking now"}}"#.to_owned(),
    ];
    lines.extend(extra.iter().map(|l| (*l).to_owned()));
    (".claude/projects/p/sid-1.jsonl", lines)
}

fn row(phrases: Value, prompt_words: Value) -> Value {
    json!({"session_id": "sid-1", "ts": 1_796_000_000.0, "prompt_words": prompt_words,
        "hits": [{"src": "a.md", "path": "/v/a.md", "phrases": phrases}], "controls": []})
}

fn scenes() -> Vec<Scene> {
    let plain = || row(json!([PHRASE]), json!(["x"]));
    let pipe = |name, transcript, ledger| Scene {
        name,
        transcript,
        ledger,
        probe: "uptake-pipeline",
    };
    vec![
        pipe("control_codex", codex(&[]), vec![plain()]),
        pipe("control_claude", claude(&[]), vec![plain()]),
        // The verifier's seventh scene: a line whose payload is text, of a type the reader never
        // opens. Python never touches the payload; the reader must not either.
        pipe(
            "codex_turn_context_text_payload",
            codex(&[r#"{"type":"turn_context","payload":"x"}"#]),
            vec![plain()],
        ),
        pipe(
            "codex_event_msg_text_payload_crashes_alike",
            codex(&[r#"{"type":"event_msg","payload":"x"}"#]),
            vec![plain()],
        ),
        Scene {
            name: "sensitivity_control",
            transcript: codex(&[]),
            ledger: vec![plain()],
            probe: "uptake-sensitivity",
        },
    ]
}

fn world(scene: &Scene, root: &Path) -> (PathBuf, PathBuf) {
    let home = root.join("home");
    let (rel, lines) = &scene.transcript;
    let file = home.join(rel);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, lines.join("\n") + "\n").unwrap();
    let ledger = root.join("injections.jsonl");
    let rows: Vec<String> = scene.ledger.iter().map(Value::to_string).collect();
    let body = rows.join("\n") + "\n";
    std::fs::write(&ledger, body).unwrap();
    (home, ledger)
}

fn answer(c: &mut Command, home: &Path) -> (i32, String) {
    let out = c
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .stdin(Stdio::null())
        .output()
        .expect("probe starts");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn the_rust_probes_answer_like_the_python_ones_on_the_same_ledger_and_transcript() {
    let mut failures = Vec::new();
    for scene in scenes() {
        let root = tempfile::tempdir().unwrap();
        let (home, ledger) = world(&scene, root.path());
        let flag = match scene.probe {
            "uptake-pipeline" => "--pipeline-probe",
            _ => "--sensitivity-probe",
        };
        let mut py = Command::new(python());
        py.arg(shared().join("uptake_core.py"))
            .arg(flag)
            .arg(&ledger);
        let mut rs = Command::new(env!("CARGO_BIN_EXE_drudge"));
        rs.args(["doctor-probe", scene.probe]).arg(&ledger);
        let (py, rs) = (answer(&mut py, &home), answer(&mut rs, &home));
        if py != rs {
            failures.push(format!("{}\n  py: {py:?}\n  rs: {rs:?}", scene.name));
        }
        if scene.name.starts_with("control_") && !py.1.contains("uptake_pipeline_probe=ok") {
            failures.push(format!(
                "{}: the control did not reach ok: {py:?}",
                scene.name
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// What a probe answered: exit code, stdout, stderr.
fn rust_answer(probe: &str, ledger: &Path, home: &Path) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_drudge"))
        .args(["doctor-probe", probe])
        .arg(ledger)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .stdin(Stdio::null())
        .output()
        .expect("probe starts");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn left_out(records: usize, hits: usize) -> String {
    format!(
        "[doctor-probe] ledger: left out {records} record(s) and {hits} hit(s) outside the schema the writers use\n"
    )
}

fn sid_row(sid: &str, phrases: Value, prompt_words: Value) -> Value {
    let mut r = row(phrases, prompt_words);
    r["session_id"] = json!(sid);
    r
}

/// C-PORT-S8-1 12-13: a ledger row or hit the writers never write is left out of the probes too.
/// Each probe still answers from the rest, says what it left out on stderr, and the exit code is
/// never 1 (blind, contaminated) because of it. Python mostly dies on these rows; not asserted.
#[test]
#[allow(clippy::too_many_lines)]
fn rows_outside_the_writers_schema_do_not_make_a_probe_blind() {
    let mut failures = Vec::new();
    let mut check = |name: &str,
                     probe: &str,
                     transcript: (&'static str, Vec<String>),
                     also: Vec<(&'static str, Vec<String>)>,
                     ledger: Vec<Value>,
                     want: (&str, usize, usize)| {
        let root = tempfile::tempdir().unwrap();
        let scene = Scene {
            name: "outside the schema",
            transcript,
            ledger,
            probe: "outside the schema",
        };
        let (home, path) = world(&scene, root.path());
        for (rel, lines) in &also {
            let file = home.join(rel);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, lines.join("\n") + "\n").unwrap();
        }
        let (code, stdout, stderr) = rust_answer(probe, &path, &home);
        let (state, records, hits) = want;
        let note = if records + hits == 0 {
            String::new()
        } else {
            left_out(records, hits)
        };
        if code != 0 || !stdout.contains(state) || stderr != note {
            failures.push(format!(
                "{name}: exit {code}, stdout {stdout:?}, stderr {stderr:?}; wanted exit 0, {state:?}, {note:?}"
            ));
        }
    };
    let bad_hit = |sid| sid_row(sid, json!([null, PHRASE]), json!(["x"]));
    let bad_prompt = |sid| sid_row(sid, json!([PHRASE]), json!("how do"));
    let good = |sid| sid_row(sid, json!([PHRASE]), json!(["x"]));
    // sensitivity: the newest session's rows, minus what is outside the schema.
    check(
        "sensitivity: one bad hit, one good row",
        "uptake-sensitivity",
        codex(&[]),
        vec![],
        vec![bad_hit("sid-1"), good("sid-1")],
        ("uptake_sensitivity=ok rows=2", 0, 1),
    );
    check(
        "sensitivity: the only hit is bad, nothing to probe with",
        "uptake-sensitivity",
        codex(&[]),
        vec![],
        vec![bad_hit("sid-1")],
        ("uptake_sensitivity=unknown rows=1", 0, 1),
    );
    check(
        "sensitivity: every record is bad",
        "uptake-sensitivity",
        codex(&[]),
        vec![],
        vec![bad_prompt("sid-1")],
        ("uptake_sensitivity=unknown reason=empty_ledger", 1, 0),
    );
    check(
        "sensitivity: a row that is a list",
        "uptake-sensitivity",
        codex(&[]),
        vec![],
        vec![json!([1]), good("sid-1")],
        ("uptake_sensitivity=ok rows=1", 1, 0),
    );
    // pipeline
    check(
        "pipeline: one bad hit, one good row",
        "uptake-pipeline",
        codex(&[]),
        vec![],
        vec![good("sid-1"), bad_hit("sid-1")],
        ("uptake_pipeline_probe=ok", 0, 1),
    );
    check(
        "pipeline: the only hit is bad",
        "uptake-pipeline",
        codex(&[]),
        vec![],
        vec![bad_hit("sid-1")],
        ("uptake_pipeline_probe=unknown", 0, 1),
    );
    check(
        "pipeline: every record is bad",
        "uptake-pipeline",
        codex(&[]),
        vec![],
        vec![bad_prompt("sid-1")],
        ("uptake_pipeline_probe=unknown reason=empty_ledger", 1, 0),
    );
    // self-check: two sessions, each said its own phrase and not the other's.
    let one = (
        ".codex/sessions/2026/12/01/sid-1.jsonl",
        vec![user_line("please look"), assistant_line(PHRASE)],
    );
    let two = (
        ".codex/sessions/2026/12/01/sid-2.jsonl",
        vec![user_line("please look"), assistant_line(PHRASE2)],
    );
    let other = |sid| sid_row(sid, json!([PHRASE2]), json!(["x"]));
    let clean = vec![good("sid-1"), other("sid-2")];
    check(
        "self-check: control",
        "uptake-self-check",
        one.clone(),
        vec![two.clone()],
        clean.clone(),
        (
            "uptake_self_check=ok cross=0/2 rate=0.0000 treatment=2/2",
            0,
            0,
        ),
    );
    let mut dirty = clean;
    dirty.extend([bad_hit("sid-1"), bad_prompt("sid-2"), json!("x")]);
    check(
        "self-check: bad hits, bad records and a text row around the same two sessions",
        "uptake-self-check",
        one,
        vec![two],
        dirty,
        (
            "uptake_self_check=ok cross=0/2 rate=0.0000 treatment=2/2",
            1 + 1,
            1,
        ),
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 12-13: a transcript line with a nonstandard number is an unreadable line: the pipeline probe
/// reads the rest (Python reads the whole line and goes on; not asserted).
#[test]
fn a_transcript_line_with_a_nonstandard_number_does_not_stop_the_pipeline_probe() {
    let scene = Scene {
        name: "claude_negative_infinity_row",
        transcript: claude(&[
            r#"{"type":"user","timestamp":"2026-12-01T10:02:00Z","x":-Infinity,"message":{"role":"user","content":"more words"}}"#,
        ]),
        ledger: vec![row(json!([PHRASE]), json!(["x"]))],
        probe: "uptake-pipeline",
    };
    let root = tempfile::tempdir().unwrap();
    let (home, ledger) = world(&scene, root.path());
    let (code, stdout, stderr) = rust_answer("uptake-pipeline", &ledger, &home);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("uptake_pipeline_probe=ok"), "{stdout}");
}
