//! The injection ledger (`agents/shared/uptake_core.py`): what each recall injected, appended as
//! one JSON line, read back so a session is not handed the same note twice.
//!
//! Only the three things the recall hook does with it live here — where it is, which sources a
//! session already got, and appending a row. Scoring (SessionEnd) stays Python and reads the same
//! file. The ledger never costs the user a prompt: every failure here is "did nothing".

use super::pyfmt::{J, collapse, dumps, head_chars};
use super::{Crash, Env, pyfmt};
use crate::lock_file::open_after_making;
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;
use std::io::Write as _;
use std::sync::LazyLock;

/// Words per fingerprint phrase / phrases per hit (`uptake_core.PHRASE_WORDS`, `MAX_PHRASES`).
pub const PHRASE_WORDS: usize = 8;
pub const MAX_PHRASES: usize = 4;
/// The snippet cap the fingerprint reads (`_fingerprints`: `[:280]`).
const FINGERPRINT_CHARS: usize = 280;
const PROMPT_WORDS_MAX: usize = 400;

/// Python's `\w` over `str` is letters, numbers and `_` — not the `regex` crate's `\w`, which also
/// counts combining marks and leaves out `²` and the like.
static WORD: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}_./:-]+"));

/// `uptake_core.ledger_path()`.
#[must_use]
pub fn path(env: &Env) -> String {
    env.nonempty("BORING_INJECTION_LEDGER").map_or_else(
        || env.under_home(".cache/boring-distill/injections.jsonl"),
        str::to_owned,
    )
}

/// `uptake_core._words` — lower-cased tokens, trailing `.:,` shed.
#[must_use]
pub fn words(text: &str) -> Vec<String> {
    let Ok(re) = &*WORD else { return Vec::new() };
    re.find_iter(&text.to_lowercase())
        .map(|m| m.as_str().trim_end_matches(['.', ':', ',']).to_owned())
        .filter(|w| !w.is_empty())
        .collect()
}

/// `uptake_core.phrases` — distinctive word windows spread across the snippet.
#[must_use]
pub fn phrases(snippet: &str) -> Vec<String> {
    let words = words(snippet);
    if words.len() < PHRASE_WORDS {
        return Vec::new();
    }
    let windows: Vec<String> = (0..=words.len() - PHRASE_WORDS)
        .map(|i| words[i..i + PHRASE_WORDS].join(" "))
        .collect();
    if windows.len() <= MAX_PHRASES {
        return windows;
    }
    // `int(i * step)` with `step = len / limit` — float multiply then truncate, as Python does.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let step = windows.len() as f64 / MAX_PHRASES as f64;
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    (0..MAX_PHRASES)
        .map(|i| windows[(i as f64 * step) as usize].clone())
        .collect()
}

/// The part of a path after the last `/` (`rsplit("/", 1)[-1]`).
#[must_use]
pub fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn field_str<'a>(hit: &'a Value, key: &str) -> &'a str {
    hit.get(key).and_then(Value::as_str).unwrap_or("")
}

/// `(handed over, declared)` claim counts; `None` total when the engine did not report one.
fn claim_counts(hit: &Value) -> (usize, Option<&Value>) {
    let total = hit.get("claims_total").filter(|t| t.is_i64() || t.is_u64());
    let given = hit
        .get("claims")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    (given, total)
}

/// `uptake_core._fingerprints` — source name, path and phrases of each hit that has both a source
/// and a snippet. The snippet itself is never kept, so the ledger cannot become a second vault.
#[must_use]
pub fn fingerprints(hits: &[Value]) -> J {
    let mut out = Vec::new();
    for hit in hits {
        let path = field_str(hit, "source_path");
        let src = basename(path);
        let snippet = head_chars(&collapse(field_str(hit, "snippet")), FINGERPRINT_CHARS);
        if src.is_empty() || snippet.is_empty() {
            continue;
        }
        let mut row = vec![
            ("src".to_owned(), J::str(src)),
            ("path".to_owned(), J::str(path)),
            (
                "phrases".to_owned(),
                J::Arr(phrases(&snippet).into_iter().map(J::Str).collect()),
            ),
        ];
        let (given, total) = claim_counts(hit);
        if let Some(total) = total {
            row.push((
                "claims_given".to_owned(),
                J::Int(i64::try_from(given).unwrap_or(i64::MAX)),
            ));
            row.push(("claims_total".to_owned(), J::from_value(total)));
        }
        out.push(J::Obj(row));
    }
    J::Arr(out)
}

