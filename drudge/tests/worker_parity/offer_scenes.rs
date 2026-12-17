//! The offer half of a tick (`main` up to the drain): the same sessions under the same HOME, scanned
//! by `ingest-worker.py` (its drain switched off) and by `worker::tick`; then what each said, queued
//! and marked. Plus the faults Python dies on, which only Rust is run against.

use super::{python_path, repo_root};
use drudge::hook::{Env, Outcome};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

/// One file of a scene's HOME, and how old it is (its mtime), and its mode.
#[derive(Clone)]
pub struct Entry {
    path: String,
    bytes: Vec<u8>,
    age: f64,
    mode: Option<u32>,
}

fn at(path: &str, bytes: &[u8], age: f64) -> Entry {
    Entry {
        path: path.to_owned(),
        bytes: bytes.to_vec(),
        age,
        mode: None,
    }
}

/// A Claude transcript with `rows` user rows of `words` words each; `cwd` and a timestamp on them.
fn transcript(rows: usize, words: usize, cwd: &str, stamp: bool) -> Vec<u8> {
    let mut text = String::new();
    for i in 0..rows {
        let mut row = json!({
            "type": "user",
            "message": {"role": "user", "content": "word ".repeat(words)},
            "cwd": cwd,
        });
        if stamp {
            row["timestamp"] = json!(format!("2026-12-01T00:00:{:02}Z", i % 60));
        }
        text.push_str(&row.to_string());
        text.push('\n');
    }
    // A row the reader has no use for, so the file clears the 20 KB floor whatever its text is.
    text.push_str(&json!({"type": "summary", "pad": "x".repeat(21_000)}).to_string());
    text.push('\n');
    text.into_bytes()
}

fn session(proj: &str, sid: &str, age: f64) -> Entry {
    at(
        &format!(".claude/projects/{proj}/{sid}.jsonl"),
        &transcript(2, 200, "/nowhere/app", true),
        age,
    )
}

fn marker(name: &str) -> Entry {
    at(
        &format!(".cache/boring-distill/{name}"),
        b"1700000000.0\n",
        0.0,
    )
}

fn queued(sid: &str, at_secs: f64) -> Entry {
    let item = json!({"session_id": sid, "agent": "claude-code", "origin": "personal", "repo": "r",
                      "text": "x", "enqueued_at": at_secs, "since": null, "until": null});
    at(
        &format!(".cache/boring-distill/queue/{sid}.json"),
        item.to_string().as_bytes(),
        0.0,
    )
}

struct Scene {
    name: &'static str,
    files: Vec<Entry>,
    env: Vec<(&'static str, &'static str)>,
}

fn scene(name: &'static str, files: Vec<Entry>) -> Scene {
    Scene {
        name,
        files,
        env: Vec::new(),
    }
}

