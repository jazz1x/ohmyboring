//! Polish a note body so it reads — and keep the original whenever the rewrite loses a fact or reads
//! no better (`distill/polish.py`). The model only proposes; this code decides.

use super::model::Model;
use super::prompts::build_polish_prompt;
use super::readability::body_signals;
use super::text::PyRegex;
use crate::hook::pyfmt::{splitlines, strip};
use crate::hook::{Crash, Outcome};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::LazyLock;

/// Same value as the fixed chunk size of ingest (1500); a constant of its own on purpose.
pub const MAX_POLISHED_CHARS: usize = 1500;

static LINT_CODE: LazyLock<PyRegex> =
    LazyLock::new(|| PyRegex::new(r"\b[A-Z]{1,4}\d{3,4}\b", false));
static LIST_OR_TABLE: LazyLock<PyRegex> =
    LazyLock::new(|| PyRegex::new(r"^(?:\s*(?:-|\d+\.)\s|\s*\|.*\|\s*$)", false));
static FACT_PATTERNS: LazyLock<[PyRegex; 5]> = LazyLock::new(|| {
    [
        PyRegex::new(r"wiki-\d{4,}", false),
        PyRegex::new(r"`[^`\n]+`", false),
        PyRegex::new(r"https?://[^\s)>\]]+", false),
        PyRegex::new(r"#\d+", false),
        PyRegex::new(r"\d[\d.,:%/-]*\d|\d{2,}", false),
    ]
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptKind {
    /// The rewrite dropped a fact the original carried.
    LostFacts,
    /// The rewrite misses the approved markdown shape.
    MissedShape,
    /// The rewrite trips at least as many readability signals as the original.
    NoBetter,
    /// The model returned nothing usable.
    NoBody,
    /// The rewrite is over the length guard and longer than the original.
    TooLong,
    /// The original already reads; the model is never asked.
    AlreadyReadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub kind: KeptKind,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolishResult {
    Polished(String),
    Kept(Kept),
}

impl Kept {
    /// Only a lost fact or a missed shape earns the single retry; the graph routes on this, never on
    /// the reason text.
    #[must_use]
    pub fn retryable(&self) -> bool {
        matches!(self.kind, KeptKind::LostFacts | KeptKind::MissedShape)
    }
}

fn kept(kind: KeptKind, reason: impl Into<String>) -> PolishResult {
    PolishResult::Kept(Kept {
        kind,
        reason: reason.into(),
    })
}

/// The strings a rewrite must carry over verbatim: wiki ids, `code` spans, URLs, #refs and
/// multi-digit numbers. Linter rule codes may be left out (owner, 2026-09-30).
pub fn facts(text: &str) -> Result<BTreeSet<String>, Crash> {
    let plain = LINT_CODE.replace_all(text, "")?;
    let mut found = BTreeSet::new();
    for pattern in FACT_PATTERNS.iter() {
        for (start, end) in pattern.find_all(&plain)? {
            found.insert(plain[start..end].to_owned());
        }
    }
    Ok(found)
}

/// What the approved shape needs and `body` lacks.
pub fn shape_problems(body: &str) -> Result<Vec<&'static str>, Crash> {
    let lines: Vec<&str> = splitlines(body)
        .into_iter()
        .filter(|l| !strip(l).is_empty())
        .collect();
    let first_heading = lines.iter().position(|l| l.starts_with("## "));
    let mut problems = Vec::new();
    if matches!(first_heading, None | Some(0)) {
        problems.push("no summary before the first section");
    }
    if lines.iter().filter(|l| l.starts_with("## ")).count() < 2 {
        problems.push("fewer than two ## sections");
    }
    let mut listed = false;
    for line in &lines {
        if LIST_OR_TABLE.first(line)?.is_some() {
            listed = true;
            break;
        }
    }
    if !listed {
        problems.push("no list items or table rows");
    }
    Ok(problems)
}

/// Python's `repr` of a list of signal names, or `clean` for none.
fn shown(signals: &[&str]) -> String {
    if signals.is_empty() {
        return "clean".to_owned();
    }
    let items: Vec<String> = signals.iter().map(|s| format!("'{s}'")).collect();
    format!("[{}]", items.join(", "))
}

/// Whether `rewritten` may replace `original`.
pub fn judge(original: &str, rewritten: &Value) -> Result<PolishResult, Crash> {
    let Some(text) = rewritten.as_str().filter(|t| !strip(t).is_empty()) else {
        return Ok(kept(KeptKind::NoBody, "the model returned no body"));
    };
    let (new_len, old_len) = (text.chars().count(), original.chars().count());
    if new_len > MAX_POLISHED_CHARS && new_len > old_len {
        return Ok(kept(
            KeptKind::TooLong,
            format!(
                "rewrite is {new_len} chars — over {MAX_POLISHED_CHARS} and longer than the original"
            ),
        ));
    }
    let lost: Vec<String> = facts(original)?
        .difference(&facts(text)?)
        .cloned()
        .collect();
    if !lost.is_empty() {
        let first: Vec<&str> = lost.iter().take(5).map(String::as_str).collect();
        return Ok(kept(
            KeptKind::LostFacts,
            format!("rewrite lost {} fact(s): {}", lost.len(), first.join(", ")),
        ));
    }
    let (before, after) = (body_signals(original), body_signals(text));
    if after.len() >= before.len() {
        return Ok(kept(
            KeptKind::NoBetter,
            format!(
                "rewrite reads no better ({} → {})",
                shown(&before),
                shown(&after)
            ),
        ));
    }
    let shape = shape_problems(text)?;
    if !shape.is_empty() {
        return Ok(kept(
            KeptKind::MissedShape,
            format!("rewrite misses the markdown shape: {}", shape.join(", ")),
        ));
    }
    Ok(PolishResult::Polished(format!("{}\n", strip(text))))
}

/// One polish attempt. A body that already reads is left alone without calling the model;
/// `retry_reason` carries the first rejection into the prompt (the lost-fact list verbatim).
pub async fn polish(
    model: &mut Model,
    out: &mut Outcome,
    body: &str,
    note_lang: &str,
    retry_reason: Option<&str>,
) -> Result<PolishResult, Crash> {
    if body_signals(body).is_empty() {
        return Ok(kept(KeptKind::AlreadyReadable, "already readable"));
    }
    let answer = model
        .call_llm(&build_polish_prompt(body, note_lang, retry_reason), out)
        .await?;
    let text = answer
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|o| o.get("body"))
        .cloned()
        .unwrap_or(Value::Null);
    judge(body, &text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn every_pattern_compiles() {
        assert!(LINT_CODE.compiles() && LIST_OR_TABLE.compiles());
        assert!(FACT_PATTERNS.iter().all(PyRegex::compiles));
    }

    #[test]
    fn a_linter_code_is_not_a_fact_but_a_wiki_id_is() {
        let got = facts("PLR0913 and wiki-2476 at #12, took 15:30").unwrap();
        assert!(got.contains("wiki-2476") && got.contains("#12") && got.contains("15:30"));
        assert!(!got.iter().any(|f| f.contains("0913")));
    }
}
