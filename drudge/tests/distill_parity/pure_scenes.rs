//! The pure parts of distillation — prompts, chunks, the resolution verdict, note preparation, the
//! polish judge — over one list of cases, run through the real Python and through this crate.
//!
//! The cases are grouped; the test prints how many of each group are equal. They cover
//! `test_prompts` (language × resolution), `test_chunks`, `test_resolution`, `test_polish` and the
//! note and verify steps `test_run` drives, plus the Python regex behaviour the port had to spell out:
//! Unicode `\w` and `\b` (marks and joiners are not word characters), the lookbehind of the inline
//! heading, `\s` including the file separators, ignore-case folding, and code-point lengths.

use super::{Command, Stdio, fixtures, head_forms, python, python_ready, root};
use drudge::distill::chunks;
use drudge::distill::note::{Note, prepare_note};
use drudge::distill::polish::{self, KeptKind, PolishResult};
use drudge::distill::prompts;
use drudge::distill::readability;
use drudge::distill::resolution::{self, Report};
use drudge::distill::verify;
use drudge::hook::pyfmt::dumps;
use drudge::hook::{Crash, Outcome};
use serde_json::{Value, json};

const LANGS: [&str; 4] = ["ko", "ja", "en", "auto"];
const RESOLUTIONS: [&str; 6] = [
    "compact",
    "standard",
    "evidence",
    "forensic",
    "typo",
    " Evidence ",
];

fn case(op: &str, fields: &Value) -> Value {
    let mut c = fields.clone();
    c["op"] = json!(op);
    c
}

// ───────────────────────── the cases ─────────────────────────

