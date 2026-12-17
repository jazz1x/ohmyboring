//! `drudge distill one`: what the next slice (the drain) leans on — the budget is asked first, a
//! failed try is not `ok`, the exit codes, and a file that is not a readable queue item is refused
//! rather than distilled.

use super::{Answer, Fake, message, ok};
use drudge::hook::Env;
use serde_json::{Value, json};
use std::path::Path;

const TEXT: &str = "[user] PR #159 CI 확인해줘\n[assistant] 8 checks 통과, eval-gate 2m10s 걸림. drudge/src/lib.rs 수정함.\n";

fn good() -> String {
    let body = "## Problem\nHermes ingestion could claim success without a witness.\n## As-Is\nThe old state marked done.\n## To-Be\nRetry stays visible.\n## Decision\nUse retry backoff.\n## Evidence\nPR #159 had 8 CI checks passing and eval-gate took 2m10s.\n## Result\nThe PR reached CLEAN state.\n## Next\nAdd a verifier.";
    json!({"title": "omb ingest PR #159", "body": body, "claims": [
        {"subject": "ingest", "predicate": "completion-state", "value": "retry-visible", "kind": "decision", "confidence": "certain"},
        {"subject": "ci", "predicate": "passed-checks", "value": "8", "kind": "fact", "confidence": "certain"},
        {"subject": "eval-gate", "predicate": "duration", "value": "2m10s", "kind": "fact", "confidence": "certain"},
        {"subject": "resolution-gate", "predicate": "next-step", "value": "add verifier", "kind": "next", "confidence": "certain"}]})
    .to_string()
}

fn item() -> Value {
    json!({"session_id": "s-one", "agent": "claude-code", "origin": "personal", "repo": "omb",
           "text": TEXT, "enqueued_at": 1_700_000_000.0, "since": null, "until": 1_700_003_600.0})
}

struct Rig {
    model: Fake,
    door: Fake,
    events: Fake,
    dir: tempfile::TempDir,
}

