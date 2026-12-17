//! The resolution check with its two repairs made before it (`distill/nodes/verify.py`, `claims.py`,
//! `evidence.py`): a required claim kind the model left out is lifted from the body's own section,
//! and a required evidence token the model dropped comes back as a short transcript excerpt.

use super::note::{Claim, Note};
use super::prompts::section_header;
use super::resolution::{Report, normalize_resolution, rule_of, verify_note_resolution};
use super::text::{PyRegex, char_index, slice_chars};
use crate::hook::Crash;
use crate::hook::pyfmt::{collapse, splitlines, strip};

/// `_section_excerpt`: the prose of the first `## ` section whose heading carries a signal, joined
/// on one line and cut at 240 characters.
fn section_excerpt(body: &str, signals: &[&str]) -> String {
    let mut current: Option<String> = None;
    let mut chunks: Vec<&str> = Vec::new();
    for line in splitlines(body) {
        let stripped = strip(line);
        if let Some(rest) = stripped.strip_prefix("## ") {
            let heading = rest.to_lowercase();
            if current.is_some() {
                break;
            }
            if signals.iter().any(|s| heading.contains(&s.to_lowercase())) {
                current = Some(heading);
            }
            continue;
        }
        if current.is_some() && !stripped.is_empty() {
            chunks.push(stripped);
        }
    }
    strip(&slice_chars(&chunks.join(" "), 0, 240)).to_owned()
}

/// `ensure_required_claim_kinds`: derive the required kinds from sections already in the body when
/// the model omitted them.
pub fn ensure_required_claim_kinds(note: &mut Note, resolution: &str, repo: &str) {
    let level = normalize_resolution(Some(resolution), "standard");
    let required = rule_of(&level).claim_kinds;
    let has = |note: &Note, kind: &str| note.claims.iter().any(|c| c.kind == kind);
    let subject = [repo, note.title.as_str(), "distilled-note"]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .to_owned();
    let lift = |note: &mut Note, kind: &str, signals: &[&str]| {
        let excerpt = section_excerpt(&note.body, signals);
        if !excerpt.is_empty() {
            note.claims.push(Claim {
                subject: subject.clone(),
                predicate: kind.to_owned(),
                value: excerpt,
                kind: kind.to_owned(),
                confidence: "likely".to_owned(),
            });
        }
    };
    if required.contains(&"decision") && !has(note, "decision") {
        lift(
            note,
            "decision",
            &["decision", "결정", "선택", "決定", "判断"],
        );
    }
    if required.contains(&"fact") && !has(note, "fact") {
        lift(
            note,
            "fact",
            &[
                "evidence", "근거", "검증", "根拠", "検証", "result", "결과", "結果",
            ],
        );
    }
}

/// Sort key of a missing token: words first, then numbers of two digits or more, then single digits.
fn token_rank(token: &str) -> (u8, &str) {
    let digits = !token.is_empty() && token.chars().all(char::is_numeric);
    if !digits {
        return (0, token);
    }
    let value_is_ten_or_more = token.trim_start_matches('0').chars().count() >= 2;
    (if value_is_ten_or_more { 1 } else { 2 }, token)
}

/// The pattern that finds `token` in the transcript: `pr#12` is any spelling of PR 12, `#12` an issue
/// reference not glued to a word, anything else is itself.
fn excerpt_start(transcript: &str, token: &str) -> Result<Option<usize>, Crash> {
    let digits_after = |prefix: &str| {
        token
            .strip_prefix(prefix)
            .filter(|d| !d.is_empty() && d.chars().all(char::is_numeric))
    };
    let found = if let Some(n) = digits_after("pr#") {
        PyRegex::new(&format!(r"\bPR\s*#?\s*{n}\b"), true).first(transcript)?
    } else if let Some(n) = digits_after("#") {
        PyRegex::new(&format!(r"\B#\s*{n}\b"), true).first(transcript)?
    } else {
        regex::Regex::new(&format!("(?i){}", regex::escape(token)))
            .ok()
            .and_then(|re| re.find(transcript))
            .map(|m| (m.start(), m.end()))
    };
    if let Some((start, _)) = found {
        return Ok(Some(char_index(transcript, start)));
    }
    // the fallback reads the lower-cased text, and its index is then used on the original
    let lowered = transcript.to_lowercase();
    Ok(lowered
        .find(&token.to_lowercase())
        .map(|at| char_index(&lowered, at)))
}