fn lay_out(work: &Path, name: &str, side: &str, files: &[Entry]) -> PathBuf {
    let home = work.join(format!("{name}-{side}"));
    std::fs::create_dir_all(&home).unwrap();
    let home = home.canonicalize().unwrap();
    for f in files {
        let path = home.join(&f.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &f.bytes).unwrap();
        if f.age > 0.0 {
            let when = SystemTime::now() - Duration::from_secs_f64(f.age);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
    }
    for f in files {
        if let Some(mode) = f.mode {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(home.join(&f.path), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
    }
    home
}

/// The closed port: nothing listens there, so a scene that forgets to say where its door, events
/// or model are can never reach the real 7700, 7710 or 11434.
const CLOSED: &str = "http://127.0.0.1:9";

fn base_env(home: &Path) -> Vec<(String, String)> {
    vec![
        ("HOME".to_owned(), home.to_str().unwrap().to_owned()),
        ("PATH".to_owned(), std::env::var("PATH").unwrap_or_default()),
        ("BORING_DOOR_URL".to_owned(), CLOSED.to_owned()),
        (
            "BORING_EVENT_SINK_URL".to_owned(),
            format!("{CLOSED}/events"),
        ),
        ("BORING_DISTILL_BASE_URL".to_owned(), format!("{CLOSED}/v1")),
        ("BORING_LLM_BASE_URL".to_owned(), format!("{CLOSED}/v1")),
        ("BORING_EVENT_SINK".to_owned(), "spool".to_owned()),
        (
            "BORING_EVENT_LOG".to_owned(),
            home.join("events.ndjson").to_str().unwrap().to_owned(),
        ),
    ]
}

/// A number written with a fraction is a clock or a duration; the scenes do not compare those.
fn mask_numbers(text: &str) -> String {
    let mut out = String::new();
    let mut digits = String::new();
    let flush = |digits: &mut String, out: &mut String| {
        if digits.contains('.') && digits.len() > 6 {
            out.push('N');
        } else {
            out.push_str(digits);
        }
        digits.clear();
    };
    for c in text.chars() {
        if c.is_ascii_digit() || (c == '.' && !digits.is_empty()) {
            digits.push(c);
        } else {
            flush(&mut digits, &mut out);
            out.push(c);
        }
    }
    flush(&mut digits, &mut out);
    out
}

/// What a run left: the events it wrote (clocks and ids hidden), the queue folder, the markers.
fn left(home: &Path) -> Value {
    let events: Vec<Value> = std::fs::read_to_string(home.join("events.ndjson"))
        .unwrap_or_default()
        .lines()
        .map(|l| {
            let mut v: Value = serde_json::from_str(&transport_text(l)).unwrap();
            for key in ["ts", "run_id", "timestamp", "pid", "host", "otel"] {
                v.as_object_mut().unwrap().remove(key);
            }
            v
        })
        .collect();
    let mut files = serde_json::Map::new();
    let dir = home.join(".cache/boring-distill");
    let mut walk = vec![dir.clone()];
    while let Some(d) = walk.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk.push(p);
                continue;
            }
            let rel = p.strip_prefix(&dir).unwrap().to_str().unwrap().to_owned();
            // Python has no tick lock; the file the flock lives on stays after the tick, empty.
            if rel == "ingest-worker.lock" {
                continue;
            }
            let text = String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned();
            let shown = if rel.starts_with("queue/") {
                let mut item: Value = serde_json::from_str(&text).unwrap();
                item["enqueued_at"] = json!("N");
                item
            } else if p.extension().is_some_and(|e| e == "ts") {
                // A done marker's time is how far into the session the note goes (`upto`), or the
                // clock of the run: the first is compared, the second is hidden.
                let secs = std::fs::metadata(&p)
                    .unwrap()
                    .modified()
                    .unwrap()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                let shown = if secs > 1_000_000_000 {
                    "now".to_owned()
                } else {
                    secs.to_string()
                };
                json!({"body": mask_numbers(&text), "time": shown})
            } else {
                json!(mask_numbers(&text))
            };
            files.insert(rel, shown);
        }
    }
    json!({"events": events, "files": files})
}

/// The engine client words a refused connection its own way (urllib's `<urlopen error [Errno 61]
/// Connection refused>` against reqwest's `error sending request for url (…)`): the scenes compare
/// that a door that cannot be reached is said to be, and not the transport's phrasing of it.
fn transport_text(line: &str) -> String {
    const HEAD: &str = "drudge /health unreachable: ";
    let mut out = String::new();
    let mut rest = line;
    while let Some(at) = rest.find(HEAD) {
        out.push_str(&rest[..at]);
        out.push_str(HEAD);
        out.push_str("<transport>");
        let tail = &rest[at + HEAD.len()..];
        rest = &tail[tail.find('"').unwrap_or(tail.len())..];
    }
    out.push_str(rest);
    out
}

fn hide(text: &str, home: &Path) -> Vec<String> {
    let mut lines: Vec<String> = text
        .replace(home.to_str().unwrap(), "<HOME>")
        .lines()
        .map(transport_text)
        .collect();
    lines.sort();
    lines
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: Vec<String>,
    left: Value,
}

fn run_python(work: &Path, s: &Scene) -> Ran {
    let home = lay_out(work, s.name, "py", &s.files);
    run_python_in(&home, s)
}

