//! The verdict a distilled note must pass before it is remembered (`distill/resolution.py`): is it
//! specific enough for the requested resolution level. Pure — no model, no vault, no marker.

use super::text::PyRegex;
use crate::hook::Crash;
use crate::hook::pyfmt::{is_py_space, py_repr_value, strip, truthy};
use serde_json::Value;
use std::sync::LazyLock;

pub const ALLOWED_RESOLUTIONS: [&str; 4] = ["compact", "standard", "evidence", "forensic"];
pub const ALLOWED_CLAIM_KINDS: [&str; 8] = [
    "fact",
    "decision",
    "assumption",
    "risk",
    "blocked",
    "goal",
    "term",
    "next",
];

#[must_use]
pub fn section_signals(section: &str) -> &'static [&'static str] {
    match section {
        "problem" => &[
            "background",
            "problem",
            "context",
            "배경",
            "문제",
            "背景",
            "問題",
        ],
        "as_is" => &[
            "as-is",
            "as is",
            "before",
            "current state",
            "현재",
            "이전 상태",
            "現状",
            "以前",
        ],
        "to_be" => &[
            "to-be",
            "to be",
            "after",
            "target state",
            "목표",
            "목표 상태",
            "目標",
            "あるべき姿",
        ],
        "decision" => &["decision", "decided", "결정", "선택", "決定", "判断"],
        "evidence" => &[
            "evidence",
            "basis",
            "command",
            "verified",
            "근거",
            "명령",
            "검증",
            "根拠",
            "コマンド",
            "検証",
        ],
        "result" => &["result", "outcome", "결과", "상태", "結果", "解決", "状態"],
        "next" => &[
            "next",
            "remaining",
            "follow-up",
            "다음",
            "남은 일",
            "次",
            "残件",
            "残作業",
        ],
        "timeline" => &[
            "timeline",
            "sequence",
            "타임라인",
            "시점",
            "タイムライン",
            "時系列",
        ],
        "root_cause" => &[
            "root cause",
            "cause",
            "원인",
            "근본원인",
            "原因",
            "根本原因",
        ],
        "regression" => &[
            "regression",
            "fixture",
            "repro",
            "회귀",
            "재현",
            "回帰",
            "再現",
            "フィクスチャ",
        ],
        _ => &[],
    }
}

pub struct Rule {
    pub min_claims: usize,
    pub sections: &'static [&'static str],
    pub claim_kinds: &'static [&'static str],
    pub min_evidence_tokens: usize,
}

const COMPACT: Rule = Rule {
    min_claims: 1,
    sections: &["problem", "result"],
    claim_kinds: &[],
    min_evidence_tokens: 0,
};
const STANDARD: Rule = Rule {
    min_claims: 2,
    sections: &["problem", "decision", "result"],
    claim_kinds: &["decision"],
    min_evidence_tokens: 1,
};
const EVIDENCE: Rule = Rule {
    min_claims: 4,
    sections: &[
        "problem", "as_is", "to_be", "decision", "evidence", "result", "next",
    ],
    claim_kinds: &["decision", "fact"],
    min_evidence_tokens: 2,
};
const FORENSIC: Rule = Rule {
    min_claims: 6,
    sections: &[
        "problem",
        "as_is",
        "to_be",
        "timeline",
        "root_cause",
        "decision",
        "evidence",
        "result",
        "regression",
        "next",
    ],
    claim_kinds: &["decision", "fact", "risk", "next"],
    min_evidence_tokens: 3,
};

/// `RESOLUTION_RULES[level]`, `level` already normalized.
#[must_use]
pub fn rule_of(level: &str) -> &'static Rule {
    match level {
        "compact" => &COMPACT,
        "evidence" => &EVIDENCE,
        "forensic" => &FORENSIC,
        _ => &STANDARD,
    }
}

#[must_use]
pub fn description_of(level: &str) -> &'static str {
    match level {
        "compact" => "short note for tiny or mostly conversational sessions",
        "evidence" => {
            "release/bug/verification note with as-is, to-be, evidence, numbers, and next actions"
        }
        "forensic" => {
            "incident/regression note with timeline, root cause, rejected risk, fixture, and next actions"
        }
        _ => "normal work note with decision and result detail",
    }
}

