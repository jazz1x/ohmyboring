//! Made-up Codex transcripts, rows and payloads of every JSON type, run through the Python hook and
//! `drudge hook codex-distill` side by side. A seed gives the same transcripts every time;
//! `FUZZ_N` (default 60) says how many, `FUZZ_SEED` where to start.
//!
//! The scenes are what `codex_hook.rs` cannot enumerate by hand: a payload that is a string on a
//! row that never reads it, a `null` row, `text_elements` that is a number, a part whose text is a
//! list. Every difference between the two is a failure.

use super::{Prog, file, scene};
use serde_json::{Value, json};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn words(rng: &mut Rng, n: usize) -> String {
    let base = [
        "고쳐",
        "테스트",
        "함수",
        "alpha",
        "beta",
        "수정",
        "확인",
        "run",
    ];
    (0..n)
        .map(|_| *rng.pick(&base))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A JSON value of any type.
fn any_value(rng: &mut Rng, depth: usize) -> Value {
    match rng.below(if depth > 1 { 8 } else { 10 }) {
        0 => Value::Null,
        1 => json!(true),
        2 => json!(false),
        3 => json!(0),
        4 => json!(i64::try_from(rng.below(100)).unwrap_or(0) - 50),
        5 => json!(1.5),
        6 => json!(""),
        7 => json!(words(rng, 3)),
        8 => json!([]),
        _ => {
            if rng.below(2) == 0 {
                json!([any_value(rng, depth + 1), any_value(rng, depth + 1)])
            } else {
                json!({"a": any_value(rng, depth + 1)})
            }
        }
    }
}

fn long_text(rng: &mut Rng) -> String {
    let n = *rng.pick(&[5, 40, 120]);
    words(rng, n)
}

fn content(rng: &mut Rng, role: &str) -> Value {
    let kind = if role == "user" {
        "input_text"
    } else {
        "output_text"
    };
    match rng.below(7) {
        0 => json!(long_text(rng)),
        1 => any_value(rng, 0),
        2 => json!([{"type": kind, "text": long_text(rng)}]),
        3 => json!([{"type": kind, "text": long_text(rng)}, {"type": "other", "text": "x"}]),
        4 => json!([{"type": kind, "text": any_value(rng, 1)}]),
        5 => json!([any_value(rng, 1), {"type": kind}]),
        _ => {
            json!([{"type": kind, "text": long_text(rng)}, {"type": kind, "text": long_text(rng)}])
        }
    }
}

/// `wild` transcripts may carry a payload of any JSON type on a row the hook reads (the crash
/// case); the others only on rows it never reads, so most transcripts get as far as the queue.
fn payload(rng: &mut Rng, row_type: &str, wild: bool) -> Value {
    let read_row = matches!(row_type, "response_item" | "event_msg");
    match rng.below(4) {
        // Any type at all.
        0 if wild || !read_row => any_value(rng, 0),
        // An object of the right shape for the row.
        1 | 2 => match row_type {
            "response_item" => {
                let role = *rng.pick(&["user", "assistant", "system", ""]);
                match rng.below(4) {
                    0 => {
                        json!({"type": "function_call", "name": *rng.pick(&["shell", "", "apply_patch"]),
                                "arguments": *rng.pick(&[json!("{\"cmd\": \"ls\"}"), json!({"cmd": "ls"}), json!(null), json!(5), json!("not json")])})
                    }
                    1 => json!({"type": "message", "role": role}),
                    _ => json!({"type": "message", "role": role, "content": content(rng, role)}),
                }
            }
            "event_msg" => match rng.below(5) {
                0 => json!({"type": "user_message", "text_elements": any_value(rng, 0)}),
                1 => {
                    json!({"type": "user_message", "text_elements": [{"type": "text", "text": long_text(rng)}, any_value(rng, 1)]})
                }
                2 => json!({"type": "agent_message", "last_agent_message": any_value(rng, 0)}),
                3 => {
                    json!({"type": "agent_message", "message": any_value(rng, 0), "last_agent_message": ""})
                }
                _ => json!({"type": "agent_message", "last_agent_message": long_text(rng)}),
            },
            _ => json!({"cwd": "$CWD", "x": any_value(rng, 1)}),
        },
        _ => json!({}),
    }
}

fn row(rng: &mut Rng, wild: bool) -> String {
    match rng.below(20) {
        0 => "{not json".to_owned(),
        5 => String::new(),
        1..=4 if !wild => json!({"type": "world_state", "payload": any_value(rng, 0)}).to_string(),
        1 => "null".to_owned(),
        2 => "[1, 2]".to_owned(),
        3 => "\"text\"".to_owned(),
        4 => "42".to_owned(),
        _ => {
            let row_type = *rng.pick(&[
                "response_item",
                "response_item",
                "event_msg",
                "event_msg",
                "session_meta",
                "world_state",
                "turn_context",
            ]);
            let mut obj = json!({"type": row_type, "timestamp": "2026-12-01T10:00:00Z"});
            if rng.below(12) != 0 {
                obj["payload"] = payload(rng, row_type, wild);
            }
            if rng.below(15) == 0 {
                obj["type"] = any_value(rng, 1);
            }
            obj.to_string()
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fuzzed_codex_transcripts_answer_like_the_python_hook() {
    let n: u64 = std::env::var("FUZZ_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let seed: u64 = std::env::var("FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let mut scenes = Vec::new();
    for i in 0..n {
        let mut rng = Rng((seed + i).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let count = 3 + rng.below(12);
        let wild = rng.below(4) == 0;
        let mut rows: Vec<String> = (0..count).map(|_| row(&mut rng, wild)).collect();
        // Most transcripts carry a real turn, so a crash is not the only way they end.
        if rng.below(4) != 0 {
            rows.push(super::codex_hook::turn(
                "user",
                &long_text(&mut rng),
                "2026-12-01T10:00:00Z",
            ));
            rows.push(super::codex_hook::turn(
                "assistant",
                &long_text(&mut rng),
                "2026-12-01T10:00:30Z",
            ));
        }
        let extra = if rng.below(2) == 0 {
            json!({"raw_bytes": 30000, "min_raw_bytes_for_retry": 20480})
        } else {
            json!({})
        };
        let name: &'static str = Box::leak(format!("fuzz_{}", seed + i).into_boxed_str());
        scenes.push(
            scene(name, Prog::CodexHook)
                .stdin(&super::codex_hook::payload("s1", "SessionEnd", &extra))
                .file(file("t.jsonl", &(rows.join("\n") + "\n"))),
        );
    }
    let (engine, door, dead) = super::fake_engine().await;
    let work = tempfile::tempdir().unwrap();
    let (mut equal, mut crashed_alike, mut failures) = (0, 0, Vec::new());
    for scene in scenes {
        let (py, mut rs) = super::both(&scene, &engine, &door, &dead, work.path()).await;
        let diffs = super::compare(&py, &rs);
        if diffs.is_empty() {
            equal += 1;
            continue;
        }
        // The one difference that is on purpose: a transcript the hook cannot read ends both runs
        // with exit 1, and Rust also leaves a retry marker so the session steps aside (Python
        // leaves none and is taken first again on every run).
        if py.code == 1
            && rs.code == 1
            && !py.files.contains_key("codex-s1.retry")
            && rs.files.remove("codex-s1.retry").is_some()
            && super::compare(&py, &rs).is_empty()
        {
            crashed_alike += 1;
            continue;
        }
        failures.push(format!("FAIL {}\n{}", scene.name, diffs.join("\n")));
    }
    println!(
        "FUZZ seed={seed} n={n}: {equal} equal, {crashed_alike} crashed alike (Rust adds a retry marker), {} different",
        failures.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
