//! The worker on its real path: the real binary (or `worker::tick`), the real sockets, and no test
//! switch standing in for the budget, the door, the model or the reachability check. A small server
//! on 127.0.0.1 plays the engine (health, events, the door's `remember`) and the model; everything
//! else is the closed port. Each scene is one a mutant of the worker would get wrong.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use serde_json::{Value, json};
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

const BIN: &str = env!("CARGO_BIN_EXE_drudge");
const CLOSED: &str = "http://127.0.0.1:9";
const EVIDENCE: &str = "PR #159 had 8 CI checks passing and eval-gate took 2m10s.";
const TEXT: &str = "[user] PR #159 CI 확인해줘\n[assistant] 8 checks 통과, eval-gate 2m10s 걸림. drudge/src/lib.rs 수정함.\n";

#[derive(Clone, Debug)]
struct Hit {
    method: String,
    path: String,
    body: String,
}

/// What the server answers: status and body.
type Answer = (u16, String);

struct Fake {
    url: String,
    hits: Arc<Mutex<Vec<Hit>>>,
}

impl Fake {
    fn hits(&self, method: &str, path: &str) -> Vec<Hit> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.method == method && h.path.starts_with(path))
            .cloned()
            .collect()
    }

    /// The `arguments` of every `remember` call the door got.
    fn remembers(&self) -> Vec<Value> {
        self.hits("POST", "/mcp")
            .iter()
            .map(|h| serde_json::from_str::<Value>(&h.body).unwrap()["params"]["arguments"].clone())
            .collect()
    }

    /// The `ingest_queue` events the worker sent the engine, as `session:status`.
    fn statuses(&self) -> Vec<String> {
        self.hits("POST", "/events")
            .iter()
            .filter_map(|h| serde_json::from_str::<Value>(&h.body).ok())
            .filter(|e| e["event"] == "ingest_queue")
            .map(|e| {
                format!(
                    "{}:{}",
                    e["session_id"].as_str().unwrap_or("-"),
                    e["status"].as_str().unwrap_or("?")
                )
            })
            .collect()
    }

    fn reasons(&self) -> Vec<String> {
        self.hits("POST", "/events")
            .iter()
            .filter_map(|h| serde_json::from_str::<Value>(&h.body).ok())
            .filter(|e| e["event"] == "ingest_queue")
            .map(|e| e["reason"].as_str().unwrap_or("").to_owned())
            .collect()
    }
}

fn note() -> String {
    let claims = json!([
        {"subject": "ingest", "predicate": "completion-state", "value": "retry-visible", "kind": "decision", "confidence": "certain"},
        {"subject": "ci", "predicate": "passed-checks", "value": "8", "kind": "fact", "confidence": "certain"},
        {"subject": "eval-gate", "predicate": "duration", "value": "2m10s", "kind": "fact", "confidence": "certain"},
        {"subject": "resolution-gate", "predicate": "next-step", "value": "add verifier", "kind": "next", "confidence": "certain"},
    ]);
    let body = format!(
        "## Problem\nHermes ingestion could claim success without a witness.\n## As-Is\nThe old state marked done.\n## To-Be\nRetry stays visible.\n## Decision\nUse retry backoff.\n## Evidence\n{EVIDENCE}\n## Result\nThe PR reached CLEAN state.\n## Next\nAdd a verifier."
    );
    json!({"title": "omb ingest truth witness PR #159", "body": body, "tags": ["omb"],
           "tools": ["git"], "concepts": ["ingest"], "claims": claims})
    .to_string()
}

fn message(text: &str) -> String {
    json!({"id": "msg_x", "type": "message", "role": "assistant", "model": "test-model",
           "content": [{"type": "text", "text": text}], "stop_reason": "end_turn",
           "stop_sequence": null, "usage": {"input_tokens": 100, "output_tokens": 100}})
    .to_string()
}

/// A day already spent: a row today that cost more than the day's dollar.
fn spent_rows() -> Value {
    json!([{"ts": chrono::Utc::now().to_rfc3339(), "llm_input_tokens": 0,
            "llm_output_tokens": 4_000_000}])
}

/// The server. `events` answers each read of the day's budget, given how many reads came before;
/// `model` answers each model call, given the request body.
fn serve(
    events: impl Fn(usize) -> Answer + Send + Sync + 'static,
    model: impl Fn(&str) -> Answer + Send + Sync + 'static,
) -> Fake {
    serve_with(events, model, |_| {
        (
            200,
            json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [
                {"type": "text", "text": "remembered: note 12"}]}})
            .to_string(),
        )
    })
}