fn run_python_in(home: &Path, s: &Scene) -> Ran {
    let home = home.to_path_buf();
    let mut cmd = Command::new(python_path());
    cmd.arg(repo_root().join("drudge/tests/fixtures/worker_parity/offer_probe.py"))
        .arg(repo_root())
        .arg(&home);
    for (k, v) in &s.env {
        cmd.arg(format!("{k}={v}"));
    }
    cmd.env_clear().env("PYTHONDONTWRITEBYTECODE", "1");
    for (k, v) in base_env(&home) {
        cmd.env(k, v);
    }
    let out = cmd.stdin(Stdio::null()).output().unwrap();
    Ran {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: hide(&String::from_utf8_lossy(&out.stderr), &home),
        left: left(&home),
    }
}

async fn run_rust(work: &Path, s: &Scene) -> Ran {
    let home = lay_out(work, s.name, "rs", &s.files);
    run_rust_in(&home, s).await
}

async fn run_rust_in(home: &Path, s: &Scene) -> Ran {
    let home = home.to_path_buf();
    let mut pairs = base_env(&home);
    pairs.extend(
        s.env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
    );
    if !s.env.iter().any(|(k, _)| *k == "PROBE_DRAIN") {
        pairs.push(("DRUDGE_TEST_NO_DRAIN".to_owned(), "1".to_owned()));
    }
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let env = Env::from_pairs(&refs);
    let mut out = Outcome::default();
    let only = s
        .env
        .iter()
        .any(|(k, v)| *k == "PROBE_ARGV" && v.contains("--drain-only"));
    let code = drudge::worker::tick(&env, only, &mut out).await;
    Ran {
        code,
        stdout: out.stdout.clone(),
        stderr: hide(&out.stderr, &home),
        left: left(&home),
    }
}

fn scenes() -> Vec<Scene> {
    let fresh = 9000.0;
    let mut out = vec![
        // The queue is topped up to one tick's worth (three), oldest first; the rest wait.
        scene(
            "oldest_first_up_to_room",
            vec![
                session("-a", "s4", fresh),
                session("-a", "s1", fresh + 400.0),
                session("-b", "s3", fresh + 100.0),
                session("-b", "s2", fresh + 200.0),
            ],
        ),
        // Two already queued: room for one.
        scene(
            "room_is_what_the_queue_leaves",
            vec![
                queued("q1", 1.0),
                queued("q2", 2.0),
                session("-a", "s1", fresh + 100.0),
                session("-a", "s2", fresh),
            ],
        ),
        // A full queue: nothing offered, and the idle event says why.
        scene(
            "a_full_queue_offers_nothing",
            vec![
                queued("q1", 1.0),
                queued("q2", 2.0),
                queued("q3", 3.0),
                session("-a", "s1", fresh),
            ],
        ),
        // Nothing eligible at all.
        scene(
            "no_sessions_at_all",
            vec![at(".claude/projects/-a/keep", b"x", 0.0)],
        ),
        // Every way of not being eligible, and one that is.
        scene(
            "who_is_not_eligible",
            vec![
                marker("done1.ts"),
                session("-a", "done1", fresh),
                marker("dead1.dead"),
                session("-a", "dead1", fresh),
                marker("pend1.pending"),
                session("-a", "pend1", fresh),
                marker("retry1.retry"),
                session("-a", "retry1", fresh),
                queued("queued1", 5.0),
                session("-a", "queued1", fresh),
                // a retry marker older than the TTL is a backoff that has run out: offered again
                at(
                    ".cache/boring-distill/stale1.retry",
                    b"1700000000.0\n1",
                    7200.0,
                ),
                session("-a", "stale1", fresh),
                session("-a", "too_new", 5.0),
                session("-a", "too_old", 40.0 * 24.0 * 3600.0),
                at(".claude/projects/-a/tiny.jsonl", b"{}\n", fresh),
                session("-a", "yes", fresh),
            ],
        ),
        // Too little text: done, once, never offered again.
        scene(
            "too_short_is_done",
            vec![at(
                ".claude/projects/-a/short.jsonl",
                &transcript(2, 20, "/nowhere/app", true),
                fresh,
            )],
        ),
        // No timestamp on any row: the slice has no end.
        scene(
            "no_timestamp_means_no_slice_end",
            vec![at(
                ".claude/projects/-a/open.jsonl",
                &transcript(2, 200, "/nowhere/app", false),
                fresh,
            )],
        ),
        // The host's hooks left the repo in the table: the worker uses it.
        scene(
            "the_repo_table_answers_for_the_cwd",
            vec![
                at(
                    ".cache/boring-distill/repo-1.json",
                    br#"{"cwd": "/nowhere", "origin": "work", "repo": "from-table"}"#,
                    0.0,
                ),
                session("-a", "s1", fresh),
            ],
        ),
        // A row of a codex session is not Claude text: nothing to read, so it is done as too short.
        scene(
            "a_folder_with_no_jsonl_one_down",
            vec![
                at(
                    ".claude/projects/top.jsonl",
                    &transcript(2, 200, "/n", true),
                    fresh,
                ),
                at(
                    ".claude/projects/-a/deep/s9.jsonl",
                    &transcript(2, 200, "/n", true),
                    fresh,
                ),
            ],
        ),
    ];
    let mut small = scene(
        "the_env_sets_the_size_floor_and_the_room",
        vec![
            at(
                ".claude/projects/-a/s1.jsonl",
                &transcript(2, 200, "/n", true),
                fresh,
            ),
            at(
                ".claude/projects/-a/s2.jsonl",
                &transcript(2, 200, "/n", true),
                fresh + 10.0,
            ),
            at(
                ".claude/projects/-a/s3.jsonl",
                &transcript(2, 200, "/n", true),
                fresh + 20.0,
            ),
        ],
    );
    small.env = vec![("BORING_QUEUE_PER_TICK", "2"), ("COLLECT_MIN_KB", "1")];
    out.push(small);
    out
}

