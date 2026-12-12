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
        pipe(
            "claude_negative_infinity_row",
            claude(&[
                r#"{"type":"user","timestamp":"2026-12-01T10:02:00Z","x":-Infinity,"message":{"role":"user","content":"more words"}}"#,
            ]),
            vec![plain()],
        ),
        pipe(
            "null_phrase_first",
            codex(&[]),
            vec![row(json!([null, PHRASE]), json!(["x"]))],
        ),
        pipe(
            "prompt_words_text",
            codex(&[]),
            vec![row(json!([PHRASE]), json!("how do"))],
        ),
        pipe(
            "prompt_words_with_a_number",
            codex(&[]),
            vec![row(json!([PHRASE]), json!([1, "x"]))],
        ),
        pipe(
            "phrase_is_a_number",
            codex(&[]),
            vec![row(json!([5]), json!(["x"]))],
        ),
        Scene {
            name: "sensitivity_null_phrase_first",
            transcript: codex(&[]),
            ledger: vec![row(json!([null, PHRASE]), json!(["x"]))],
            probe: "uptake-sensitivity",
        },
        Scene {
            name: "sensitivity_prompt_words_text",
            transcript: codex(&[]),
            ledger: vec![row(json!([PHRASE]), json!("how do"))],
            probe: "uptake-sensitivity",
        },
        Scene {
            name: "sensitivity_prompt_words_with_a_list",
            transcript: codex(&[]),
            ledger: vec![row(json!([PHRASE]), json!([["x"]]))],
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
