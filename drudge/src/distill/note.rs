//! Turning the JSON a model answered into one note (`distill/nodes/note.py`): the body cleaned up,
//! list lengths capped, claim kinds normalized. The shapes Python raises on (a title that is not
//! text, a `tags` that is a number) are [`Crash`]es here too.

use super::chunks::{as_prose, heading_text_is_content};
use super::resolution::{ALLOWED_CLAIM_KINDS, body_survives_storage_normalize};
use crate::hook::pyfmt::{J, py_repr_value, py_type_name, splitlines, strip, truthy};
use crate::hook::{Crash, Outcome};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub subject: String,
    pub predicate: String,
    pub value: String,
    pub kind: String,
    pub confidence: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub tools: Vec<String>,
    pub concepts: Vec<String>,
    pub claims: Vec<Claim>,
}

impl Claim {
    fn json(&self) -> J {
        J::obj([
            ("subject", J::str(&self.subject)),
            ("predicate", J::str(&self.predicate)),
            ("value", J::str(&self.value)),
            ("kind", J::str(&self.kind)),
            ("confidence", J::str(&self.confidence)),
        ])
    }
}

fn strings(items: &[String]) -> J {
    J::Arr(items.iter().map(J::str).collect())
}

impl Note {
    /// The note as Python's dict prints it (key order `title body tags tools concepts claims`).
    #[must_use]
    pub fn json(&self) -> J {
        J::obj([
            ("title", J::str(&self.title)),
            ("body", J::str(&self.body)),
            ("tags", strings(&self.tags)),
            ("tools", strings(&self.tools)),
            ("concepts", strings(&self.concepts)),
            (
                "claims",
                J::Arr(self.claims.iter().map(Claim::json).collect()),
            ),
        ])
    }

    /// The part of the note the verifier reads.
    #[must_use]
    pub fn to_value(&self) -> Value {
        let claims: Vec<Value> = self
            .claims
            .iter()
            .map(|c| {
                json!({"subject": c.subject, "predicate": c.predicate, "value": c.value,
                       "kind": c.kind, "confidence": c.confidence})
            })
            .collect();
        json!({"title": self.title, "body": self.body, "claims": claims})
    }
}

/// `str(v)` of a JSON value, Python's way.
fn py_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr_value(other),
    }
}

/// `parsed.get(key, "").strip()`: a value that is not text has no `strip`.
fn stripped_text(parsed: &Map<String, Value>, key: &str) -> Result<String, Crash> {
    match parsed.get(key) {
        None => Ok(String::new()),
        Some(Value::String(s)) => Ok(strip(s).to_owned()),
        Some(other) => Err(Crash(format!(
            "AttributeError: '{}' object has no attribute 'strip'",
            py_type_name(other)
        ))),
    }
}

/// What `for item in parsed.get(key, [])` walks: a list's items, a text's characters, an object's
/// keys; anything else is not iterable.
fn walk(parsed: &Map<String, Value>, key: &str) -> Result<Vec<Value>, Crash> {
    match parsed.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(Value::String(s)) => Ok(s.chars().map(|c| Value::String(c.to_string())).collect()),
        Some(Value::Object(o)) => Ok(o.keys().map(|k| Value::String(k.clone())).collect()),
        Some(other) => Err(Crash(format!(
            "TypeError: '{}' object is not iterable",
            py_type_name(other)
        ))),
    }
}

/// `_strings`: stripped non-empty texts, the first `limit`.
fn string_list(parsed: &Map<String, Value>, key: &str, limit: usize) -> Result<Vec<String>, Crash> {
    Ok(walk(parsed, key)?
        .iter()
        .filter_map(Value::as_str)
        .map(|t| strip(t).to_owned())
        .filter(|t| !t.is_empty())
        .take(limit)
        .collect())
}