pub async fn run_all() {
    let work = tempfile::tempdir().unwrap();
    let all = scenes();
    let mut failures = Vec::new();
    for s in &all {
        let py = run_python(work.path(), s);
        let rs = run_rust(work.path(), s).await;
        if py.code != 0 || py.code != rs.code || !py.stdout.is_empty() || !rs.stdout.is_empty() {
            failures.push(format!(
                "{}: exit {}/{} stdout {:?}/{:?} python said {:?}, rust said {:?}",
                s.name, py.code, rs.code, py.stdout, rs.stdout, py.stderr, rs.stderr
            ));
            continue;
        }
        if py.stderr != rs.stderr {
            failures.push(format!(
                "{}: stderr {:?} != {:?}",
                s.name, py.stderr, rs.stderr
            ));
        }
        if py.left != rs.left {
            failures.push(format!(
                "{}: left\n  python {}\n  rust   {}",
                s.name,
                serde_json::to_string_pretty(&py.left).unwrap(),
                serde_json::to_string_pretty(&rs.left).unwrap()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // The comparison is not between two empty answers: these are what Python itself did.
    let python_left =
        |name: &str| run_python(work.path(), all.iter().find(|s| s.name == name).unwrap()).left;
    let first = python_left("oldest_first_up_to_room");
    let files = first["files"].as_object().unwrap();
    for sid in ["s1", "s2", "s3"] {
        assert!(
            files.contains_key(&format!("queue/{sid}.json")),
            "{files:?}"
        );
    }
    assert!(!files.contains_key("queue/s4.json"), "{files:?}");
    let eligible = python_left("who_is_not_eligible");
    let files = eligible["files"].as_object().unwrap();
    assert!(files.contains_key("queue/yes.json"), "{files:?}");
    assert!(files.contains_key("queue/stale1.json"), "{files:?}");
    assert!(!files.contains_key("queue/too_new.json") && !files.contains_key("queue/tiny.json"));
    let short = python_left("too_short_is_done");
    assert!(short["files"].as_object().unwrap().contains_key("short.ts"));
    eprintln!("PASS {} offer scenes against ingest-worker.py", all.len());
}

/// A queued item for `agent`, enqueued at `at_secs`.
fn queued_for(sid: &str, agent: &str, at_secs: f64) -> Entry {
    let item = json!({"session_id": sid, "agent": agent, "origin": "personal", "repo": "r",
                      "text": "x", "enqueued_at": at_secs, "since": null, "until": null});
    at(
        &format!(".cache/boring-distill/queue/{sid}.json"),
        item.to_string().as_bytes(),
        0.0,
    )
}

/// A scene whose model, budget and sockets say what the arguments say, to both workers.
fn drained(
    name: &'static str,
    files: Vec<Entry>,
    script: &'static str,
    budget: &'static str,
    reachable: &'static str,
) -> Scene {
    let mut s = scene(name, files);
    // An empty script is "everything is distilled": say so, so no side asks the real model.
    let script = if script.is_empty() { "-=ok" } else { script };
    s.env = vec![
        ("PROBE_DRAIN", script),
        ("DRUDGE_TEST_DISTILL", script),
        ("PROBE_BUDGET", budget),
        ("DRUDGE_TEST_BUDGET", budget),
        ("PROBE_REACHABLE", reachable),
        ("DRUDGE_TEST_REACHABLE", reachable),
    ];
    s
}

fn drain_only(mut s: Scene) -> Scene {
    s.env.push(("PROBE_ARGV", "--drain-only"));
    s
}

fn drain_scenes() -> Vec<Scene> {
    let fresh = 9000.0;
    let three = || vec![queued("q1", 1.0), queued("q2", 2.0), queued("q3", 3.0)];
    let mut five = three();
    five.extend([queued("q4", 4.0), queued("q5", 5.0)]);
    let mut failing = vec![queued("q1", 1.0), queued("q2", 2.0)];
    failing.push(at(
        ".cache/boring-distill/q1.retry",
        b"1700000000.0\n2",
        7200.0,
    ));
    let mut dying = vec![queued("q1", 1.0)];
    dying.push(at(
        ".cache/boring-distill/q1.retry",
        b"1700000000.0\n4",
        7200.0,
    ));
    vec![
        drain_only(drained("drain_all_ok", three(), "", "within", "yes")),
        drain_only(drained(
            "drain_a_failure_marks_retry_and_stays",
            failing.clone(),
            "q1=failed:boom;q2=ok",
            "within",
            "yes",
        )),
        drain_only(drained(
            "drain_the_fifth_failure_is_dead_and_goes",
            dying,
            "q1=failed:still broken",
            "within",
            "yes",
        )),
        drain_only(drained(
            "drain_a_deferred_one_is_left_alone",
            three(),
            "q2=deferred:daily budget: $1.00 >= $1.00",
            "within",
            "yes",
        )),
        drain_only(drained(
            "drain_a_closed_budget_defers_them_all",
            three(),
            "",
            "daily budget: $1.20 >= $1.00",
            "yes",
        )),
        drain_only(drained(
            "drain_an_unmeasured_budget_defers_them_all",
            three(),
            "",
            "daily budget unmeasured: engine events unreadable",
            "yes",
        )),
        drain_only(drained(
            "drain_nothing_reachable_defers_them_all",
            vec![queued("q1", 1.0), queued_for("q2", "codex", 2.0)],
            "",
            "within",
            "door 127.0.0.1:7710 unreachable: [Errno 61] Connection refused",
        )),
        drain_only(drained(
            "drain_what_is_done_already_is_only_removed",
            vec![queued("q1", 1.0), marker("q1.ts")],
            "q1=failed:never asked",
            "within",
            "yes",
        )),
        drain_only(drained(
            "drain_takes_a_tick_worth_and_no_more",
            five,
            "",
            "within",
            "yes",
        )),
        drain_only(drained(
            "drain_with_nothing_queued_says_nothing",
            vec![session("-a", "waiting", fresh)],
            "",
            "closed for the day",
            "yes",
        )),
        // The sockets themselves, not a stand-in: a door nobody listens at (port 9, discard, is
        // closed on a developer's machine and a CI box alike; nothing is sent to it).
        {
            let mut s = drain_only(drained(
                "drain_a_door_nobody_listens_at",
                vec![queued("q1", 1.0)],
                "",
                "within",
                "yes",
            ));
            s.env.retain(|(k, _)| !k.ends_with("REACHABLE"));
            s.env.push(("PROBE_REACHABLE", "real"));
            s.env.push(("BORING_DOOR_URL", "http://127.0.0.1:9"));
            s
        },
        // The whole tick: offered this tick, distilled this tick, and no idle event.
        drained(
            "a_whole_tick_offers_then_drains",
            vec![
                session("-a", "s1", fresh + 20.0),
                session("-a", "s2", fresh + 10.0),
                queued("q0", 0.5),
            ],
            "s1=failed:model said no",
            "within",
            "yes",
        ),
    ]
}

pub async fn run_drain() {
    let work = tempfile::tempdir().unwrap();
    let all = drain_scenes();
    let mut failures = Vec::new();
    for s in &all {
        let py = run_python(work.path(), s);
        let rs = run_rust(work.path(), s).await;
        if py.code != 0 || py.code != rs.code || !py.stdout.is_empty() || !rs.stdout.is_empty() {
            failures.push(format!(
                "{}: exit {}/{} stdout {:?}/{:?} python said {:?}, rust said {:?}",
                s.name, py.code, rs.code, py.stdout, rs.stdout, py.stderr, rs.stderr
            ));
            continue;
        }
        if py.stderr != rs.stderr {
            failures.push(format!(
                "{}: stderr {:?} != {:?}",
                s.name, py.stderr, rs.stderr
            ));
        }
        if py.left != rs.left {
            failures.push(format!(
                "{}: left\n  python {}\n  rust   {}",
                s.name,
                serde_json::to_string_pretty(&py.left).unwrap(),
                serde_json::to_string_pretty(&rs.left).unwrap()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // Not two empty answers: what Python itself did.
    let ran =
        |name: &str| run_python(work.path(), all.iter().find(|s| s.name == name).unwrap()).left;
    let ok = ran("drain_all_ok");
    let files = ok["files"].as_object().unwrap();
    assert!(
        files.contains_key("q1.ts") && !files.contains_key("queue/q1.json"),
        "{files:?}"
    );
    let failed = ran("drain_a_failure_marks_retry_and_stays");
    let files = failed["files"].as_object().unwrap();
    assert!(
        files.contains_key("queue/q1.json") && files.contains_key("q2.ts"),
        "{files:?}"
    );
    let dead = ran("drain_the_fifth_failure_is_dead_and_goes");
    let files = dead["files"].as_object().unwrap();
    assert!(
        files.contains_key("q1.dead") && !files.contains_key("queue/q1.json"),
        "{files:?}"
    );
    let closed = ran("drain_a_closed_budget_defers_them_all");
    let files = closed["files"].as_object().unwrap();
    assert_eq!(files.len(), 3, "{files:?}");
    eprintln!("PASS {} drain scenes against ingest-worker.py", all.len());
}

/// What Python dies on, and what the worker does instead. The Python side is run too, so the
/// scene is a fault there and not just a thing Rust happens to do.
pub async fn run_faults() {
    let work = tempfile::tempdir().unwrap();
    let fresh = 9000.0;

    // A name in the folder whose file is gone by the time it is looked at: skipped, the rest go on.
    let mut gone = scene(
        "a_file_that_vanishes",
        vec![
            session("-a", "after", fresh),
            session("-a", "before", fresh + 50.0),
        ],
    );
    gone.files
        .push(at(".claude/projects/-a/ghost.jsonl", b"", 0.0));
    let (py, rs) = both(work.path(), &gone, |home| {
        let ghost = home.join(".claude/projects/-a/ghost.jsonl");
        std::fs::remove_file(&ghost).unwrap();
        std::os::unix::fs::symlink(home.join("nowhere.jsonl"), &ghost).unwrap();
    })
    .await;
    assert_ne!(py.code, 0, "{:?}", py.stderr);
    died_of(&py, "FileNotFoundError");
    assert_eq!(rs.code, 0, "{:?}", rs.stderr);
    let files = rs.left["files"].as_object().unwrap();
    assert!(files.contains_key("queue/before.json") && files.contains_key("queue/after.json"));
    assert!(
        rs.stderr.iter().any(|l| l.contains("vanished")),
        "{:?}",
        rs.stderr
    );

    // A session nobody may read: that one is retried, the ones behind it are queued, the tick ends 0.
    let mut locked = scene(
        "an_unreadable_session",
        vec![
            session("-a", "later", fresh),
            session("-a", "locked", fresh + 50.0),
        ],
    );
    locked
        .files
        .iter_mut()
        .find(|f| f.path.ends_with("locked.jsonl"))
        .unwrap()
        .mode = Some(0o000);
    let (py, rs) = both(work.path(), &locked, |_| {}).await;
    assert_ne!(py.code, 0, "{:?}", py.stderr);
    died_of(&py, "PermissionError");
    assert_eq!(rs.code, 0, "{:?}", rs.stderr);
    let files = rs.left["files"].as_object().unwrap();
    assert!(files.contains_key("locked.retry"), "{files:?}");
    assert!(files.contains_key("queue/later.json") && !files.contains_key("queue/locked.json"));
    let failed: Vec<&Value> = rs.left["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"] == "ingest_queue" && e["status"] == "failed")
        .collect();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0]["session_id"], "locked");
    // A fifth failure is a dead letter, said as one.
    let mut dying = scene(
        "an_unreadable_session_for_the_fifth_time",
        vec![session("-a", "locked", fresh)],
    );
    dying.files[0].mode = Some(0o000);
    let mut stale = at(".cache/boring-distill/locked.retry", b"1.0\n4", 0.0);
    stale.age = 7200.0;
    dying.files.push(stale);
    let (_, rs) = both(work.path(), &dying, |_| {}).await;
    let files = rs.left["files"].as_object().unwrap();
    assert!(files.contains_key("locked.dead"), "{files:?}");
    assert!(
        rs.left["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["status"] == "dead")
    );

    // A session cut inside a character at its very end, no longer being written to: only the
    // fragment goes. It is queued, counted as one unreadable line, and spends no try.
    let mut cut = transcript(2, 200, "/nowhere/app", true);
    let tail = &"나".as_bytes()[..2];
    cut.extend_from_slice(b"{\"a\": \"");
    cut.extend_from_slice(tail);
    let torn = scene(
        "a_session_cut_inside_a_character",
        vec![at(".claude/projects/-a/cut.jsonl", &cut, fresh)],
    );
    let (py, rs) = both(work.path(), &torn, |_| {}).await;
    assert_eq!(rs.code, 0, "{:?}", rs.stderr);
    let files = rs.left["files"].as_object().unwrap();
    assert!(
        files.contains_key("queue/cut.json")
            && !files.contains_key("cut.retry")
            && !files.contains_key("cut.ts"),
        "{files:?}"
    );
    assert!(
        rs.stderr
            .iter()
            .any(|l| l.contains("skipped 1 unreadable transcript line")),
        "{:?}",
        rs.stderr
    );
    // Python died of the half character, not of a missing module.
    died_of(&py, "UnicodeDecodeError");
    eprintln!("PASS 4 fault scenes: Python dies or loses the session, the worker does not");
}

/// Python's run ended in `error` and in nothing else: a missing module would also be a non-zero
/// exit, and then the scene would prove nothing about the worker.
fn died_of(py: &Ran, error: &str) {
    let said = py.stderr.join("\n");
    assert!(
        !said.contains("ModuleNotFoundError") && !said.contains("ImportError"),
        "python could not even start: {said}"
    );
    assert!(
        said.contains(error),
        "python did not die of {error}: {said}"
    );
}

async fn both(work: &Path, s: &Scene, prepare: impl Fn(&Path)) -> (Ran, Ran) {
    let py = {
        let home = lay_out(work, s.name, "py", &s.files);
        prepare(&home);
        run_python_in(&home, s)
    };
    let rs = {
        let home = lay_out(work, s.name, "rs", &s.files);
        prepare(&home);
        run_rust_in(&home, s).await
    };
    (py, rs)
}