/// `uptake_core.injection_record` — `None` when there is no session to attribute the row to or
/// nothing worth recording.
#[must_use]
pub fn injection_record(
    session_id: &str,
    prompt: &str,
    injected: &[Value],
    controls: &[Value],
    now: f64,
) -> Option<J> {
    if session_id.is_empty() {
        return None;
    }
    let hits = fingerprints(injected);
    if matches!(&hits, J::Arr(a) if a.is_empty()) {
        return None;
    }
    let prompt_words: Vec<J> = words(prompt)
        .into_iter()
        .take(PROMPT_WORDS_MAX)
        .map(J::Str)
        .collect();
    Some(J::obj([
        ("session_id", J::str(session_id)),
        ("ts", J::Float(now)),
        ("prompt_words", J::Arr(prompt_words)),
        ("hits", hits),
        ("controls", fingerprints(controls)),
    ]))
}

/// `uptake_core.sources_already_injected` — basenames this session was already handed.
///
/// A line that is JSON but not an object makes Python's `row.get` raise, and the hook dies with
/// it; that is kept (a crash, not a skip) so a damaged ledger shows the same way in both.
pub fn sources_already_injected(env: &Env, session_id: &str) -> Result<HashSet<String>, Crash> {
    let mut out = HashSet::new();
    let Ok(text) = std::fs::read_to_string(path(env)) else {
        return Ok(out);
    };
    for line in text.lines() {
        let line = pyfmt::strip(line);
        if line.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(row) = row.as_object() else {
            return Err(Crash("a ledger row is not an object".to_owned()));
        };
        if row.get("session_id").and_then(Value::as_str) != Some(session_id) {
            continue;
        }
        for hit in row
            .get("hits")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(hit) = hit.as_object() else {
                return Err(Crash("a ledger hit is not an object".to_owned()));
            };
            if let Some(src) = hit
                .get("src")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                out.insert(src.to_owned());
            }
        }
    }
    Ok(out)
}

/// `uptake_core.append_record` — one line under an exclusive lock; any failure is `false`.
pub fn append_record(env: &Env, record: &J) -> bool {
    let target = path(env);
    let target = std::path::Path::new(&target);
    if let Some(parent) = target.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    let Ok(mut file) = open_after_making(target, std::fs::OpenOptions::new().append(true)) else {
        return false;
    };
    if file.lock().is_err() {
        return false;
    }
    let mut line = dumps(record, false, false);
    line.push('\n');
    file.write_all(line.as_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn phrases_spread_windows_like_python() {
        let snippet = (1..=14)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        // 14 words → 7 windows → step 1.75 → indexes 0, 1, 3, 5
        let got = phrases(&snippet);
        assert_eq!(got.len(), 4);
        assert_eq!(got[0], "w1 w2 w3 w4 w5 w6 w7 w8");
        assert_eq!(got[1], "w2 w3 w4 w5 w6 w7 w8 w9");
        assert_eq!(got[2], "w4 w5 w6 w7 w8 w9 w10 w11");
        assert_eq!(got[3], "w6 w7 w8 w9 w10 w11 w12 w13");
    }

    #[test]
    fn words_shed_sentence_punctuation() {
        assert_eq!(words("Per wiki-1603. Done,"), ["per", "wiki-1603", "done"]);
    }

    #[test]
    fn the_ledgers_lock_is_on_a_file_opened_again_after_it_is_made() {
        let tmp = tempfile::tempdir().unwrap();
        let ledger = tmp.path().join("injections.jsonl");
        let env = Env::from_pairs(&[("BORING_INJECTION_LEDGER", ledger.to_str().unwrap())]);
        let lost = crate::lock_file::LockFileLost::between_the_opens();
        assert!(!append_record(&env, &J::Null));
        drop(lost);
        assert!(append_record(&env, &J::Null));
    }

    #[test]
    fn no_session_no_row() {
        let hits = vec![serde_json::json!({"source_path": "/v/wiki-1.md", "snippet": "x"})];
        assert!(injection_record("", "p", &hits, &[], 0.0).is_none());
    }
}