/// `strip_trailing_metadata`: a `tags:` / `tools:` / `concepts:` block the model left at the end.
fn strip_trailing_metadata(body: &str) -> String {
    let lines = splitlines(body);
    // `splitlines` slices are views into `body`, so a slice's end offset is its address arithmetic.
    let ends: Vec<usize> = lines
        .iter()
        .map(|l| l.as_ptr() as usize - body.as_ptr() as usize + l.len())
        .collect();
    let mut keep = lines.len();
    let mut saw_metadata = false;
    while keep > 0 {
        let stripped = strip(lines[keep - 1]);
        if ["tags:", "tools:", "concepts:"]
            .iter()
            .any(|m| stripped.starts_with(m))
        {
            saw_metadata = true;
            keep -= 1;
            continue;
        }
        if stripped.is_empty() && saw_metadata {
            keep -= 1;
            continue;
        }
        break;
    }
    let cut = if keep == 0 { 0 } else { ends[keep - 1] };
    crate::hook::pyfmt::rstrip(&body[..cut]).to_owned()
}

/// A model that double-escapes newlines leaves a literal backslash-n in the body; both are turned
/// back into line breaks, and a trailing metadata block is removed.
fn normalized_body(body: &str, out: &mut Outcome) -> String {
    let literal = body.matches("\\n").count();
    let mut body = body.to_owned();
    if literal > 0 {
        body = body.replace("\\n", "\n").replace("\\t", "\t");
    }
    let without_meta = strip_trailing_metadata(&body);
    let stripped_meta = body != without_meta;
    if literal > 0 || stripped_meta {
        out.warn(&format!(
            "[distill-session] body normalized: {literal} literal newlines{} — watch for prompt regression",
            if stripped_meta { ", trailing-metadata stripped" } else { "" }
        ));
    }
    without_meta
}

pub(crate) fn has_hangul(text: &str) -> bool {
    text.chars().any(|c| ('가'..='힣').contains(&c))
}

/// `normalize_claim_kind`: a `fact` whose words say decision, next, risk or blocked is that kind.
#[must_use]
pub fn normalize_claim_kind(kind: &str, subject: &str, predicate: &str, value: &str) -> String {
    let wanted = if kind.is_empty() { "fact" } else { kind };
    let mut raw = strip(wanted).to_lowercase();
    if !ALLOWED_CLAIM_KINDS.contains(&raw.as_str()) {
        "fact".clone_into(&mut raw);
    }
    if raw == "fact" {
        let haystack = [subject, predicate, value].join(" ").to_lowercase();
        let semantic: [(&str, &[&str]); 4] = [
            (
                "decision",
                &[
                    "decision", "decided", "choose", "chosen", "결정", "선택", "판단", "採用",
                    "決定",
                ],
            ),
            (
                "next",
                &[
                    "next-step",
                    "next step",
                    "follow-up",
                    "todo",
                    "다음",
                    "남은",
                    "후속",
                    "残件",
                    "次",
                ],
            ),
            ("risk", &["risk", "리스크", "위험", "懸念", "リスク"]),
            (
                "blocked",
                &[
                    "blocked",
                    "blocker",
                    "blocked-by",
                    "막힘",
                    "차단",
                    "ブロック",
                ],
            ),
        ];
        for (kind, signals) in semantic {
            if signals.iter().any(|s| haystack.contains(s)) {
                return kind.to_owned();
            }
        }
    }
    raw
}