pub type Group = (&'static str, Vec<Value>);

pub fn groups() -> Vec<Group> {
    vec![
        (
            "prompts: draft (language x resolution x input)",
            draft_prompts(),
        ),
        (
            "prompts: repair, polish, contract, correction",
            other_prompts(),
        ),
        ("chunks: split, pick, merge, as_prose", chunk_cases()),
        ("resolution: evidence tokens", token_cases()),
        ("resolution: verdict, storage check", verdict_cases()),
        ("note: prepare", prepare_cases()),
        (
            "note: required claims and evidence, verified",
            verified_cases(),
        ),
        ("polish: facts, judge, readability", polish_cases()),
        (
            "resolution: BORING_SECTION_MIN_CONTENT_CHARS (1, 3, 20, 0, -5)",
            section_min_cases(),
        ),
        (
            "headings: the verifier's 47 forms and 6 samples, judged",
            heading_cases(),
        ),
    ]
}

/// A section needs `section_min` characters of prose under its heading to count. Bodies whose
/// sections carry 0, 1, 2, 3, 19, 20 and 21 characters, at the limits the environment can name.
fn section_min_cases() -> Vec<Value> {
    let transcript = "PR #159 had 8 CI checks passing and eval-gate took 2m10s.";
    let under = |n: usize| "x".repeat(n);
    let mut cases = Vec::new();
    for len in [0, 1, 2, 3, 19, 20, 21] {
        let body = format!(
            "## Problem\n{0}\n## Decision\n{0}\n## Result\n{0}\n## Next\n{0}",
            under(len)
        );
        let mut note = rich();
        note["body"] = json!(body);
        for section_min in [1, 3, 20, 0, -5] {
            for resolution in ["compact", "standard", "evidence"] {
                cases.push(case(
                    "verify",
                    &json!({"note": note, "transcript": transcript, "resolution": resolution, "section_min": section_min}),
                ));
                cases.push(case(
                    "verified",
                    &json!({"parsed": note, "transcript": transcript, "resolution": resolution,
                            "repo": "omb", "section_min": section_min}),
                ));
            }
        }
    }
    // prose spread over lines, and blank lines that count for nothing
    for body in [
        "## Result\n  \n\nab\n## Decision\nabc",
        "## Result\nab\ncd\n## Decision\n\n  x  \n",
        "## 결과\n끝\n## 결정\n세 글자",
    ] {
        for section_min in [1, 3, 5, 20] {
            let mut note = rich();
            note["body"] = json!(body);
            cases.push(case(
                "verify",
                &json!({"note": note, "transcript": transcript, "resolution": "standard", "section_min": section_min}),
            ));
        }
    }
    cases
}

/// What the verifier's 47 title-only forms and its other samples do on each path's judgement, as
/// Python decides it: the single draft and its repair (`verified`, which holds the storage check),
/// the preparation every path starts with, and the chunk path (`_as_prose`, `merge`).
fn heading_cases() -> Vec<Value> {
    let transcript = "PR #159 had 8 CI checks passing and eval-gate took 2m10s.";
    let parsed = |body: &str| {
        let mut note = rich();
        note["title"] = json!("수집 PR #159");
        note["body"] = json!(body);
        note
    };
    let mut bodies: Vec<(String, String)> = Vec::new();
    for level in ["compact", "evidence"] {
        for (name, body) in head_forms::forms(level) {
            bodies.push((format!("{name}/{level}"), body));
        }
    }
    for (name, body) in head_forms::REAL {
        bodies.push((name.to_owned(), body.to_owned()));
    }
    let mut cases = Vec::new();
    for (_, body) in &bodies {
        let note = parsed(body);
        for resolution in ["compact", "evidence"] {
            cases.push(case(
                "verified",
                &json!({"parsed": note, "transcript": transcript, "resolution": resolution, "repo": "omb"}),
            ));
        }
        cases.push(case("prepare", &json!({"parsed": note})));
        cases.push(case("as_prose", &json!({"body": body})));
        cases.push(case("survives", &json!({"body": body})));
        cases.push(case(
            "merge",
            &json!({"total": 3, "parts": [[0, note], [2, parsed(body)]]}),
        ));
    }
    cases
}

const INPUTS: [(&str, &str, &str); 4] = [
    (
        "[user] hello world\n[assistant] done",
        "personal",
        "org/repo",
    ),
    (
        "[user] PR #159 에서 8 checks 통과\n[assistant] 2m10s 걸림 — 日本語",
        "company",
        "",
    ),
    ("", "", "omb"),
    (
        "tricky {braces} and \\n and 'quotes' \"too\"",
        "o'rigin",
        "re\"po",
    ),
];

fn draft_prompts() -> Vec<Value> {
    let mut cases = Vec::new();
    for lang in LANGS {
        for resolution in RESOLUTIONS {
            for (text, origin, repo) in INPUTS {
                cases.push(case(
                    "draft",
                    &json!({"text": text, "origin": origin, "repo": repo, "lang": lang, "resolution": resolution}),
                ));
            }
        }
    }
    cases
}

fn shallow() -> Value {
    json!({"title": "작업 정리", "body": "## Result\nEverything was checked.", "tags": ["omb"],
           "tools": ["git"], "concepts": ["ingest"],
           "claims": [{"subject": "work", "predicate": "status", "value": "done", "kind": "fact", "confidence": "certain"}]})
}

fn other_prompts() -> Vec<Value> {
    let mut cases = vec![case("correction", &json!({}))];
    for lang in LANGS {
        for resolution in RESOLUTIONS {
            cases.push(case(
                "contract",
                &json!({"lang": lang, "resolution": resolution}),
            ));
            cases.push(case(
                "repair",
                &json!({"parsed": shallow(), "transcript": "PR #159 took 2m10s", "text": "PR #159 took 2m10s",
                        "origin": "personal", "repo": "oh-my-boring", "lang": lang, "resolution": resolution}),
            ));
        }
        for retry in [Value::Null, json!("rewrite lost 2 fact(s): `a`, wiki-2476")] {
            for body in [
                "2026-09-29 조사. 문(:7710) 을 재기동 — wiki-2278, `make door-up` 실행\n",
                "",
            ] {
                cases.push(case(
                    "polish_prompt",
                    &json!({"body": body, "lang": lang, "retry_reason": retry}),
                ));
            }
        }
    }
    cases
}

fn chunk_cases() -> Vec<Value> {
    let two_turns = "[user] one\n[assistant] two\nmore\n[tool] three three three\n";
    let texts = [
        "",
        "no turn markers at all, just text that is fairly long, fairly long, fairly long",
        two_turns,
        "head line\n[user] after a head\n[assistant] x",
        "[user] 한글 턴입니다 한글 턴입니다\n[assistant] 日本語のターン\n",
        "a [user] mid-line is not a turn start\n[user] but this is\n",
        "[user] crlf\r\n[assistant] next\r\n",
        "[user] one very long line without any break at all in this turn for the cut by characters",
        "[user] ab\n\n\n[assistant] cd\n",
        "[usr] close but no\n[user]no space\n[user] ok\n",
    ];
    let mut cases = Vec::new();
    for text in texts {
        for limit in [1usize, 2, 7, 16, 25, 60, 10_000] {
            cases.push(case("split", &json!({"text": text, "limit": limit})));
        }
    }
    for (total, cap) in [
        (0, 3),
        (1, 1),
        (3, 5),
        (5, 5),
        (6, 5),
        (10, 4),
        (9, 1),
        (16, 16),
        (100, 16),
        (17, 2),
    ] {
        cases.push(case("pick", &json!({"total": total, "cap": cap})));
    }
    let n = |title: &str, body: &str, claims: &Value, tags: &Value| json!({"title": title, "body": body, "tags": tags, "tools": ["git", "bun"], "concepts": ["c"], "claims": claims});
    let claim = |s: &str, p: &str, v: &str| json!({"subject": s, "predicate": p, "value": v, "kind": "fact", "confidence": "likely"});
    cases.push(case(
        "merge",
        &json!({"total": 3, "parts": [
            [0, n("첫째", "본문 하나", &json!([claim("a", "p", "v1"), claim("b", "q", "w")]), &json!(["x", "y"]))],
            [2, n("둘째", "본문 둘", &json!([claim("a", "p", "v2")]), &json!(["y", "z"]))],
        ]}),
    ));
    cases.push(case(
        "merge",
        &json!({"total": 2, "parts": [[1, n("t", "## 결과 모두 통과", &json!([claim("a", "p", "v")]), &json!([]))]]}),
    ));
    cases.push(case(
        "merge",
        &json!({"total": 9, "parts": [
            [0, n("t", "one", &json!([claim("a", "p", "v")]), &json!(["1", "2", "3", "4"]))],
            [4, n("u", "two ## inline", &json!([claim("a", "p", "v")]), &json!(["5", "6", "7", "8"]))],
        ]}),
    ));
    for body in [
        "## 결과 모두 통과",
        "text ## heading ### other",
        "# #tag and #hash",
        "한## x",
        "## a\n## b",
        "##",
        "## e\u{301}## y",
        "## a\u{200d}## y",
        "## ＿## y",
        "## １２## y",
        "## ｘ ## y",
        "ordinary body that survives\n\n## and a heading with text",
        "## one\t## two\t###### six ####### seven",
        "## a\u{1f}## b",
    ] {
        cases.push(case("as_prose", &json!({"body": body})));
    }
    cases
}

fn token_cases() -> Vec<Value> {
    let texts = [
        "",
        "PR #159 took 2m10s",
        "PR159 and pr  # 7 and Pr#12",
        "see #42 and (#43) and a#44 and 한#45",
        "FEDEV-97 and abc-12 and AB-1",
        "run make test, cargo clippy, python3 x.py, python x, pre-commit, git, gh, docker, ollama",
        "path drudge/src/lib.rs and a/b and ./x/y.z and https://example.com/a/b",
        "model qwen3:14b and gemma4:12b and a:1 and x:9.5",
        "took 15m, 2h, 1h30m, 2m10s, 45s, 3d, 12ms, 99%, 12kb, 5MB, 7gb, 3개, 4건, 5회, 6초, 7분, 8시간",
        "1.5 and 3.14s and 1,000 and 007 and 12345678901234567890",
        "PR #159 와 PR #159 와 pr#159",
        "한글PR #3 뒤 12",
        "\u{ff11}\u{ff12} fullwidth and \u{661}\u{662}\u{663} arabic and 1\u{661}",
        "k\u{212a}elvin K\u{212a}B 5\u{212a}b \u{17f} long s 5 GB",
        "PR #12\u{301} and PR #13\u{200d}x and 14\u{301}",
        "x\u{301}PR #5 and e\u{301}git and word\u{200d}make",
        "caf\u{e9}-12 and na\u{ef}ve/path/x",
        "ABC-1\u{5f}x and ABC-2_ and _git_ and _make",
        "İstanbul İ-12 and TEST-5",
        "make\u{3000}test and PR\u{1f}#9 and PR\u{a0}#10 and PR\u{85}#11",
        "a--b and --flag and a-b/c-d and a//b and /a/b and a/",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAA-1 and AAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "한 PR#1 한 #2 한",
        "1 22 333 4444 and v1.2.3 and 1.2.3.4 and 2026-12-17 and 10:30",
    ];
    texts
        .iter()
        .map(|t| case("tokens", &json!({"text": t})))
        .collect()
}

fn rich() -> Value {
    json!({
        "title": "omb ingest truth witness PR #159",
        "body": "## Problem\nHermes ingestion could claim success without a witness.\n## As-Is\nThe old state marked done.\n## To-Be\nRetry stays visible.\n## Decision\nUse retry backoff.\n## Evidence\nPR #159 had 8 CI checks passing and eval-gate took 2m10s.\n## Result\nThe PR reached CLEAN state.\n## Next\nAdd a verifier.",
        "claims": [
            {"subject": "ingest", "predicate": "completion-state", "value": "retry-visible", "kind": "decision", "confidence": "certain"},
            {"subject": "ci", "predicate": "passed-checks", "value": "8", "kind": "fact", "confidence": "certain"},
            {"subject": "eval-gate", "predicate": "duration", "value": "2m10s", "kind": "fact", "confidence": "certain"},
            {"subject": "resolution-gate", "predicate": "next-step", "value": "add verifier", "kind": "next", "confidence": "certain"},
        ],
    })
}

fn verdict_cases() -> Vec<Value> {
    let transcript = "PR #159 had 8 CI checks passing and eval-gate took 2m10s.";
    let mut cases = Vec::new();
    for resolution in RESOLUTIONS {
        for note in [
            rich(),
            shallow(),
            json!({}),
            json!({"title": "  ", "body": "  ", "claims": "x"}),
        ] {
            for t in [transcript, "", "no evidence words here"] {
                cases.push(case(
                    "verify",
                    &json!({"note": note, "transcript": t, "resolution": resolution}),
                ));
            }
        }
        for t in ["", "plain words only", transcript] {
            cases.push(case(
                "unreachable",
                &json!({"transcript": t, "resolution": resolution}),
            ));
        }
    }
    cases.push(case(
        "verify",
        &json!({"note": null, "transcript": transcript, "resolution": "evidence"}),
    ));
    cases.push(case("verify", &json!({"note": {"title": 5, "body": ["a"], "claims": [1, null, "s", {"kind": 7, "subject": 1, "predicate": [2], "value": {"a": 1}}]},
                                       "transcript": transcript, "resolution": "forensic"})));
    cases.push(case("verify", &json!({"note": {"title": "t", "body": "## Decision\n\n## Result\ntext\n##\n## Next\nmore",
                                      "claims": [{"subject": "s", "predicate": "p", "value": "v", "kind": " DECISION "},
                                                 {"subject": "s", "predicate": "p", "value": "v", "kind": "weird"}]},
                                       "transcript": "", "resolution": "standard"})));
    let heading_notes = [
        "## 배경\n내용\n## 결정\n선택했다\n## 결과\n끝",
        "### Context\nx\n#### Decision\ny\n##### Result\nz",
        "   ## Problem\ntext\n    ## Decision\nno (4 spaces)\n## Result\nr",
        "##Problem\nno space\n## Decision\n\n\n## Result\nok",
        "\u{1f}## Problem\nx\n## Decision\ny\n## Result\nz",
        "## Problem\r\ntext\r\n## Result\r\nok",
        "# Background\nb\n# Result\nr\n# Next steps\nn",
    ];
    for body in heading_notes {
        for resolution in ["compact", "standard", "evidence"] {
            cases.push(case("verify", &json!({"note": {"title": "t", "body": body, "claims": []}, "transcript": "", "resolution": resolution})));
        }
    }
    for body in [
        "",
        "plain",
        "## 결과 모두 통과",
        "text\n## trailing\n\n\n",
        "## a\n## b\n   \n",
        "\\## escaped hash\n## b",
        "a\\nb",
        "\\n\\n## x",
        "back\\slash at end\\",
        "\u{1f}## odd space\n",
        "##\n",
        "# one\n\n## two\n  \n###### six",
        "####### seven hashes",
        "x\n\\`##\\` y\n## z",
    ] {
        cases.push(case("survives", &json!({"body": body})));
    }
    cases
}

fn prepare_cases() -> Vec<Value> {
    let claim = |s: Value, p: Value, v: Value, k: Value| json!({"subject": s, "predicate": p, "value": v, "kind": k, "confidence": "certain"});
    let parsed = [
        json!({"title": " 제목 ", "body": " 본문 ", "tags": [" a ", "", 5, "b"], "tools": ["x"], "concepts": [], "claims": []}),
        json!({"title": "t", "body": "a\\nb\\tc\\\\n"}),
        json!({"title": "t", "body": "text\ntags: [a]\ntools: [b]\n\nconcepts: [c]\n"}),
        json!({"title": "t", "body": "text\n\n  tags: x\nmiddle\ntools: y"}),
        json!({"title": "t", "body": "tags: only"}),
        json!({"title": "t", "body": "line\u{2028}tags: x\u{85}tools: y\u{b}"}),
        json!({"title": "", "body": "b"}),
        json!({"title": "t", "body": ""}),
        json!({"title": "t"}),
        json!({"body": "b"}),
        json!({"title": null, "body": "b"}),
        json!({"title": "t", "body": 5}),
        json!({"title": ["t"], "body": "b"}),
        json!({"title": "t", "body": "b", "tags": "abc", "tools": {"k": 1, "j": 2}, "concepts": null}),
        json!({"title": "t", "body": "b", "tags": 5}),
        json!({"title": "t", "body": "b", "tags": ["1", "2", "3", "4", "5", "6", "7", "8"], "tools": ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"]}),
        json!({"title": "t", "body": "b", "claims": [claim(json!("s"), json!("p"), json!("v"), json!("fact"))]}),
        json!({"title": "t", "body": "b", "claims": [
            claim(json!(" s "), json!("decided"), json!("x"), json!("fact")),
            claim(json!("s"), json!("p"), json!("남은 일"), json!("FACT")),
            claim(json!("s"), json!("리스크"), json!("v"), json!(null)),
            claim(json!("s"), json!("p"), json!("blocker here"), json!("goal")),
            claim(json!("s"), json!("p"), json!("v"), json!("nonsense")),
            claim(json!(5), json!([1, "a"]), json!({"a": null}), json!(true)),
            claim(json!("s"), json!("p"), json!(""), json!("fact")),
            claim(json!(0), json!("p"), json!("v"), json!("fact")),
            "not a dict",
            {"subject": "s", "predicate": "p", "value": "v"},
            {"subject": "s", "predicate": "p", "value": "v", "kind": "risk", "confidence": null},
            {"subject": "s", "predicate": "p", "value": "v", "kind": "risk", "confidence": "  "},
            {"subject": "s", "predicate": "p", "value": "v", "kind": "risk", "confidence": 3},
        ]}),
        json!({"title": "t", "body": "b", "claims": "abc"}),
        json!({"title": "t", "body": "b", "claims": null}),
        json!({"title": "t", "body": "b", "claims": 7}),
        json!({"title": "t", "body": "## 결과 모두 통과"}),
        json!({"title": "t", "body": "\u{a0} padded \u{3000}"}),
        json!([1, 2]),
    ];
    parsed
        .iter()
        .map(|p| case("prepare", &json!({"parsed": p, "lang": "ko"})))
        .collect()
}

fn verified_cases() -> Vec<Value> {
    let transcript = "PR #159 had 8 CI checks passing and eval-gate took 2m10s in drudge/src/lib.rs on 2026-12-17.";
    let long = format!("{}PR #7 {}", "filler words ".repeat(30), "tail ".repeat(60));
    let bodies = [
        "## Decision\nUse A because B.\n## Result\nIt worked.",
        "## 결정\n이렇게 한다\n## 결과\n끝났다\n## 근거\n명령 실행",
        "## Result\nonly a result",
        "no headings at all",
        "## Evidence\nalready here\n## Decision\nd",
        "## 決定\n決めた\n## 結果\n完了",
    ];
    let mut cases = Vec::new();
    for body in bodies {
        for resolution in ["compact", "standard", "evidence", "forensic"] {
            for lang in ["ko", "en", "ja"] {
                for t in [transcript, long.as_str(), "PR 12 and #34 and (#56)", ""] {
                    let parsed = json!({"title": "t", "body": body, "claims": []});
                    cases.push(case("verified", &json!({"parsed": parsed, "transcript": t, "resolution": resolution, "repo": "omb", "lang": lang})));
                }
            }
        }
    }
    for repo in ["", "oh-my-boring"] {
        let parsed =
            json!({"title": "T", "body": "## Decision\nchoose\n## Evidence\nproof", "claims": []});
        cases.push(case(
            "claims",
            &json!({"parsed": parsed, "resolution": "evidence", "repo": repo}),
        ));
        cases.push(case(
            "claims",
            &json!({"parsed": parsed, "resolution": "compact", "repo": repo}),
        ));
    }
    cases.push(case("evidence", &json!({"parsed": {"title": "t", "body": "x"}, "transcript": transcript, "resolution": "evidence", "lang": "ko"})));
    cases.push(case("evidence", &json!({"parsed": {"title": "t", "body": "x"}, "transcript": long, "resolution": "forensic", "lang": "en"})));
    cases
}

fn polish_cases() -> Vec<Value> {
    let good = "엔진 호출 코드를 옮겼다. 18곳을 바꿨다.\n\n## 왜 옮겼나\n- 구조 개편\n\n## 바뀐 것\n- `a.py` → `b.py`\n";
    let wall = "x".repeat(320);
    let headless = format!("{}\n", "word ".repeat(100));
    let mut cases = Vec::new();
    for text in [
        "wiki-2476 and wiki-12 and `code span` and https://a.b/c?d=1#e) and #123 and 2026-09-30 15:30:00 and 12 and 7 and 1,234.5%",
        "PLR0913 B008 E402 C901 AB1234 ABCDE1234 AB12345 and wiki-123456",
        "`a\nb` and ``x`` and `` and `y`",
        "(https://x.y/z)>after and <https://q.r>",
        "٣٤ arabic and １２ full and 9",
        "한wiki-1234 and wiki-1234한 and a#12 and #12a",
        "1-2 and 1/2 and 1:2 and 1.2 and 1.2.3 and 1,2 and 1% and 12%",
        "",
    ] {
        cases.push(case("facts", &json!({"text": text})));
    }
    let originals = [
        wall.as_str(),
        headless.as_str(),
        "short original with wiki-2476 and `x` and 15:30",
        good,
    ];
    let rewrites = [
        json!(good),
        json!("short. done.\n\n## a\n- wiki-2476 `x` 15:30\n\n## b\n- one\n"),
        json!("short. done.\n\n## a\n- wiki-2476 `x`\n\n## b\n- one\n"),
        json!("no list here\n\n## a\ntext\n\n## b\ntext\n"),
        json!("summary\n\n## a\n1. first\n\n## b\n| a | b |\n"),
        json!("## a\n- x\n## b\n- y\n"),
        json!("summary\n## a\n- x\n"),
        json!(format!(
            "summary\n\n## a\n- x\n\n## b\n- y\n{}",
            "z".repeat(1600)
        )),
        json!(null),
        json!(5),
        json!(["a"]),
        json!("   "),
        json!(""),
        json!(wall),
        json!(format!("# t\n{wall}")),
    ];
    for original in originals {
        for rewritten in &rewrites {
            cases.push(case(
                "judge",
                &json!({"original": original, "rewritten": rewritten}),
            ));
        }
    }
    for body in [
        "",
        "short",
        wall.as_str(),
        headless.as_str(),
        "# t\nfine",
        &format!("# t\n```\n{wall}\n```\nok"),
        &format!("```\n{wall}\n```\n{}", "w ".repeat(250)),
        &format!("  ```\n{wall}\n  ```\n{}", "w ".repeat(250)),
        &format!("{}\u{2028}{wall}", "a ".repeat(10)),
        &format!("#{}", "a".repeat(450)),
        &"가".repeat(301),
        &"가".repeat(300),
        &format!("{}{}", "a".repeat(400), "\n"),
        &format!("{}{}", "a".repeat(401), "\n"),
    ] {
        cases.push(case("signals", &json!({"body": body})));
    }
    cases
}

// ───────────────────────── Python ─────────────────────────

fn run_python(cases: &[Value], work: &std::path::Path) -> Vec<Value> {
    python_ready();
    let input = work.join("pure-cases.json");
    std::fs::write(&input, serde_json::to_string(cases).unwrap()).unwrap();
    std::fs::write(work.join("boring.json"), "{}").unwrap();
    let out = Command::new(python())
        .arg(fixtures().join("pure.py"))
        .arg(&input)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("PYTHONPATH", root().join("src"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("BORING_CONFIG", work.join("boring.json"))
        .current_dir(work)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "python failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    parsed.as_array().unwrap().clone()
}

// ───────────────────────── Rust ─────────────────────────

fn crash_name(c: &Crash) -> Value {
    json!({"crash": c.0.split(':').next().unwrap_or_default()})
}

fn note_value(n: &Note) -> Value {
    serde_json::from_str(&dumps(&n.json(), false, false)).unwrap()
}

fn report_value(r: &Report) -> Value {
    json!({"resolution": r.resolution, "ok": r.ok, "missing": r.missing, "claim_count": r.claim_count,
           "seen": r.evidence_tokens_seen, "kept": r.evidence_tokens_kept})
}

fn text_of<'a>(c: &'a Value, key: &str) -> &'a str {
    c[key].as_str().unwrap_or_default()
}

fn prepared(c: &Value, lang: &str) -> Result<Option<Note>, Crash> {
    prepare_note(&c["parsed"], lang, &mut Outcome::default())
}

fn kept_name(kind: KeptKind) -> &'static str {
    match kind {
        KeptKind::LostFacts => "LostFacts",
        KeptKind::MissedShape => "MissedShape",
        KeptKind::NoBetter => "NoBetter",
        KeptKind::NoBody => "NoBody",
        KeptKind::TooLong => "TooLong",
        KeptKind::AlreadyReadable => "AlreadyReadable",
    }
}

fn rust_result(c: &Value) -> Result<Value, Crash> {
    let lang = c["lang"].as_str().unwrap_or("auto");
    let section_min = c["section_min"].as_i64().unwrap_or(1);
    let text = |k: &str| text_of(c, k);
    Ok(match text("op") {
        "draft" => json!(prompts::build_prompt(
            text("text"),
            text("origin"),
            text("repo"),
            lang,
            text("resolution")
        )),
        "repair" => {
            let note =
                prepared(c, lang)?.ok_or_else(|| Crash("AttributeError: None".to_owned()))?;
            let report = resolution::verify_note_resolution(
                &note.to_value(),
                text("transcript"),
                Some(text("resolution")),
                section_min,
            )?;
            json!(prompts::build_repair_prompt(
                text("text"),
                text("origin"),
                text("repo"),
                &note,
                &report,
                text("resolution"),
                lang
            ))
        }
        "polish_prompt" => json!(prompts::build_polish_prompt(
            text("body"),
            lang,
            c["retry_reason"].as_str()
        )),
        "contract" => json!([
            resolution::resolution_prompt_contract(Some(text("resolution"))),
            prompts::body_format_contract(lang, text("resolution")),
        ]),
        "split" => json!(chunks::split(
            text("text"),
            usize::try_from(c["limit"].as_u64().unwrap()).unwrap()
        )?),
        "pick" => json!(chunks::pick(
            usize::try_from(c["total"].as_u64().unwrap()).unwrap(),
            usize::try_from(c["cap"].as_u64().unwrap()).unwrap()
        )),
        "merge" => {
            let mut parts = Vec::new();
            for p in c["parts"].as_array().unwrap() {
                let note = prepare_note(&p[1], lang, &mut Outcome::default())?.unwrap();
                parts.push((usize::try_from(p[0].as_u64().unwrap()).unwrap(), note));
            }
            note_value(&chunks::merge(
                &parts,
                usize::try_from(c["total"].as_u64().unwrap()).unwrap(),
            )?)
        }
        "tokens" => json!(resolution::evidence_tokens(text("text"))?),
        "verify" => report_value(&resolution::verify_note_resolution(
            &c["note"],
            text("transcript"),
            Some(text("resolution")),
            section_min,
        )?),
        "unreachable" => json!(resolution::evidence_tokens_unreachable(
            text("transcript"),
            Some(text("resolution"))
        )?),
        "survives" => json!(resolution::body_survives_storage_normalize(text("body"))),
        "prepare" => prepared(c, lang)?.map_or(Value::Null, |n| note_value(&n)),
        "verified" => {
            let mut note = prepared(c, lang)?.unwrap();
            let report = verify::verified(
                &mut note,
                text("transcript"),
                text("resolution"),
                text("repo"),
                lang,
                section_min,
            )?;
            json!({"note": note_value(&note), "report": report_value(&report)})
        }
        "claims" => {
            let mut note = prepared(c, lang)?.unwrap();
            verify::ensure_required_claim_kinds(&mut note, text("resolution"), text("repo"));
            note_value(&note)
        }
        "evidence" => {
            let mut note = prepared(c, lang)?.unwrap();
            verify::ensure_required_evidence_tokens(
                &mut note,
                text("transcript"),
                text("resolution"),
                lang,
                section_min,
            )?;
            note_value(&note)
        }
        "judge" => match polish::judge(text("original"), &c["rewritten"])? {
            PolishResult::Polished(body) => json!({"kind": "Polished", "body": body}),
            PolishResult::Kept(k) => json!({"kind": kept_name(k.kind), "reason": k.reason}),
        },
        "facts" => json!(polish::facts(text("text"))?.into_iter().collect::<Vec<_>>()),
        "signals" => json!(readability::body_signals(text("body"))),
        "as_prose" => json!(chunks::as_prose(text("body"))?),
        "correction" => json!(prompts::LANGUAGE_CORRECTION),
        other => panic!("unknown op {other}"),
    })
}

// ───────────────────────── the test ─────────────────────────

pub fn compare_all() {
    let tmp = tempfile::tempdir().unwrap();
    let groups = groups();
    let all: Vec<Value> = groups.iter().flat_map(|(_, cases)| cases.clone()).collect();
    let python = run_python(&all, tmp.path());
    assert_eq!(python.len(), all.len());
    let (mut index, mut total_equal) = (0, 0);
    let mut diffs = Vec::new();
    for (name, cases) in &groups {
        let mut equal = 0;
        for case in cases {
            let rust = rust_result(case).unwrap_or_else(|c| crash_name(&c));
            if rust == python[index] {
                equal += 1;
            } else if diffs.len() < 8 {
                let short = |v: &Value| {
                    let s = v.to_string();
                    s.chars().take(700).collect::<String>()
                };
                diffs.push(format!(
                    "[{name}] {}\n  python: {}\n  rust:   {}",
                    short(case),
                    short(&python[index]),
                    short(&rust)
                ));
            }
            index += 1;
        }
        eprintln!("pure scenes, {name}: {equal} of {} equal", cases.len());
        total_equal += equal;
    }
    eprintln!("pure scenes: {total_equal} of {} equal", all.len());
    assert!(
        diffs.is_empty(),
        "{} differ, first ones:\n{}",
        all.len() - total_equal,
        diffs.join("\n")
    );
}