fn excerpt_at(transcript: &str, index: usize) -> String {
    let total = transcript.chars().count();
    let start = index.saturating_sub(120);
    let end = total.min(index + 180);
    let one_line = collapse(&slice_chars(transcript, start, end));
    strip(&slice_chars(&one_line, 0, 260)).to_owned()
}

fn snippets_for(transcript: &str, missing: &[String], needed: usize) -> Result<Vec<String>, Crash> {
    let mut sorted: Vec<&String> = missing.iter().collect();
    sorted.sort_by(|a, b| token_rank(a).cmp(&token_rank(b)));
    let mut snippets: Vec<String> = Vec::new();
    for token in sorted {
        let snippet = match excerpt_start(transcript, token)? {
            Some(index) => excerpt_at(transcript, index),
            None => String::new(),
        };
        if !snippet.is_empty() && !snippets.contains(&snippet) {
            snippets.push(snippet);
        }
        if snippets.len() >= needed {
            break;
        }
    }
    Ok(snippets)
}

fn append_evidence_snippets(
    body: &str,
    snippets: &[String],
    note_lang: &str,
) -> Result<String, Crash> {
    let label = match note_lang {
        "ko" => "원문 근거 발췌",
        "ja" => "原文根拠抜粋",
        _ => "Original evidence excerpt",
    };
    let addition: Vec<String> = snippets.iter().map(|s| format!("- {label}: {s}")).collect();
    let addition = addition.join("\n");
    let evidence_heading = regex::Regex::new(r"(?im)^## .*(evidence|basis|근거|검증|根拠|検証)")
        .map_err(|e| Crash(format!("re.error: {e}")))?;
    let head = body.trim_end_matches(crate::hook::pyfmt::is_py_space);
    if evidence_heading.is_match(body) {
        return Ok(format!("{head}\n{addition}\n"));
    }
    let header = section_header(note_lang, "evidence");
    Ok(format!("{head}\n\n## {header}\n{addition}\n"))
}

/// `ensure_required_evidence_tokens`: preserve short transcript excerpts when the model dropped
/// required concrete evidence tokens.
pub fn ensure_required_evidence_tokens(
    note: &mut Note,
    transcript: &str,
    resolution: &str,
    note_lang: &str,
    section_min: i64,
) -> Result<(), Crash> {
    let report =
        verify_note_resolution(&note.to_value(), transcript, Some(resolution), section_min)?;
    let Some(rule) = report
        .missing
        .iter()
        .find(|m| m.starts_with("evidence-tokens:min:"))
    else {
        return Ok(());
    };
    let required: usize = rule
        .rsplit(':')
        .next()
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| Crash("ValueError: evidence-tokens rule".to_owned()))?;
    let missing: Vec<String> = report
        .evidence_tokens_seen
        .iter()
        .filter(|t| !report.evidence_tokens_kept.contains(t))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let needed = required.saturating_sub(report.evidence_tokens_kept.len());
    let snippets = snippets_for(transcript, &missing, needed)?;
    if snippets.is_empty() {
        return Ok(());
    }
    note.body = append_evidence_snippets(&note.body, &snippets, note_lang)?;
    Ok(())
}

/// `verified(note, state)`: fill what can be filled, then judge.
pub fn verified(
    note: &mut Note,
    text: &str,
    resolution: &str,
    repo: &str,
    note_lang: &str,
    section_min: i64,
) -> Result<Report, Crash> {
    ensure_required_claim_kinds(note, resolution, repo);
    ensure_required_evidence_tokens(note, text, resolution, note_lang, section_min)?;
    verify_note_resolution(&note.to_value(), text, Some(resolution), section_min)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_section_excerpt_stops_at_the_next_heading() {
        let body = "## Decision\nuse A\nbecause B\n## Result\nok";
        assert_eq!(section_excerpt(body, &["decision"]), "use A because B");
    }

    #[test]
    fn words_sort_before_big_numbers_before_single_digits() {
        let mut tokens = ["7", "pr#1", "42", "a/b"];
        tokens.sort_by(|a, b| token_rank(a).cmp(&token_rank(b)));
        assert_eq!(tokens, ["a/b", "pr#1", "42", "7"]);
    }

    #[test]
    fn an_evidence_excerpt_is_found_for_a_pr_token_in_any_spelling() {
        let at = excerpt_start("see PR  #12 now", "pr#12").unwrap();
        assert_eq!(at, Some(4));
    }
}