fn claims_of(parsed: &Map<String, Value>) -> Result<Vec<Claim>, Crash> {
    let mut claims = Vec::new();
    for item in walk(parsed, "claims")? {
        let Some(c) = item.as_object() else { continue };
        let truthy_field = |k: &str| c.get(k).is_some_and(truthy);
        if !(truthy_field("subject") && truthy_field("predicate") && truthy_field("value")) {
            continue;
        }
        let field = |k: &str| c.get(k).map(py_text).unwrap_or_default();
        let subject = strip(&field("subject")).to_owned();
        let predicate = strip(&field("predicate")).to_owned();
        let value = strip(&field("value")).to_owned();
        let kind_text = c.get("kind").map_or_else(|| "fact".to_owned(), py_text);
        let confidence = c
            .get("confidence")
            .map_or_else(|| "certain".to_owned(), py_text);
        let confidence = strip(&confidence);
        claims.push(Claim {
            kind: normalize_claim_kind(strip(&kind_text), &subject, &predicate, &value),
            confidence: if confidence.is_empty() {
                "certain"
            } else {
                confidence
            }
            .to_owned(),
            subject,
            predicate,
            value,
        });
    }
    Ok(claims)
}

/// `prepare_note(parsed)`: `None` when the answer has no title or no body.
pub fn prepare_note(
    parsed: &Value,
    note_lang: &str,
    out: &mut Outcome,
) -> Result<Option<Note>, Crash> {
    let Some(parsed) = parsed.as_object() else {
        return Err(Crash(format!(
            "AttributeError: '{}' object has no attribute 'get'",
            py_type_name(parsed)
        )));
    };
    let title = stripped_text(parsed, "title")?;
    let body = normalized_body(&stripped_text(parsed, "body")?, out);
    if note_lang == "ko" && !title.is_empty() && !has_hangul(&title) {
        out.warn(&format!(
            "[distill-session] title not Korean despite note_lang=ko: {} — watch for prompt regression",
            crate::verdict_window::py_repr(&title)
        ));
    }
    if title.is_empty() || body.is_empty() {
        out.warn("[distill-session] missing title/body in LLM output");
        return Ok(None);
    }
    if !body_survives_storage_normalize(&body) {
        out.warn(
            "[distill-session] body would collapse to empty at storage normalize \
             (headings with no content) — resolution gate will flag this for repair",
        );
    }
    Ok(Some(Note {
        title,
        body,
        tags: string_list(parsed, "tags", 6)?,
        tools: string_list(parsed, "tools", 8)?,
        concepts: string_list(parsed, "concepts", 6)?,
        claims: claims_of(parsed)?,
    }))
}

/// `body:storage-normalize-empty` — a one-line body that is a heading collapses to nothing at
/// storage. Python fixes that only for the chunked path (`chunks._as_prose`); the one-shot and
/// repair paths take the same fix here, but only where the line is the content
/// ([`heading_text_is_content`]). Headings with nothing under them stay as they are, so the
/// verifier still sends them to repair.
pub fn without_collapsing_heading(mut note: Note) -> Result<Note, Crash> {
    if heading_text_is_content(&note.body) {
        note.body = as_prose(&note.body)?;
    }
    Ok(note)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn prepared(v: &Value) -> Option<Note> {
        prepare_note(v, "en", &mut Outcome::default()).unwrap()
    }

    #[test]
    fn a_trailing_metadata_block_leaves_the_body() {
        let note = prepared(&json!({"title": "t", "body": "text\n\ntags: [a]\ntools: [b]\n"}));
        assert_eq!(note.unwrap().body, "text");
    }

    #[test]
    fn double_escaped_newlines_become_line_breaks() {
        let note = prepared(&json!({"title": "t", "body": "a\\nb\\tc"}));
        assert_eq!(note.unwrap().body, "a\nb\tc");
    }

    #[test]
    fn a_tags_value_that_is_a_string_is_walked_by_character() {
        let note = prepared(&json!({"title": "t", "body": "b", "tags": "ab"}));
        assert_eq!(note.unwrap().tags, ["a", "b"]);
    }

    #[test]
    fn a_fact_that_says_decided_becomes_a_decision() {
        assert_eq!(
            normalize_claim_kind("fact", "s", "decided", "x"),
            "decision"
        );
        assert_eq!(normalize_claim_kind("weird", "s", "p", "v"), "fact");
        assert_eq!(normalize_claim_kind("risk", "s", "decided", "v"), "risk");
    }
}