/// The evidence-token pattern, spelled for [`PyRegex`] (Python's is a verbose one; the blanks in it
/// are layout). Alternatives are tried in this order.
const EVIDENCE_TOKEN: &str = concat!(
    r"\bPR\s*\#?\d+\b",
    r"|\B\#\d+\b",
    r"|\b[A-Z]{2,}-\d+\b",
    r"|\b(?:make|cargo|python3?|pytest|ruff|mypy|uv|npm|pnpm|bun|node|swift-format|swiftlint|swift|xcodebuild|git|gh|docker|ollama|pre-commit)\b",
    r"|\b[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+){1,}\b",
    r"|\b[a-z][a-z0-9._/-]*:[0-9][a-z0-9._/-]*\b",
    r"|\b\d+(?:h|m|s)(?:\d+(?:h|m|s))*\b",
    r"|\b\d+(?:\.\d+)?(?:ms|s|m|h|d|kb|mb|gb|%|개|건|회|초|분|시간)?\b",
);

static EVIDENCE_TOKEN_RE: LazyLock<PyRegex> = LazyLock::new(|| PyRegex::new(EVIDENCE_TOKEN, true));

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub resolution: String,
    pub ok: bool,
    pub missing: Vec<String>,
    pub claim_count: usize,
    pub evidence_tokens_seen: Vec<String>,
    pub evidence_tokens_kept: Vec<String>,
}

/// `normalize_resolution(resolution, default)`.
#[must_use]
pub fn normalize_resolution(resolution: Option<&str>, default: &str) -> String {
    let fallback = if ALLOWED_RESOLUTIONS.contains(&default) {
        default
    } else {
        "standard"
    };
    let wanted = resolution.filter(|r| !r.is_empty()).unwrap_or("standard");
    let value = strip(wanted).to_lowercase();
    if ALLOWED_RESOLUTIONS.contains(&value.as_str()) {
        value
    } else {
        fallback.to_owned()
    }
}

/// `str(v or "")` of a JSON value.
fn text_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(other) if truthy(other) => py_repr_value(other),
        _ => String::new(),
    }
}

fn claims_of(note: &Value) -> Vec<&serde_json::Map<String, Value>> {
    match note.get("claims") {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_object).collect(),
        _ => Vec::new(),
    }
}

/// `str(claim.get("kind") or "fact").strip().lower()`.
fn kind_of(claim: &serde_json::Map<String, Value>) -> String {
    let raw = text_or_empty(claim.get("kind"));
    let raw = if raw.is_empty() {
        "fact".to_owned()
    } else {
        raw
    };
    strip(&raw).to_lowercase()
}

/// `verify_note_resolution(note, transcript, resolution)`; `note` is a JSON object with `title`,
/// `body`, `claims`. `min_content` is `SECTION_MIN_CONTENT_CHARS` (1 unless the environment says so).
pub fn verify_note_resolution(
    note: &Value,
    transcript: &str,
    resolution: Option<&str>,
    min_content: i64,
) -> Result<Report, Crash> {
    if !note.is_object() {
        return Err(Crash(format!(
            "AttributeError: '{}' object has no attribute 'get'",
            crate::hook::pyfmt::py_type_name(note)
        )));
    }
    let level = normalize_resolution(resolution, "standard");
    let rule = rule_of(&level);
    let body = text_or_empty(note.get("body"));
    let title = text_or_empty(note.get("title"));
    let claims = claims_of(note);
    let searchable = search_text(&title, &body, &claims);

    let mut missing = missing_text(&title, &body);
    for section in rule.sections {
        if !has_section_signal(&body, section, min_content) {
            missing.push(format!("section:{section}"));
        }
    }
    missing.extend(missing_claims(&claims, rule));

    let seen = evidence_tokens(transcript)?;
    let in_note = evidence_tokens(&searchable)?;
    let kept: Vec<String> = seen
        .iter()
        .filter(|t| in_note.contains(t))
        .cloned()
        .collect();
    let required = required_evidence_tokens(rule.min_evidence_tokens, &seen);
    if kept.len() < required {
        missing.push(format!("evidence-tokens:min:{required}"));
    }

    let mut unique: Vec<String> = Vec::new();
    for item in missing {
        if !unique.contains(&item) {
            unique.push(item);
        }
    }
    Ok(Report {
        resolution: level,
        ok: unique.is_empty(),
        missing: unique,
        claim_count: claims.len(),
        evidence_tokens_seen: seen,
        evidence_tokens_kept: kept,
    })
}