/// [`serve`] with the door's `remember` handed in: given the request body, its answer.
fn serve_with(
    events: impl Fn(usize) -> Answer + Send + Sync + 'static,
    model: impl Fn(&str) -> Answer + Send + Sync + 'static,
    door: impl Fn(&str) -> Answer + Send + Sync + 'static,
) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits: Arc<Mutex<Vec<Hit>>> = Arc::default();
    let (events, model, door) = (Arc::new(events), Arc::new(model), Arc::new(door));
    let seen = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (seen, events, model, door) =
                (seen.clone(), events.clone(), model.clone(), door.clone());
            std::thread::spawn(move || {
                let Some(hit) = read_request(&mut stream) else {
                    return;
                };
                let (status, body) = {
                    let mut all = seen.lock().unwrap();
                    let reads = all
                        .iter()
                        .filter(|h| h.method == "GET" && h.path.starts_with("/events"))
                        .count();
                    all.push(hit.clone());
                    drop(all);
                    match (hit.method.as_str(), hit.path.split('?').next().unwrap()) {
                        ("GET", "/health") => {
                            (200, r#"{"status":"ok","db_healthy":true}"#.to_owned())
                        }
                        ("GET", "/events") => events(reads),
                        ("POST", "/events") => (200, "{}".to_owned()),
                        ("POST", "/mcp") => door(&hit.body),
                        ("POST", "/v1/messages") => model(&hit.body),
                        _ => (404, "{}".to_owned()),
                    }
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    Fake { url, hits }
}

/// The request on `stream`, or `None` for a socket that connected and said nothing (the worker's
/// reachability probe does exactly that).
fn read_request(stream: &mut std::net::TcpStream) -> Option<Hit> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head_end, length) = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..n]);
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..at]).to_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (at + 4, length);
        }
    };
    while data.len() < head_end + length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut first = head.lines().next()?.split(' ');
    Some(Hit {
        method: first.next()?.to_owned(),
        path: first.next()?.to_owned(),
        body: String::from_utf8_lossy(&data[head_end..]).into_owned(),
    })
}

fn quiet_events() -> impl Fn(usize) -> Answer + Send + Sync + 'static {
    |_| (200, json!({"entries": []}).to_string())
}

fn good_model() -> impl Fn(&str) -> Answer + Send + Sync + 'static {
    |_| (200, message(&note()))
}

