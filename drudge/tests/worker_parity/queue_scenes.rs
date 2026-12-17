//! `distill_queue.drain` and `repo_table.read_nearest`: the same queue folder and the same table,
//! read by the Python helpers and by the Rust ones.

use super::{File, Said, file, finish, make_home, number, python_probe, raw, rust_env};
use drudge::hook::{Outcome, repo_table};
use drudge::worker::queue_files;
use serde_json::{Value, json};

fn item(sid: &str, at: f64, text: &str) -> String {
    json!({"session_id": sid, "agent": "claude-code", "origin": "personal", "repo": "r",
           "text": text, "enqueued_at": at, "since": null, "until": 5.5})
    .to_string()
}

fn queue(name: &str, body: &str) -> File {
    file(&format!(".cache/boring-distill/queue/{name}"), body)
}

struct Scene {
    name: &'static str,
    files: Vec<File>,
    limit: Option<usize>,
}

fn drain_scenes() -> Vec<Scene> {
    vec![
        Scene {
            name: "oldest_first",
            files: vec![
                queue("b.json", &item("b", 2.0, "second")),
                queue("a.json", &item("a", 3.0, "third")),
                queue("c.json", &item("c", 1.0, "first")),
            ],
            limit: None,
        },
        Scene {
            name: "limit_cuts_the_newest",
            files: vec![
                queue("a.json", &item("a", 3.0, "x")),
                queue("b.json", &item("b", 2.0, "x")),
                queue("c.json", &item("c", 1.0, "x")),
            ],
            limit: Some(2),
        },
        Scene {
            name: "unreadable_files_are_set_aside",
            files: vec![
                queue("good.json", &item("good", 1.0, "ok")),
                queue("torn.json", "{\"session_id\": \"t\", \"agent\""),
                queue("list.json", "[1, 2]"),
                queue(
                    "missing.json",
                    r#"{"session_id": "m", "agent": "a", "origin": "o", "repo": "r"}"#,
                ),
                queue(
                    "extra.json",
                    r#"{"session_id": "x", "agent": "a", "origin": "o", "repo": "r", "text": "t", "surprise": 1}"#,
                ),
                queue("empty.json", ""),
                raw(
                    ".cache/boring-distill/queue/latin.json",
                    &[0xff, 0xfe, b'{', b'}'],
                ),
                file(".cache/boring-distill/queue/dir.json/inner", "x"),
                queue("ignored.tmp", "not a queue file"),
                queue("old.json.bad", "set aside before"),
            ],
            limit: None,
        },
        Scene {
            name: "no_queue_folder",
            files: vec![file(".cache/boring-distill/s.ts", "1.0")],
            limit: None,
        },
        Scene {
            name: "since_as_int_and_a_missing_clock",
            files: vec![queue(
                "s.json",
                r#"{"session_id": "s", "agent": "a", "origin": "o", "repo": "r", "text": "t", "since": 7, "enqueued_at": 4}"#,
            )],
            limit: None,
        },
    ]
}

/// What each side answered, with ints read as floats.
fn items_of(answer: &Value) -> Value {
    Value::Array(
        answer
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let row = row.as_array().unwrap();
                Value::Array(
                    row.iter()
                        .map(|v| if v.is_number() { number(v) } else { v.clone() })
                        .collect(),
                )
            })
            .collect(),
    )
}

fn rust_drain(home: &std::path::Path, limit: Option<usize>) -> Said {
    let mut out = Outcome::default();
    let items = queue_files::drain(&rust_env(home), limit, &mut out).unwrap();
    let answer = Value::Array(
        items
            .iter()
            .map(|i| {
                json!([
                    i.session_id,
                    i.enqueued_at,
                    i.text,
                    i.since.map(|s| s.secs),
                    i.until
                ])
            })
            .collect(),
    );
    finish(home, answer, &out)
}

/// Table entries as (cwd, origin, repo), and the cwds to ask about.
type Entries = Vec<(&'static str, &'static str, &'static str)>;

fn nearest_scene() -> (Vec<File>, Entries, Vec<&'static str>) {
    // (cwd the table has, origin, repo)
    let entries = vec![
        ("/w/app", "company", "app"),
        ("/w/app/.claude/worktrees", "personal", "deeper"),
        ("/w/other/", "company", "slashed"),
        ("/w/exact", "personal", "exact"),
    ];
    let queries = vec![
        "/w/app",
        "/w/app/sub/dir",
        "/w/app/.claude/worktrees/agent-1",
        "/w/appendix",
        "/w/other/x",
        "/w/exact/child",
        "/w/exact",
        "/nowhere",
        "",
    ];
    let junk = vec![
        file(
            ".cache/boring-distill/repo-aaaaaaaaaaaaaaaaaaaaaaaa.json",
            "not json",
        ),
        file(
            ".cache/boring-distill/repo-bbbbbbbbbbbbbbbbbbbbbbbb.json",
            r#"{"cwd": "/w/app"}"#,
        ),
        file(
            ".cache/boring-distill/repo-notmine.txt",
            r#"{"cwd": "/w", "origin": "x", "repo": "y"}"#,
        ),
    ];
    (junk, entries, queries)
}

pub fn run_all() {
    let work = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    for scene in drain_scenes() {
        let py_home = make_home(work.path(), scene.name, "py", &scene.files);
        let rs_home = make_home(work.path(), scene.name, "rs", &scene.files);
        let limit = scene
            .limit
            .map_or_else(|| "-".to_owned(), |n| n.to_string());
        let mut py = python_probe(&py_home, "drain", &[limit]);
        let mut rs = rust_drain(&rs_home, scene.limit);
        py.answer = items_of(&py.answer);
        rs.answer = items_of(&rs.answer);
        // Python sets files aside in the order the folder lists them, which is the disk's; the
        // lines are the same set.
        py.stderr.sort();
        rs.stderr.sort();
        if py != rs {
            failures.push(format!("drain {}\n  py: {py:?}\n  rs: {rs:?}", scene.name));
        }
    }
    let (junk, entries, queries) = nearest_scene();
    let py_home = make_home(work.path(), "nearest", "py", &junk);
    let rs_home = make_home(work.path(), "nearest", "rs", &junk);
    for home in [&py_home, &rs_home] {
        for (cwd, origin, repo) in &entries {
            // Written by the same Rust writer on both sides: the table's format is not what this checks.
            repo_table::write(&rust_env(home), cwd, origin, repo).unwrap();
        }
    }
    let args: Vec<String> = queries.iter().map(|q| (*q).to_owned()).collect();
    let py = python_probe(&py_home, "nearest", &args);
    let env = rust_env(&rs_home);
    let rs_answer: Vec<Value> = queries
        .iter()
        .map(|q| repo_table::read_nearest(&env, q).map_or(Value::Null, |(o, r)| json!([o, r])))
        .collect();
    if py.answer != Value::Array(rs_answer.clone()) {
        failures.push(format!(
            "nearest\n  py: {}\n  rs: {}",
            py.answer,
            Value::Array(rs_answer)
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!(
        "PASS {} drain scenes and one table of {} lookups",
        drain_scenes().len(),
        queries.len()
    );
}