impl Rig {
    fn new(door: Vec<Answer>, rows: &[Value]) -> Self {
        Self {
            model: Fake::start(vec![ok(&message(&good(), 100, 20))]),
            door: Fake::start(door),
            events: Fake::start_with_gets(
                vec![ok(&json!({"ok": true}))],
                vec![ok(&json!({"entries": rows}))],
            ),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn env(&self, extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let dir = self.dir.path();
        std::fs::write(dir.join("boring.json"), "{}").unwrap();
        let mut pairs = vec![
            ("HOME".to_owned(), dir.to_string_lossy().into_owned()),
            (
                "BORING_CONFIG".to_owned(),
                dir.join("boring.json").to_string_lossy().into_owned(),
            ),
            ("BORING_DISTILL_BASE_URL".to_owned(), self.model.url()),
            ("BORING_DISTILL_PROVIDER".to_owned(), "anthropic".to_owned()),
            (
                "BORING_DISTILL_API_KEY".to_owned(),
                "sk-test-claude".to_owned(),
            ),
            ("BORING_DOOR_URL".to_owned(), self.door.url()),
            ("BORING_EVENT_SINK".to_owned(), "both".to_owned()),
            (
                "BORING_EVENT_SINK_URL".to_owned(),
                format!("{}/events", self.events.url()),
            ),
            (
                "BORING_EVENT_LOG".to_owned(),
                dir.join("events.ndjson").to_string_lossy().into_owned(),
            ),
            ("BORING_EVENT_SINK_TIMEOUT".to_owned(), "5".to_owned()),
        ];
        for (k, v) in extra {
            pairs.retain(|(name, _)| name != k);
            pairs.push(((*k).to_owned(), (*v).to_owned()));
        }
        pairs
    }

    /// Run the command on `bytes` written as the queue file; (stdout, exit).
    fn run(&self, bytes: &[u8], extra: &[(&str, &str)]) -> (String, i32) {
        let file = self.dir.path().join("item.json");
        std::fs::write(&file, bytes).unwrap();
        run_file(&self.env(extra), &file)
    }
}

fn run_file(pairs: &[(String, String)], file: &Path) -> (String, i32) {
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let env = Env::from_pairs(&refs);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let out = rt.block_on(drudge::distill::one::run(&env, file));
    assert!(
        !out.stderr.contains("sk-test-claude"),
        "the key reached stderr"
    );
    (out.stdout, out.exit)
}

fn day_spent(tokens_in: u64) -> Value {
    json!({"ts": chrono::Utc::now().to_rfc3339(), "llm_input_tokens": tokens_in, "llm_output_tokens": 0})
}

fn remembered() -> Answer {
    ok(&json!({"result": {"content": [{"type": "text", "text": "remembered: note 1"}]}}))
}

pub fn one_scenes() {
    let bytes = item().to_string().into_bytes();

    // ok: the budget is read once, then the model, then the door; exit 0
    let rig = Rig::new(vec![remembered()], &[]);
    let (stdout, exit) = rig.run(&bytes, &[]);
    assert_eq!((stdout.as_str(), exit), ("ok\n", 0), "ok");
    assert_eq!(
        rig.events
            .seen()
            .iter()
            .filter(|s| s.method == "GET")
            .count(),
        1,
        "one budget read up front"
    );
    assert_eq!((rig.model.seen().len(), rig.door.seen().len()), (1, 1));

    // a failed try is not ok: exit 1, the reason on stdout
    let rig = Rig::new(
        vec![ok(&json!({"error": {"code": -1, "message": "no"}}))],
        &[],
    );
    let (stdout, exit) = rig.run(&bytes, &[]);
    assert_eq!(
        (stdout.as_str(), exit),
        ("failed: queue distill failed\n", 1),
        "failed"
    );

    // the budget is asked first: a spent day never reaches the model or the door
    let rig = Rig::new(vec![remembered()], &[day_spent(10_000_000)]);
    let (stdout, exit) = rig.run(&bytes, &[]);
    assert_eq!(
        (stdout.as_str(), exit),
        ("deferred: daily budget: $1.00 >= $1.00\n", 0),
        "deferred"
    );
    assert_eq!(
        (rig.model.seen().len(), rig.door.seen().len()),
        (0, 0),
        "nothing spent after the gate said stop"
    );

    // a budget that cannot be read waits; it is not a failed try
    let rig = Rig::new(vec![remembered()], &[]);
    let (stdout, exit) = rig.run(&bytes, &[("BORING_EVENT_SINK_TIMEOUT", "nan")]);
    assert!(
        stdout.starts_with("deferred: daily budget unmeasured: "),
        "{stdout}"
    );
    assert_eq!(exit, 0);
    assert_eq!(rig.model.seen().len(), 0);

    // a section limit `int()` cannot read stops the worker before the budget is even asked
    let rig = Rig::new(vec![remembered()], &[]);
    let (stdout, exit) = rig.run(&bytes, &[("BORING_SECTION_MIN_CONTENT_CHARS", "")]);
    assert!(
        stdout.starts_with("failed: ValueError: invalid literal for int()"),
        "{stdout}"
    );
    assert_eq!(exit, 1);
    assert_eq!(
        (
            rig.model.seen().len(),
            rig.door.seen().len(),
            rig.events.seen().len()
        ),
        (0, 0, 0),
        "nothing asked of anyone"
    );

    // a file that is not UTF-8 is unreadable, not distilled with replaced characters
    let rig = Rig::new(vec![remembered()], &[]);
    let mut bad = item().to_string().into_bytes();
    let at = bad.windows(4).position(|w| w == b"s-on").unwrap();
    bad[at] = 0xff;
    let (stdout, exit) = rig.run(&bad, &[]);
    assert_eq!((stdout.as_str(), exit), ("", 2), "invalid UTF-8");
    assert_eq!(
        (rig.model.seen().len(), rig.events.seen().len()),
        (0, 0),
        "the gate is not even asked"
    );

    // not a queue item: a missing key, an unknown key, text that is not text, not JSON
    for broken in [
        json!({"session_id": "s", "agent": "a", "origin": "o", "repo": "r"}),
        json!({"session_id": "s", "agent": "a", "origin": "o", "repo": "r", "text": "t", "extra": 1}),
        json!({"session_id": "s", "agent": "a", "origin": "o", "repo": "r", "text": 5}),
        json!([1]),
    ] {
        let rig = Rig::new(vec![remembered()], &[]);
        let (stdout, exit) = rig.run(broken.to_string().as_bytes(), &[]);
        assert_eq!((stdout.as_str(), exit), ("", 2), "{broken}");
        assert_eq!(rig.model.seen().len(), 0);
    }
    let rig = Rig::new(vec![remembered()], &[]);
    assert_eq!(rig.run(b"not json", &[]).1, 2);

    // a file that is not there
    let rig = Rig::new(vec![remembered()], &[]);
    let missing = rig.dir.path().join("nope.json");
    assert_eq!(run_file(&rig.env(&[]), &missing).1, 2);
}
