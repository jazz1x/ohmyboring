//! The worker on its real path: the real binary (or `worker::tick`), the real sockets, and no test
//! switch standing in for the budget, the door, the model or the reachability check. A small server
//! on 127.0.0.1 plays the engine (health, events, the door's `remember`) and the model; everything
//! else is the closed port. Each scene is one a mutant of the worker would get wrong.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use serde_json::{Value, json};
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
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
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits: Arc<Mutex<Vec<Hit>>> = Arc::default();
    let (events, model) = (Arc::new(events), Arc::new(model));
    let seen = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (seen, events, model) = (seen.clone(), events.clone(), model.clone());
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
                        ("POST", "/mcp") => (
                            200,
                            json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [
                                {"type": "text", "text": "remembered: note 12"}]}})
                            .to_string(),
                        ),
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

/// A later turn of a session that is already in memory has no `since` of its own: the door gets
/// the time the earlier part ends, or it would take the note for the same one again and drop it.
#[test]
fn a_later_turn_with_no_start_goes_to_the_door_after_the_earlier_part() {
    let home = Home::new();
    let fake = serve(quiet_events(), good_model());
    set_done_time(&home, "s1", 1_700_000_000);
    home.queue("s1", 1_800_000_000.0, None, None, TEXT);
    let out = home.run(&fake.url, &fake.url, &["--drain-only"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let remembered = fake.remembers();
    assert_eq!(remembered.len(), 1, "{}", text(&out));
    assert_eq!(remembered[0]["omb_session_since"], "1700000000");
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
