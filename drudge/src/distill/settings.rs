//! What a distillation run reads from its environment: the note language, how many chunks at most,
//! and how long one chunk is (`distill/settings.py`, `agents/shared/transcript.claude_distill_clamp`).

use super::text::py_int;
use crate::hook::repo_table::discover_config;
use crate::hook::{Crash, Env, Outcome};
use crate::verdict_window::py_repr;
use serde_json::Value;

const NOTE_LANGS: [&str; 4] = ["auto", "ko", "en", "ja"];
/// 16 chunks of 12,000 characters cover 98.2% of this machine's sessions whole (measured on 2,950
/// sessions of 14 days to 2026-11-30).
const MAX_CHUNKS_DEFAULT: i64 = 16;
/// One model call's worth of transcript.
const CLAUDE_CLAMP_DEFAULT: i64 = 12000;

/// `boring_config.note_lang()`: boring.json's `note_lang`, `auto` when absent; an unknown value
/// warns and reads as `auto`.
#[must_use]
pub fn note_lang(env: &Env, out: &mut Outcome) -> String {
    let raw = discover_config(env)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|doc| doc.get("note_lang").cloned());
    match raw {
        None | Some(Value::Null) => "auto".to_owned(),
        Some(Value::String(s)) if s.is_empty() => "auto".to_owned(),
        Some(Value::String(s)) if NOTE_LANGS.contains(&s.as_str()) => s,
        Some(other) => {
            out.warn(&format!(
                "[boring_config] note_lang {} is not one of auto/ko/en/ja — using auto",
                crate::hook::pyfmt::py_repr_value(&other)
            ));
            "auto".to_owned()
        }
    }
}

fn int_env(env: &Env, name: &str) -> Result<Option<i64>, Crash> {
    match env.nonempty(name) {
        None => Ok(None),
        Some(raw) => py_int(raw).map(Some).ok_or_else(|| {
            Crash(format!(
                "ValueError: invalid literal for int() with base 10: {}",
                py_repr(raw)
            ))
        }),
    }
}

/// `resolution.SECTION_MIN_CONTENT_CHARS = int(os.environ.get("BORING_SECTION_MIN_CONTENT_CHARS", "1"))`:
/// how many characters of prose a heading needs beneath it to count as a section. Python reads it
/// once when the module is imported and `int()` raises on an empty or non-numeric value, so a bad
/// value stops the worker before anything runs; here it is the first thing a run reads and ends
/// the run the same way. Unset is 1; a set but empty value is an error, not the default.
pub fn section_min_content_chars(env: &Env) -> Result<i64, Crash> {
    match env.get("BORING_SECTION_MIN_CONTENT_CHARS") {
        None => Ok(1),
        Some(raw) => py_int(raw).ok_or_else(|| {
            Crash(format!(
                "ValueError: invalid literal for int() with base 10: {}",
                py_repr(raw)
            ))
        }),
    }
}

/// `distill_max_chunks()`.
pub fn max_chunks(env: &Env) -> Result<usize, Crash> {
    let cap = int_env(env, "BORING_DISTILL_MAX_CHUNKS")?.unwrap_or(MAX_CHUNKS_DEFAULT);
    usize::try_from(cap)
        .ok()
        .filter(|c| *c >= 1)
        .ok_or_else(|| {
            Crash(format!(
                "ValueError: BORING_DISTILL_MAX_CHUNKS must be >= 1, got {cap}"
            ))
        })
}

/// `claude_distill_clamp()`: `DISTILL_CLAMP`, else `INGEST_CLAMP`, else 12,000.
pub fn chunk_chars(env: &Env) -> Result<i64, Crash> {
    for name in ["DISTILL_CLAMP", "INGEST_CLAMP"] {
        if let Some(n) = int_env(env, name)? {
            return Ok(n);
        }
    }
    Ok(CLAUDE_CLAMP_DEFAULT)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_sixteen_chunks_of_twelve_thousand() {
        let env = Env::from_pairs(&[]);
        assert_eq!(max_chunks(&env).unwrap(), 16);
        assert_eq!(chunk_chars(&env).unwrap(), 12000);
        let env = Env::from_pairs(&[("INGEST_CLAMP", "500")]);
        assert_eq!(chunk_chars(&env).unwrap(), 500);
    }

    #[test]
    fn a_cap_below_one_or_not_a_number_is_a_value_error() {
        let zero = Env::from_pairs(&[("BORING_DISTILL_MAX_CHUNKS", "0")]);
        assert!(max_chunks(&zero).is_err());
        let word = Env::from_pairs(&[("BORING_DISTILL_MAX_CHUNKS", "many")]);
        assert!(max_chunks(&word).is_err());
    }
}