struct Home {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        Self { _dir: dir, path }
    }

    fn marks(&self) -> PathBuf {
        self.path.join(".cache/boring-distill")
    }

    fn has(&self, rel: &str) -> bool {
        self.marks().join(rel).exists()
    }

    fn queue(&self, sid: &str, at: f64, since: Option<f64>, until: Option<f64>, text: &str) {
        let dir = self.marks().join("queue");
        std::fs::create_dir_all(&dir).unwrap();
        let item = json!({"session_id": sid, "agent": "claude-code", "origin": "personal",
            "repo": "r", "text": text, "enqueued_at": at, "since": since, "until": until});
        std::fs::write(dir.join(format!("{sid}.json")), item.to_string()).unwrap();
    }

    fn pairs(&self, door: &str, model: &str) -> Vec<(String, String)> {
        let p = |k: &str, v: &str| (k.to_owned(), v.to_owned());
        vec![
            p("HOME", self.path.to_str().unwrap()),
            p("PATH", &std::env::var("PATH").unwrap_or_default()),
            p(
                "BORING_CONFIG",
                self.path.join("none.json").to_str().unwrap(),
            ),
            p("BORING_DOOR_URL", door),
            p("BORING_EVENT_SINK", "both"),
            p("BORING_EVENT_SINK_URL", &format!("{door}/events")),
            p(
                "BORING_EVENT_LOG",
                self.path.join("events.ndjson").to_str().unwrap(),
            ),
            p("BORING_EVENT_SINK_TIMEOUT", "5"),
            p("DISTILL_REMEMBER_TIMEOUT", "10"),
            p("BORING_DISTILL_PROVIDER", "anthropic"),
            p("BORING_DISTILL_API_KEY", "sk-test"),
            p("BORING_DISTILL_MODEL", "test-model"),
            p("BORING_DISTILL_BASE_URL", model),
            p("BORING_LLM_BASE_URL", model),
            p("BORING_DISTILL_RESOLUTION", "compact"),
        ]
    }

    /// `drudge distill worker [--drain-only]` with nothing standing in for anything.
    fn run(&self, door: &str, model: &str, args: &[&str]) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.args(["distill", "worker"])
            .args(args)
            .env_clear()
            .stdin(Stdio::null());
        for (k, v) in self.pairs(door, model) {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

fn text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn set_done_time(home: &Home, sid: &str, secs: u64) {
    std::fs::create_dir_all(home.marks()).unwrap();
    let path = home.marks().join(format!("{sid}.ts"));
    std::fs::write(&path, "x").unwrap();
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

/// Door, events and model all answer: the session is distilled once, the door gets the note with
/// the session's `since` and `until`, and the queue file and the markers say it is done.
#[test]
fn all_three_open_the_note_reaches_the_door_with_its_window() {
    let home = Home::new();
    let fake = serve(quiet_events(), good_model());
    home.queue("s1", 5.0, Some(100.0), Some(200.0), TEXT);
    let out = home.run(&fake.url, &fake.url, &["--drain-only"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(fake.hits("POST", "/v1/messages").len(), 1, "{}", text(&out));
    let remembered = fake.remembers();
    assert_eq!(remembered.len(), 1, "{}", text(&out));
    assert_eq!(remembered[0]["omb_session_id"], "s1");
    // The door's arguments are strings, as Python's `str()` writes them.
    assert_eq!(remembered[0]["omb_session_since"], "100");
    assert_eq!(remembered[0]["omb_session_until"], "200");
    assert!(home.has("s1.ts") && !home.has("queue/s1.json"));
    assert_eq!(fake.statuses(), ["s1:ok"]);
}

/// A day that cannot be measured spends nothing: the engine's events answer 500, so no model call,
/// no `remember`, the queue file stays, and the tick says it deferred.
#[test]
fn a_day_that_cannot_be_measured_spends_nothing() {
    let home = Home::new();
    let fake = serve(|_| (500, "{}".to_owned()), good_model());
    home.queue("s1", 5.0, None, None, TEXT);
    let out = home.run(&fake.url, &fake.url, &["--drain-only"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        fake.hits("POST", "/v1/messages").is_empty(),
        "{}",
        text(&out)
    );
    assert_eq!(fake.remembers().len(), 0);
    assert!(home.has("queue/s1.json") && !home.has("s1.ts") && !home.has("s1.retry"));
    assert_eq!(fake.statuses(), ["-:deferred"]);
    assert!(
        fake.reasons()[0].contains("daily budget unmeasured"),
        "{:?}",
        fake.reasons()
    );
}

/// The day's budget is read from the engine, asked for what the budget needs (today's
/// `distill_resolution` rows), and a day already spent defers the queue before any model call.
#[test]
fn a_spent_day_defers_the_queue_before_the_model() {
    let home = Home::new();
    let fake = serve(
        |_| (200, json!({"entries": spent_rows()}).to_string()),
        good_model(),
    );
    home.queue("s1", 5.0, None, None, TEXT);
    let out = home.run(&fake.url, &fake.url, &["--drain-only"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let reads = fake.hits("GET", "/events");
    assert!(
        !reads.is_empty(),
        "the budget was never read: {}",
        text(&out)
    );
    assert!(
        reads[0].path.contains("component=distill-session")
            && reads[0].path.contains("event=distill_resolution"),
        "{}",
        reads[0].path
    );
    assert!(fake.hits("POST", "/v1/messages").is_empty());
    assert!(home.has("queue/s1.json") && !home.has("s1.retry"));
    assert!(
        fake.reasons()[0].starts_with("daily budget: $"),
        "{:?}",
        fake.reasons()
    );
}

/// The budget is asked again before each session: the first is within it and spends the day, so the
/// second is deferred and the model is called once, not twice.
#[test]
fn the_budget_is_asked_again_before_each_session() {
    let home = Home::new();
    let fake = serve(
        |reads| {
            if reads == 0 {
                (200, json!({"entries": []}).to_string())
            } else {
                (200, json!({"entries": spent_rows()}).to_string())
            }
        },
        good_model(),
    );
    home.queue("s1", 5.0, None, None, TEXT);
    home.queue("s2", 6.0, None, None, TEXT);
    let out = home.run(&fake.url, &fake.url, &["--drain-only"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(
        fake.hits("POST", "/v1/messages").len(),
        1,
        "the second session was paid for: {}",
        text(&out)
    );
    assert!(home.has("s1.ts") && !home.has("queue/s1.json"));
    assert!(home.has("queue/s2.json") && !home.has("s2.ts"));
    assert_eq!(fake.statuses(), ["s1:ok", "-:deferred"]);
}

/// A model nobody listens at defers the queue instead of spending a try on every session: nothing
/// is marked, nothing is called, and the tick says which socket it was.
#[test]
fn a_model_nobody_listens_at_defers_the_queue_and_spends_no_try() {
    let home = Home::new();
    let fake = serve(quiet_events(), good_model());
    home.queue("s1", 5.0, None, None, TEXT);
    let out = home.run(&fake.url, CLOSED, &["--drain-only"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(fake.remembers().len(), 0);
    assert!(home.has("queue/s1.json") && !home.has("s1.retry") && !home.has("s1.ts"));
    assert_eq!(fake.statuses(), ["-:deferred"]);
    assert!(
        fake.reasons()[0].starts_with("unreachable: llm 127.0.0.1:9"),
        "{:?}",
        fake.reasons()
    );
}

/// A door that is closed (its health check says it cannot write) is not asked and the model is not
/// asked either: nothing is spent on a note that could not be kept.
#[test]
fn a_closed_door_stops_the_tick_before_the_model() {
    let home = Home::new();
    let fake = serve(quiet_events(), good_model());
    home.queue("s1", 5.0, None, None, TEXT);
    // The door is a port nobody listens at; the engine events and the model are up.
    let mut cmd = Command::new(BIN);
    cmd.args(["distill", "worker", "--drain-only"])
        .env_clear()
        .stdin(Stdio::null());
    for (k, v) in home.pairs(&fake.url, &fake.url) {
        cmd.env(k, v);
    }
    cmd.env("BORING_DOOR_URL", CLOSED);
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        fake.hits("POST", "/v1/messages").is_empty(),
        "the model was asked with the door closed: {}",
        text(&out)
    );
    assert!(home.has("queue/s1.json") && !home.has("s1.retry"));
}

/// A session far longer than any one prompt is queued whole and reaches the model whole (the engine
/// splits it itself): the last words of it are in what the model was sent.
#[test]
fn a_long_session_is_queued_whole_and_the_model_gets_all_of_it() {
    let home = Home::new();
    let fake = serve(quiet_events(), good_model());
    let sessions = home.path.join(".claude/projects/-a");
    std::fs::create_dir_all(&sessions).unwrap();
    let filler = "리팩터링 진행 상황과 테스트 결과를 계속 확인했다. ".repeat(40);
    let mut rows = String::new();
    for i in 0..60 {
        for role in ["user", "assistant"] {
            rows.push_str(
                &json!({"type": role, "timestamp": format!("2026-12-01T10:{:02}:00Z", i % 60),
                        "cwd": "", "message": {"role": role,
                        "content": format!("{role} turn {i} {filler}")}})
                .to_string(),
            );
            rows.push('\n');
        }
    }
    rows.push_str(
        &json!({"type": "user", "timestamp": "2026-12-01T11:59:00Z", "cwd": "",
                "message": {"role": "user", "content": "LAST-WORDS-OF-THE-SESSION"}})
        .to_string(),
    );
    rows.push('\n');
    let path = sessions.join("long.jsonl");
    std::fs::write(&path, &rows).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let out = home.run(&fake.url, &fake.url, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let queued = home.marks().join("queue/long.json");
    let item: Value = if queued.exists() {
        serde_json::from_slice(&std::fs::read(&queued).unwrap()).unwrap()
    } else {
        Value::Null
    };
    let sent: String = fake
        .hits("POST", "/v1/messages")
        .iter()
        .map(|h| h.body.clone())
        .collect();
    // Whether the same tick also drained it or not, the whole of it was offered: the model saw
    // the first turn and the last words.
    assert!(
        sent.contains("LAST-WORDS-OF-THE-SESSION") && sent.contains("turn 0 "),
        "queued {:?}, model sent {} bytes: {}",
        item["text"].as_str().map(str::len),
        sent.len(),
        text(&out)
    );
}

/// An item's own `since` is what the door gets, whatever the done marker says: the marker of a
/// session that failed and was retried, or was queued again by a hook, can be anywhere.
#[test]
fn the_items_own_since_is_what_the_door_gets_not_the_done_marker() {
    let home = Home::new();
    let fake = serve(quiet_events(), good_model());
    set_done_time(&home, "s1", 1_700_000_000);
    home.queue("s1", 1_800_000_000.0, Some(100.0), None, TEXT);
    let out = home.run(&fake.url, &fake.url, &["--drain-only"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let remembered = fake.remembers();
    assert_eq!(remembered.len(), 1, "{}", text(&out));
    assert_eq!(remembered[0]["omb_session_since"], "100");
}

/// A broken `.retry` beside a session the offer cannot read does not end the tick: the count starts
/// again, the session is marked, and the one behind it is still queued and distilled.
#[test]
fn a_broken_retry_marker_beside_an_unreadable_session_does_not_end_the_scan() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = Home::new();
    let fake = serve(quiet_events(), good_model());
    let dir = home.path.join(".claude/projects/-a");
    std::fs::create_dir_all(&dir).unwrap();
    let row = |role: &str| {
        json!({"type": role, "timestamp": "2026-12-01T10:00:00Z", "cwd": "",
               "message": {"role": role, "content": format!("{role} {}", "word ".repeat(4000))}})
        .to_string()
            + "\n"
    };
    for (name, age) in [("locked", 9000), ("fine", 8000)] {
        let path = dir.join(format!("{name}.jsonl"));
        std::fs::write(&path, row("user") + &row("assistant")).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }
    std::fs::set_permissions(
        dir.join("locked.jsonl"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    std::fs::create_dir_all(home.marks()).unwrap();
    let retry = home.marks().join("locked.retry");
    std::fs::write(&retry, [0xFF, 0xFE, b'\n', b'2']).unwrap();
    // Old enough that the session is tried again.
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_hours(250);
    std::fs::File::options()
        .write(true)
        .open(&retry)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    let out = home.run(&fake.url, &fake.url, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let counted = std::fs::read_to_string(home.marks().join("locked.retry")).unwrap();
    assert!(
        counted.ends_with("\n1"),
        "the count starts again: {counted:?}"
    );
    assert!(
        home.has("fine.ts"),
        "the session behind it was distilled: {}",
        text(&out)
    );
}

/// Inside the hermes container the session folders and the markers are the host's, mounted at the
/// mount point: the offer finds a session under it and queues it in the host's queue; a failed try
/// leaves its retry marker there too, never in the container's own home.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_the_container_sessions_and_markers_are_the_hosts() {
    use drudge::hook::{Env, Outcome};
    let tmp = Home::new();
    let container_home = tmp.path.join("root");
    let mount = tmp.path.join("host");
    let sessions = mount.join(".claude/projects/-a");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&container_home).unwrap();
    let filler = "리팩터링 진행 상황과 테스트 결과를 계속 확인했다. ".repeat(60);
    let mut rows = String::new();
    for i in 0..12 {
        for role in ["user", "assistant"] {
            rows.push_str(
                &json!({"type": role, "timestamp": format!("2026-12-01T10:{i:02}:00Z"), "cwd": "",
                        "message": {"role": role, "content": format!("{role} {i} {filler}")}})
                .to_string(),
            );
            rows.push('\n');
        }
    }
    let path = sessions.join("c1.jsonl");
    std::fs::write(&path, rows).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    // The model answers 500: the try fails and is counted.
    let fake = serve(quiet_events(), |_| (500, "{}".to_owned()));
    let home = Home {
        _dir: tempfile::tempdir().unwrap(),
        path: container_home.clone(),
    };
    let mut pairs = home.pairs(&fake.url, &fake.url);
    pairs.push(("BORING_IN_CONTAINER".to_owned(), "1".to_owned()));
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let env = Env::from_pairs(&refs).with_host_mount(mount.to_str().unwrap());
    let mut out = Outcome::default();
    let code = drudge::worker::tick(&env, false, &mut out).await;
    assert_eq!(code, 0, "{}", out.stderr);
    let host_marks = mount.join(".cache/boring-distill");
    assert!(
        host_marks.join("queue/c1.json").exists() || host_marks.join("c1.retry").exists(),
        "the session under the mount was not offered: {}",
        out.stderr
    );
    assert!(
        host_marks.join("c1.retry").exists(),
        "the failed try left no marker at the host's: {}",
        out.stderr
    );
    assert!(
        !container_home
            .join(".cache/boring-distill/c1.retry")
            .exists()
            && !container_home.join(".cache/boring-distill/queue").exists(),
        "markers went to the container's own home"
    );
}

// ---- A session queued again while it is being distilled, against the door's real duplicate gate.
//
// The door here is not "always remembered": every `remember` goes through the Python
// `check_duplicate`/`dedup_gate` (tests/fixtures/worker_real/door_gate.py) over a vault that keeps
// what it was told, with the arguments the worker really sent. The one that queues is the real
// `drudge hook distill`; the model is a script.

fn python() -> PathBuf {
    if let Ok(p) = std::env::var("DISTILL_PARITY_PYTHON") {
        return PathBuf::from(p);
    }
    let venv = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.venv/bin/python");
    if venv.exists() {
        return venv;
    }
    PathBuf::from("python3")
}

/// What the gate did with each `remember`, and the vault it keeps.
#[derive(Clone)]
struct Gate {
    vault: PathBuf,
    log: Arc<Mutex<Vec<Value>>>,
}

impl Gate {
    fn new(home: &Home) -> Self {
        Self {
            vault: home.path.join("vault.json"),
            log: Arc::default(),
        }
    }

    fn door(&self) -> impl Fn(&str) -> Answer + Send + Sync + 'static + use<> {
        let gate = self.clone();
        move |body| {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
            let script = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/worker_real/door_gate.py");
            let mut child = Command::new(python())
                .arg(script)
                .arg(root)
                .arg(&gate.vault)
                .env_clear()
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(body.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "door_gate.py: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let said: Value = serde_json::from_slice(&out.stdout).unwrap();
            gate.log.lock().unwrap().push(said["log"].clone());
            (200, said["reply"].to_string())
        }
    }

    /// `kept` or `skipped`, and the since it carried, per call.
    fn outcomes(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|l| {
                format!(
                    "{}@{}",
                    l["outcome"].as_str().unwrap_or("?"),
                    l["since"].as_str().unwrap_or("-")
                )
            })
            .collect()
    }

    fn vault_text(&self) -> String {
        std::fs::read_to_string(&self.vault).unwrap_or_default()
    }
}

fn session_row(text: &str, at: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let stamp = chrono::DateTime::from_timestamp_micros((at * 1e6) as i64)
        .unwrap()
        .format("%Y-%m-%dT%H:%M:%S%.6fZ")
        .to_string();
    json!({"type": "user", "timestamp": stamp, "cwd": "/nowhere/app",
           "message": {"role": "user", "content": text}})
    .to_string()
        + "\n"
}

fn clock() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// A transcript the end hook reads: two long turns, a minute before now.
fn first_part(path: &Path) {
    let rows: String = (0..2)
        .map(|i| {
            session_row(
                &format!("PR #12 make {}", "word ".repeat(200)),
                clock() - 120.0 + f64::from(i),
            )
        })
        .collect();
    std::fs::write(path, rows).unwrap();
}

fn grow_with(path: &Path, word: &str) {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(
        session_row(&format!("{word} make PR #13 {}", "w ".repeat(400)), clock()).as_bytes(),
    )
    .unwrap();
}

/// The real end hook, as it fires when a session ends.
fn end_hook(home: &Path, transcript: &Path) -> Output {
    let mut child = Command::new(BIN)
        .args(["hook", "distill"])
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("BORING_CONFIG", home.join("none.json"))
        .env("BORING_DOOR_URL", CLOSED)
        .env("BORING_EVENT_SINK", "spool")
        .env("BORING_EVENT_LOG", home.join("events.ndjson"))
        .env("DISTILL_THROTTLE_MIN", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let payload = json!({"session_id": "s1", "transcript_path": transcript,
                         "cwd": "/nowhere/app", "hook_event_name": "SessionEnd"});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// A note about PR #`pr` whose claims and concepts are about `word`.
fn session_note(title: &str, intro: &str, pr: u32, word: &str) -> String {
    let kinds = ["decision", "as_is", "to_be", "fact", "evidence", "metric"];
    let claims: Vec<Value> = kinds
        .iter()
        .enumerate()
        .map(|(i, k)| {
            json!({"subject": word, "predicate": format!("{}{i}", &word[..1]),
                   "value": format!("{word} gate {i}"), "kind": k, "confidence": "high"})
        })
        .collect();
    let body = format!(
        "{intro}\n\n## Problem\n- PR #{pr} 를 make 로 확인해야 했다.\n## As-Is\n- 옛 상태는 끝남으로 적혔다.\n## To-Be\n- 재시도가 보인다.\n## Decision\n- PR #{pr} 에 재시도를 쓴다.\n## Evidence\n- PR #{pr} make\n## Result\n- PR #{pr} 가 CLEAN 이 되었다.\n## Next\n- 검증기를 더한다."
    );
    json!({"title": title, "body": body, "tags": [word.to_lowercase()],
           "tools": [word.to_lowercase()], "concepts": [format!("gate {}", word.to_lowercase())],
           "claims": claims})
    .to_string()
}

fn old_note() -> String {
    // PR #12, the first part of every scene.
    session_note(
        "재시도 표식이 보이게 함",
        "재시도가 이제 보인다.",
        12,
        "RETRY",
    )
}

fn zebra() -> String {
    session_note("얼룩말 입구를 정함", "새로 ZEBRA 를 정했다.", 13, "ZEBRA")
}

fn giraffe() -> String {
    session_note("기린 출구를 고침", "새로 GIRAFFE 를 정했다.", 13, "GIRAFFE")
}

/// The note the model writes when it was given the later part only but writes the first part's
/// again with a word of the new one: the door's probable-session rule reads it as the same note.
fn old_again() -> String {
    session_note(
        "재시도 표식이 보이게 함, 그리고 새 일",
        "재시도가 이제 보인다. 새로 ZEBRA 를 정했다.",
        12,
        "RETRY",
    )
}

/// One scene: the transcript, the fake engine with the real gate, the script of model answers
/// (`None` = the model fails), and what happens in the middle of a model call.
struct Tail {
    home: Home,
    transcript: PathBuf,
    fake: Fake,
    gate: Gate,
}

type During = Vec<(usize, Box<dyn Fn(&Path, &Path) + Send + Sync>)>;

fn tail_scene(answers: Vec<Option<String>>, during: During) -> Tail {
    tail_scene_with(answers, None, during)
}

/// [`tail_scene`] where, from the second call on, `by_prompt` (if any) writes the note from what
/// the model was sent: a model that re-writes the first part when it is shown the first part.
fn tail_scene_with(
    answers: Vec<Option<String>>,
    by_prompt: Option<fn(&str) -> String>,
    during: During,
) -> Tail {
    let home = Home::new();
    let transcript = home.path.join("t.jsonl");
    first_part(&transcript);
    let gate = Gate::new(&home);
    let calls = Arc::new(Mutex::new(0usize));
    let (h, t) = (home.path.clone(), transcript.clone());
    let fake = serve_with(
        quiet_events(),
        move |body| {
            let k = {
                let mut n = calls.lock().unwrap();
                *n += 1;
                *n
            };
            for (at, f) in &during {
                if *at == k {
                    f(&h, &t);
                }
            }
            if let (true, Some(write)) = (k >= 2, by_prompt) {
                return (200, message(&write(body)));
            }
            match answers.get(k - 1).cloned().flatten() {
                Some(a) => (200, message(&a)),
                None => (400, r#"{"error": "boom"}"#.to_owned()),
            }
        },
        gate.door(),
    );
    Tail {
        home,
        transcript,
        fake,
        gate,
    }
}

impl Tail {
    fn queue_from_hook(&self) {
        let out = end_hook(&self.home.path, &self.transcript);
        assert!(
            self.home.has("queue/s1.json"),
            "the hook queued nothing: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn tick(&self) -> Output {
        self.home
            .run(&self.fake.url, &self.fake.url, &["--drain-only"])
    }

    fn model_calls(&self) -> usize {
        self.fake.hits("POST", "/v1/messages").len()
    }

    fn queued(&self) -> Option<Value> {
        let path = self.home.marks().join("queue/s1.json");
        path.exists()
            .then(|| serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap())
    }

    /// The words of the notes the vault holds.
    fn vault_has(&self, word: &str) -> bool {
        self.gate.vault_text().contains(word)
    }
}

fn hook_now(home: &Path, transcript: &Path) {
    end_hook(home, transcript);
}

/// Scene 1: the session grows while its first part is distilled. The next tick distills the later
/// part only, after the first, and the door keeps both; the model is called twice, not three times.
/// The file the worker rewrote is what the hook would have queued after the done marker.
#[test]
fn scene_1_grown_during_the_distill_both_parts_are_kept() {
    let during: During = vec![(
        1,
        Box::new(|h, t| {
            grow_with(t, "ZEBRA");
            hook_now(h, t);
        }),
    )];
    let s = tail_scene(vec![Some(old_note()), Some(zebra())], during);
    s.queue_from_hook();
    let first = s.tick();
    assert_eq!(first.status.code(), Some(0), "{}", text(&first));
    let carried = s.queued().expect("the later part waits in the queue");
    assert!(
        carried["since"].as_f64().is_some()
            && !carried["text"].as_str().unwrap().contains("PR #12"),
        "{carried}"
    );

    // What the end hook queues after the done marker, with the queue file out of the way.
    let mine = s.home.marks().join("queue/s1.json");
    let saved = std::fs::read(&mine).unwrap();
    std::fs::remove_file(&mine).unwrap();
    end_hook(&s.home.path, &s.transcript);
    let hooked = s.queued().expect("the hook queued the later part");
    for key in ["session_id", "text"] {
        assert_eq!(hooked[key], carried[key], "{key}");
    }
    assert!(
        (hooked["since"].as_f64().unwrap() - carried["since"].as_f64().unwrap()).abs() < 0.001,
        "{hooked} vs {carried}"
    );
    std::fs::write(&mine, saved).unwrap();

    let second = s.tick();
    assert_eq!(second.status.code(), Some(0), "{}", text(&second));
    assert_eq!(s.model_calls(), 2, "{}", text(&second));
    assert_eq!(s.gate.outcomes().len(), 2, "{:?}", s.gate.outcomes());
    assert!(
        s.gate.outcomes().iter().all(|o| o.starts_with("stored")),
        "{:?}",
        s.gate.outcomes()
    );
    assert!(s.vault_has("RETRY") && s.vault_has("ZEBRA"));
    assert!(s.queued().is_none());
}

/// Scene 2: the same, and the model fails on the next tick. The file keeps its own `since` through
/// the failure and the retry marker; the tick after that distills the later part, once.
#[test]
fn scene_2_a_model_failure_on_the_later_part_loses_nothing() {
    let during: During = vec![(
        1,
        Box::new(|h, t| {
            grow_with(t, "ZEBRA");
            hook_now(h, t);
        }),
    )];
    let s = tail_scene(vec![Some(old_note()), None, Some(zebra())], during);
    s.queue_from_hook();
    s.tick();
    let before = s.queued().unwrap();
    let failed = s.tick();
    assert_eq!(failed.status.code(), Some(0), "{}", text(&failed));
    assert!(s.home.has("s1.retry"));
    assert_eq!(s.queued().unwrap()["since"], before["since"]);
    let third = s.tick();
    assert_eq!(third.status.code(), Some(0), "{}", text(&third));
    assert!(s.vault_has("RETRY") && s.vault_has("ZEBRA"));
    assert_eq!(s.model_calls(), 3);
    assert_eq!(
        s.gate.outcomes().len(),
        2,
        "kept twice, never refused: {:?}",
        s.gate.outcomes()
    );
    assert!(s.queued().is_none());
}

/// Scene 3: a later part that already had a `since` grows again while it is distilled.
#[test]
fn scene_3_a_tail_that_grows_again_during_its_own_distill() {
    let during: During = vec![(
        2,
        Box::new(|h, t| {
            grow_with(t, "GIRAFFE");
            hook_now(h, t);
        }),
    )];
    let s = tail_scene(
        vec![Some(old_note()), Some(zebra()), Some(giraffe())],
        during,
    );
    s.queue_from_hook();
    s.tick();
    // The door compares the whole seconds of two `since` values: the later part is queued more
    // than a second after the first, as a real distill (a model call) makes it.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    grow_with(&s.transcript, "ZEBRA");
    hook_now(&s.home.path, &s.transcript);
    let second = s.tick();
    assert_eq!(second.status.code(), Some(0), "{}", text(&second));
    assert!(s.queued().is_some(), "the third part waits");
    let third = s.tick();
    assert_eq!(third.status.code(), Some(0), "{}", text(&third));
    assert!(
        s.vault_has("RETRY") && s.vault_has("ZEBRA") && s.vault_has("GIRAFFE"),
        "door said {:?}; model calls {}; {}",
        s.gate.outcomes(),
        s.model_calls(),
        text(&third)
    );
    assert_eq!(s.model_calls(), 3);
    assert!(s.queued().is_none());
}

/// Scene 4: grown a second time between two ticks, with the later part still waiting.
#[test]
fn scene_4_grown_a_third_time_between_two_ticks() {
    let during: During = vec![(
        1,
        Box::new(|h, t| {
            grow_with(t, "ZEBRA");
            hook_now(h, t);
        }),
    )];
    let both = session_note(
        "기린 출구와 입구를 고침",
        "새로 GIRAFFE 그리고 ZEBRA 를 정했다.",
        13,
        "GIRAFFE",
    );
    let s = tail_scene(vec![Some(old_note()), Some(both)], during);
    s.queue_from_hook();
    s.tick();
    grow_with(&s.transcript, "GIRAFFE");
    hook_now(&s.home.path, &s.transcript);
    let second = s.tick();
    assert_eq!(second.status.code(), Some(0), "{}", text(&second));
    assert_eq!(s.model_calls(), 2, "{}", text(&second));
    assert!(s.vault_has("RETRY") && s.vault_has("GIRAFFE"));
    assert!(s.queued().is_none());
}

/// Scene 5: an end hook that fires with nothing new, during the distill and after it. The model is
/// called once, the door is asked once, and nothing is refused.
#[test]
fn scene_5_a_hook_with_nothing_new_costs_nothing() {
    let during: During = vec![(1, Box::new(hook_now))];
    let s = tail_scene(vec![Some(old_note()), Some(zebra())], during);
    s.queue_from_hook();
    let first = s.tick();
    assert_eq!(first.status.code(), Some(0), "{}", text(&first));
    assert!(s.queued().is_none(), "nothing new: the file is gone");
    // After the done marker a hook with nothing new queues nothing (Python queued the whole
    // transcript again, which took the done marker away and paid for the session twice).
    end_hook(&s.home.path, &s.transcript);
    assert!(s.queued().is_none(), "nothing new: not queued");
    assert!(s.home.has("s1.ts"), "and the done marker stays");
    let second = s.tick();
    assert_eq!(second.status.code(), Some(0), "{}", text(&second));
    assert!(s.queued().is_none(), "{}", text(&second));
    assert_eq!(s.model_calls(), 1);
    assert_eq!(s.gate.outcomes().len(), 1, "{:?}", s.gate.outcomes());
}

/// What a model does: shown the first part again it writes the first note again (with a word of
/// the new part), shown only the later part it writes about that.
fn model_that_follows_what_it_is_shown(prompt: &str) -> String {
    if prompt.contains("PR #12 make") {
        old_again()
    } else {
        zebra()
    }
}

/// Scene 6: a later part whose note would resemble the first one if the model were shown the first
/// part again. It is shown the later part only, so its note is about that and the door keeps it;
/// sent the whole text, the model writes the first note again and the door drops it as the same
/// session's probable duplicate.
#[test]
fn scene_6_a_note_of_the_second_part_that_would_resemble_the_first() {
    let during: During = vec![(
        1,
        Box::new(|h, t| {
            grow_with(t, "ZEBRA");
            hook_now(h, t);
        }),
    )];
    let s = tail_scene_with(
        vec![Some(old_note())],
        Some(model_that_follows_what_it_is_shown),
        during,
    );
    s.queue_from_hook();
    s.tick();
    let second = s.tick();
    assert_eq!(second.status.code(), Some(0), "{}", text(&second));
    assert_eq!(s.model_calls(), 2);
    assert!(
        s.vault_has("RETRY") && s.vault_has("ZEBRA"),
        "door said {:?}: {}",
        s.gate.outcomes(),
        text(&second)
    );
}