fn missing_text(title: &str, body: &str) -> Vec<String> {
    let mut missing = Vec::new();
    if strip(title).is_empty() {
        missing.push("title".to_owned());
    }
    if strip(body).is_empty() {
        missing.push("body".to_owned());
    } else if !body_survives_storage_normalize(body) {
        missing.push("body:storage-normalize-empty".to_owned());
    }
    missing
}

fn missing_claims(claims: &[&serde_json::Map<String, Value>], rule: &Rule) -> Vec<String> {
    let mut missing = Vec::new();
    let kinds: Vec<String> = claims.iter().map(|c| kind_of(c)).collect();
    if kinds.iter().filter(|k| *k != "term").count() < rule.min_claims {
        missing.push(format!("claims:min:{}", rule.min_claims));
    }
    for kind in rule.claim_kinds {
        if !kinds.iter().any(|k| k == kind) {
            missing.push(format!("claim-kind:{kind}"));
        }
    }
    for claim in claims {
        let kind = kind_of(claim);
        if !ALLOWED_CLAIM_KINDS.contains(&kind.as_str()) {
            missing.push(format!("claim-kind-invalid:{kind}"));
        }
        for field in ["subject", "predicate", "value"] {
            if strip(&text_or_empty(claim.get(field))).is_empty() {
                missing.push(format!("claim-field:{field}"));
            }
        }
    }
    missing
}

/// `resolution_prompt_contract(resolution)`.
#[must_use]
pub fn resolution_prompt_contract(resolution: Option<&str>) -> String {
    let level = normalize_resolution(resolution, "standard");
    let rule = rule_of(&level);
    let sections = rule.sections.join(", ");
    let kinds = if rule.claim_kinds.is_empty() {
        "any relevant claim kind".to_owned()
    } else {
        rule.claim_kinds.join(", ")
    };
    format!(
        "RESOLUTION CONTRACT: {level} — {}.\n\
         - Required body signals: {sections}.\n\
         - Minimum claims: {}.\n\
         - Required claim kinds: {kinds}.\n\
         - Required claim kinds are hard gates: emit at least one claim for each kind in [{kinds}], \
         using the exact JSON value (for example \"kind\":\"decision\"), never a synonym.\n\
         - Minimum preserved evidence tokens: {}.\n\
         - Preserve concrete evidence from the transcript: PR numbers, ticket ids, model names, \
         commands, durations, counts, statuses, before/after values. Do not invent missing evidence.\n",
        description_of(&level),
        rule.min_claims,
        rule.min_evidence_tokens,
    )
}

/// `_ATX_HEADING_RE.match(line)`: up to three white-space characters, one to six `#`, then one
/// white-space character.
fn is_atx_heading(line: &str) -> bool {
    let mut chars = line.chars().peekable();
    let mut lead = 0;
    while lead < 3 && chars.peek().is_some_and(|c| is_py_space(*c)) {
        chars.next();
        lead += 1;
    }
    let mut hashes = 0;
    while chars.peek() == Some(&'#') {
        chars.next();
        hashes += 1;
    }
    (1..=6).contains(&hashes) && chars.next().is_some_and(is_py_space)
}

fn has_section_signal(body: &str, section: &str, min_content: i64) -> bool {
    let lower = prose_only(body, min_content).to_lowercase();
    section_signals(section)
        .iter()
        .any(|signal| lower.contains(&signal.to_lowercase()))
}

/// `body` without the headings that have fewer than `min_content` characters of prose beneath them
/// (before the next heading or the end).
fn prose_only(body: &str, min_content: i64) -> String {
    let lines: Vec<&str> = body.split('\n').collect();
    let mut keep = vec![true; lines.len()];
    for (i, line) in lines.iter().enumerate() {
        if !is_atx_heading(line) {
            continue;
        }
        let mut content = 0i64;
        for other in &lines[i + 1..] {
            if is_atx_heading(other) {
                break;
            }
            content += i64::try_from(strip(other).chars().count()).unwrap_or(i64::MAX);
        }
        if content < min_content {
            keep[i] = false;
        }
    }
    lines
        .iter()
        .zip(&keep)
        .filter(|(_, k)| **k)
        .map(|(l, _)| *l)
        .collect::<Vec<_>>()
        .join("\n")
}

/// `_decode_body_escapes`: the escapes `vault::remember::normalize_body` decodes; any other
/// `\` + character stays as it is.
fn decode_body_escapes(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(p @ ('`' | '#' | '"' | '*' | '_' | '[' | ']' | '(' | ')' | '\\')) => out.push(p),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// `_strip_trailing_empty_headings`, predict-only.
fn strip_trailing_empty_headings(body: &str) -> String {
    let mut lines: Vec<&str> = body.split('\n').collect();
    while !lines.is_empty() {
        while lines.last().is_some_and(|l| strip(l).is_empty()) {
            lines.pop();
        }
        match lines.last() {
            Some(last) if is_atx_heading(last.trim_start_matches(is_py_space)) => {
                lines.pop();
            }
            _ => break,
        }
    }
    lines.join("\n")
}

/// Whether the vault's `normalize_body` would keep non-empty content for this body (a precondition
/// check; it never rewrites what is sent to `remember`).
#[must_use]
pub fn body_survives_storage_normalize(body: &str) -> bool {
    let decoded = decode_body_escapes(body);
    !strip(&strip_trailing_empty_headings(strip(&decoded))).is_empty()
}

fn search_text(title: &str, body: &str, claims: &[&serde_json::Map<String, Value>]) -> String {
    let mut parts = vec![title.to_owned(), body.to_owned()];
    for claim in claims {
        for field in ["subject", "predicate", "value"] {
            parts.push(text_or_empty(claim.get(field)));
        }
    }
    parts.join("\n")
}

/// The transcript names no evidence word at all, so the gate's token rule cannot be met whatever the
/// note says.
pub fn evidence_tokens_unreachable(
    transcript: &str,
    resolution: Option<&str>,
) -> Result<bool, Crash> {
    let level = normalize_resolution(resolution, "standard");
    let rule = rule_of(&level);
    let seen = evidence_tokens(transcript)?;
    Ok(seen.is_empty() && required_evidence_tokens(rule.min_evidence_tokens, &seen) > 0)
}

fn required_evidence_tokens(configured_min: usize, seen: &[String]) -> usize {
    if seen.is_empty() {
        configured_min
    } else {
        configured_min.min(seen.len())
    }
}

/// `_evidence_tokens`: the pattern's matches, lower-cased, white space removed, first seen first.
pub fn evidence_tokens(text: &str) -> Result<Vec<String>, Crash> {
    let mut tokens: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (start, end) in EVIDENCE_TOKEN_RE.find_all(text)? {
        let token: String = text[start..end]
            .to_lowercase()
            .chars()
            .filter(|c| !is_py_space(*c))
            .collect();
        if !token.is_empty() && seen.insert(token.clone()) {
            tokens.push(token);
        }
    }
    Ok(tokens)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_term_does_not_count_toward_the_minimum_claims() {
        let note = serde_json::json!({
            "title": "standard note",
            "body": "## Problem\nx\n## Decision\ny\n## Result\nz",
            "claims": [
                {"subject": "x", "predicate": "y", "value": "z", "kind": "decision"},
                {"subject": "w", "predicate": "meaning", "value": "the meaning", "kind": "term"},
            ],
        });
        let report = verify_note_resolution(&note, "", Some("standard"), 1).unwrap();
        assert!(
            report.missing.contains(&"claims:min:2".to_owned()),
            "missing was {:?}",
            report.missing
        );
    }

    #[test]
    fn the_token_pattern_compiles() {
        assert!(EVIDENCE_TOKEN_RE.compiles());
    }

    #[test]
    fn tokens_come_out_lower_case_without_blanks_and_once() {
        let got =
            evidence_tokens("PR #159 took 2m10s; PR  #159 again, in drudge/src/lib.rs").unwrap();
        assert_eq!(got, ["pr#159", "2m10s", "drudge/src/lib.rs"]);
    }

    #[test]
    fn a_one_line_heading_body_does_not_survive_storage() {
        assert!(!body_survives_storage_normalize("## 결과 모두 통과"));
        assert!(body_survives_storage_normalize(
            "본문\n\n## 결과 모두 통과\n내용"
        ));
        assert!(!body_survives_storage_normalize("## a\n\n## b"));
    }
}
