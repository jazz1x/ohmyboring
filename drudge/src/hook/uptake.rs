//! The uptake scorer (`agents/shared/uptake_core.py`): did the agent use what the recall hook
//! injected, read off the injection ledger and the session's transcript.
//!
//! The rules are frozen by `docs/PRD.md` §2 and are copied, not improved: the same phrase windows,
//! the same word boundaries, the same caps. The constants below carry the Python names so that
//! `tests/doctor_probe.rs` can read the Python source and fail when the two drift apart — until
//! the Python scorer is deleted there are two copies of the yardstick.
//!
//! A ledger row, hit or phrase of a shape Python would raise on is a [`Crash`], and the caller
//! (`log_uptake_event`) stops at the same point Python's `except Exception` does.

use super::events;
use super::ledger::{self, words};
use super::pyfmt::{collapse, is_py_space, strip, truthy};
use super::transcript::{is_read_failure, parse_line};
use super::{Crash, Env, Outcome};
use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::sync::LazyLock;

/// `uptake_core.LEDGER_MAX_AGE_DAYS`.
pub const LEDGER_MAX_AGE_DAYS: i64 = 14;
/// `uptake_core.NOTE_DETAIL_CAP`.
pub const NOTE_DETAIL_CAP: usize = 50;
/// `uptake_core.REASON_SENTENCE_MAX`.
pub const REASON_SENTENCE_MAX: usize = 400;
/// `verdict_core.SELF_CHECK_MAX_RATIO`.
pub const SELF_CHECK_MAX_RATIO: f64 = 0.5;
/// `uptake_core.CONTESTED_MARKERS`.
pub const CONTESTED_MARKERS: [&str; 14] = [
    "contradict",
    "outdated",
    "stale",
    "no longer",
    "wrong",
    "incorrect",
    "superseded",
    "어긋",
    "낡",
    "틀렸",
    "틀린",
    "맞지 않",
    "지금은 다르",
    "더 이상",
];
/// `uptake_core._NOTE`.
pub const NOTE_PATTERN: &str = r"[\w-]*\d[\w-]*(?:\.md)?";
/// `uptake_core._RECORD_VERB`, as written in Python.
pub const RECORD_VERB_PATTERN: &str = concat!(
    r"남기|남겼|남겨|기록하|기록했|저장하|저장했|적어 ?두|적어 ?뒀|적었|메모로|써 ?두",
    r"|\b(?:remembered|recorded|saved|wrote|stored|logged|noted)\b"
);
/// `uptake_core._RECORD_TARGET`, as written in Python.
pub const RECORD_TARGET_PATTERN: &str = r"노트|위키|wiki|ohmyboring|\bnote\b|메모|볼트|\bvault\b";
/// `distill_core.AUTOMATED_RUN_OPENINGS`.
pub const AUTOMATED_RUN_OPENINGS: [&str; 2] = [
    "review this change for security vulnerabilities",
    "you previously flagged these candidate vulnerabilities",
];

/// Python's `\b` and `\w` over `str`: word characters are letters, numbers and `_`. (The `regex`
/// crate's own `\w` also counts combining marks and leaves out `No` such as `²`.)
const WORD_CLASS: &str = r"\p{L}\p{N}_";

fn py_regex(pattern: &str, ignore_case: bool) -> Result<FancyRegex, fancy_regex::Error> {
    let boundary =
        format!("(?:(?<=[{WORD_CLASS}])(?![{WORD_CLASS}])|(?<![{WORD_CLASS}])(?=[{WORD_CLASS}]))");
    let translated = pattern.replace(r"\b", &boundary).replace(r"\w", WORD_CLASS);
    FancyRegex::new(&format!(
        "{}{translated}",
        if ignore_case { "(?i)" } else { "" }
    ))
}

static RECORD_VERB: LazyLock<Result<FancyRegex, fancy_regex::Error>> =
    LazyLock::new(|| py_regex(RECORD_VERB_PATTERN, true));
static RECORD_TARGET: LazyLock<Result<FancyRegex, fancy_regex::Error>> =
    LazyLock::new(|| py_regex(RECORD_TARGET_PATTERN, true));
static SUPERSEDES: LazyLock<Result<[FancyRegex; 2], fancy_regex::Error>> = LazyLock::new(|| {
    let n = NOTE_PATTERN;
    Ok([
        py_regex(
            &format!(
                r"\b(?P<newer>{n})\b[^.!?\n]{{0,40}}?\b(?:instead of|rather than|replaces|supersedes)\b[^.!?\n]{{0,12}}?\b(?P<older>{n})\b"
            ),
            true,
        )?,
        py_regex(
            &format!(
                r"\b(?P<older>{n})\b[^.!?\n]{{0,12}}?(?:대신|말고)[^.!?\n]{{0,12}}?\b(?P<newer>{n})\b"
            ),
            true,
        )?,
    ])
});
static TURN: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"(?m)^\[(user|assistant)\]"));
static SENTENCE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| Regex::new(r"[.!?\n]+"));
static DIGIT: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| Regex::new(r"\d"));
static WIKI_NOTE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\A(?P<dir>.*/)?wiki-(?P<digits>\d{1,11})\.md\n?\z"));

fn rx<T>(r: &'static Result<T, impl std::fmt::Display>) -> Result<&'static T, Crash> {
    r.as_ref().map_err(|e| Crash(format!("regex: {e}")))
}

fn regex_failed(e: &fancy_regex::Error) -> Crash {
    Crash(format!("regex: {e}"))
}

/// One session's treatment and control counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Uptake {
    pub used_hits: i64,
    pub total_hits: i64,
    pub used_prompts: i64,
    pub total_prompts: i64,
    pub used_controls: i64,
    pub total_controls: i64,
    pub used_control_prompts: i64,
}

/// `transcript` turns by role: the parts of `text` after each `[role] ` marker, in order.
fn turns(text: &str) -> Result<Vec<(&str, &str)>, Crash> {
    let re = rx(&TURN)?;
    let marks: Vec<(usize, usize, &str)> = re
        .captures_iter(text)
        .filter_map(|c| {
            let whole = c.get(0)?;
            let role = c.get(1)?.as_str();
            // `\s?` is Python's isspace(), which counts U+001C..U+001F that Rust's `\s` does not.
            let mut end = whole.end();
            if let Some(next) = text[end..].chars().next()
                && is_py_space(next)
            {
                end += next.len_utf8();
            }
            Some((whole.start(), end, role))
        })
        .collect();
    let mut out = Vec::new();
    for (i, (_, end, role)) in marks.iter().enumerate() {
        let stop = marks.get(i + 1).map_or(text.len(), |m| m.0);
        out.push((*role, &text[*end..stop]));
    }
    Ok(out)
}

/// `uptake_core._TURN.search(text)` — does the text carry any turn marker.
pub fn has_turn_marker(text: &str) -> Result<bool, Crash> {
    Ok(rx(&TURN)?.is_match(text))
}

/// `uptake_core.assistant_text` — only what the assistant said.
pub fn assistant_text(text: &str) -> Result<String, Crash> {
    if text.is_empty() {
        return Ok(String::new());
    }
    let kept: Vec<&str> = turns(text)?
        .into_iter()
        .filter(|(role, _)| *role == "assistant")
        .map(|(_, body)| body)
        .collect();
    Ok(kept.join("\n"))
}

/// `" {blob} "` — both sides padded so a substring search is a token-sequence search.
fn padded(blob: &str) -> String {
    format!(" {blob} ")
}

/// `uptake_core._contains` over an already padded blob.
fn contains(padded_blob: &str, needle: &str) -> bool {
    !needle.is_empty() && padded_blob.contains(&format!(" {needle} "))
}

/// `uptake_core.source_names`.
pub fn source_names(src: &str) -> Result<Vec<String>, Crash> {
    let src = src.to_lowercase();
    if src.is_empty() {
        return Ok(Vec::new());
    }
    let stem = src.strip_suffix(".md").unwrap_or(&src);
    if stem != src && rx(&DIGIT)?.is_match(stem) {
        return Ok(vec![src.clone(), stem.to_owned()]);
    }
    Ok(vec![src])
}

fn object(v: &Value) -> Result<&Map<String, Value>, Crash> {
    v.as_object()
        .ok_or_else(|| Crash("AttributeError: object has no attribute 'get'".to_owned()))
}

/// `x.get(key) or []` where the value must be a list when it is truthy.
fn list<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a [Value], Crash> {
    match map.get(key) {
        None => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        Some(v) if !truthy(v) => Ok(&[]),
        Some(_) => Err(Crash(format!("TypeError: {key} is not a list"))),
    }
}

/// `x.get(key) or ""` where a truthy value must be text.
fn text_or_empty<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str, Crash> {
    match map.get(key) {
        None => Ok(""),
        Some(Value::String(s)) => Ok(s),
        Some(v) if !truthy(v) => Ok(""),
        Some(_) => Err(Crash(format!("AttributeError: {key} is not text"))),
    }
}

/// `_words(x)`'s input: `x or ""`, so a falsy value is no text and any other value must be text.
fn text_value(v: &Value) -> Result<&str, Crash> {
    match v {
        Value::String(s) => Ok(s),
        v if !truthy(v) => Ok(""),
        _ => Err(Crash("AttributeError: phrase is not text".to_owned())),
    }
}

fn strings(items: &[Value]) -> Result<Vec<&str>, Crash> {
    items
        .iter()
        .map(|v| {
            v.as_str()
                .ok_or_else(|| Crash("TypeError: expected str instance".to_owned()))
        })
        .collect()
}

/// `uptake_core.hit_was_used` — the assistant echoed the hit's source name or one of its phrases,
/// and the user had not already said it.
fn hit_was_used(
    hit: &Map<String, Value>,
    assistant_padded: &str,
    prompt_padded: &str,
) -> Result<bool, Crash> {
    for name in source_names(text_or_empty(hit, "src")?)? {
        if contains(assistant_padded, &name) && !contains(prompt_padded, &name) {
            return Ok(true);
        }
    }
    for stored in list(hit, "phrases")? {
        let phrase = words(text_value(stored)?).join(" ");
        if contains(assistant_padded, &phrase) && !contains(prompt_padded, &phrase) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `" ".join(record.get("prompt_words") or [])`, padded. Python joins what it is given: a list of
/// text, the characters of a text, the keys of an object; it only looks when a hit is scored.
fn prompt_blob(record: &Map<String, Value>) -> Result<String, Crash> {
    let joined = match record.get("prompt_words") {
        Some(Value::Array(items)) => strings(items)?.join(" "),
        Some(Value::String(s)) => s.chars().map(String::from).collect::<Vec<_>>().join(" "),
        Some(Value::Object(o)) => o.keys().map(String::as_str).collect::<Vec<_>>().join(" "),
        Some(v) if truthy(v) => {
            return Err(Crash("TypeError: can only join an iterable".to_owned()));
        }
        _ => String::new(),
    };
    Ok(padded(&joined))
}

/// [`prompt_blob`], read on the first hit that needs it and not before.
fn prompt_once<'a>(
    slot: &'a mut Option<String>,
    record: &Map<String, Value>,
) -> Result<&'a str, Crash> {
    if slot.is_none() {
        *slot = Some(prompt_blob(record)?);
    }
    Ok(slot.as_deref().unwrap_or(""))
}

/// `set(record.get("prompt_words") or [])` as the probes use it: only text can equal a word.
fn prompt_set(record: &Map<String, Value>) -> Result<HashSet<String>, Crash> {
    let unhashable = || Crash("TypeError: unhashable type".to_owned());
    match record.get("prompt_words") {
        Some(Value::Array(items)) => {
            let mut set = HashSet::new();
            for item in items {
                match item {
                    Value::String(s) => {
                        set.insert(s.clone());
                    }
                    Value::Array(_) | Value::Object(_) => return Err(unhashable()),
                    _ => {}
                }
            }
            Ok(set)
        }
        Some(Value::String(s)) => Ok(s.chars().map(String::from).collect()),
        Some(Value::Object(o)) => Ok(o.keys().cloned().collect()),
        Some(v) if truthy(v) => Err(Crash("TypeError: object is not iterable".to_owned())),
        _ => Ok(HashSet::new()),
    }
}

/// `uptake_core.session_uptake`.
pub fn session_uptake(records: &[Value], transcript_text: &str) -> Result<Uptake, Crash> {
    let assistant = padded(&words(&assistant_text(transcript_text)?).join(" "));
    let mut u = Uptake::default();
    for record in records {
        let record = object(record)?;
        let mut prompt = None;
        let hits = list(record, "hits")?;
        u.total_hits += i64::try_from(hits.len()).unwrap_or(i64::MAX);
        let mut used_here = 0;
        for h in hits {
            let blob = prompt_once(&mut prompt, record)?;
            if hit_was_used(object(h)?, &assistant, blob)? {
                used_here += 1;
            }
        }
        u.used_hits += used_here;
        if used_here > 0 {
            u.used_prompts += 1;
        }
        let controls = list(record, "controls")?;
        u.total_controls += i64::try_from(controls.len()).unwrap_or(i64::MAX);
        let mut used_control_here = 0;
        for c in controls {
            let blob = prompt_once(&mut prompt, record)?;
            if hit_was_used(object(c)?, &assistant, blob)? {
                used_control_here += 1;
            }
        }
        u.used_controls += used_control_here;
        if used_control_here > 0 {
            u.used_control_prompts += 1;
        }
    }
    u.total_prompts = i64::try_from(records.len()).unwrap_or(i64::MAX);
    Ok(u)
}

/// `uptake_core.argued_with` — the note is named and a contradiction marker follows in the same
/// sentence. The slice starts one character before the name ends, as Python's does.
fn argued_with(sentence: &str, names: &[String]) -> bool {
    let padded_sentence = format!(" {sentence} ");
    for name in names {
        let Some(byte_at) = padded_sentence.find(&format!(" {name} ")) else {
            continue;
        };
        let at = padded_sentence[..byte_at].chars().count();
        let rest: String = padded_sentence
            .chars()
            .skip(at + name.chars().count())
            .collect();
        if CONTESTED_MARKERS.iter().any(|m| rest.contains(m)) {
            return true;
        }
    }
    false
}

/// `uptake_core.replacements_named` — `(newer, older)` pairs a sentence names, restricted to the
/// notes the session was handed.
fn replacements_named(
    sentence: &str,
    path_by_name: &HashMap<String, Value>,
) -> Result<Vec<(Value, Value)>, Crash> {
    let mut out = Vec::new();
    for form in rx(&SUPERSEDES)? {
        for m in form.captures_iter(sentence) {
            let m = m.map_err(|e| regex_failed(&e))?;
            let newer = m.name("newer").and_then(|g| path_by_name.get(g.as_str()));
            let older = m.name("older").and_then(|g| path_by_name.get(g.as_str()));
            if let (Some(newer), Some(older)) = (newer, older)
                && truthy(newer)
                && truthy(older)
                && !py_eq(newer, older)
            {
                out.push((newer.clone(), older.clone()));
            }
        }
    }
    Ok(out)
}

/// `uptake_core._reason_text` — whitespace collapsed, capped with an ellipsis.
fn reason_text(sentence: &str) -> String {
    let text = collapse(sentence);
    if text.chars().count() <= REASON_SENTENCE_MAX {
        return text;
    }
    let mut cut: String = text.chars().take(REASON_SENTENCE_MAX - 1).collect();
    cut.push('…');
    cut
}

/// `uptake_core.is_recorded_sentence` — the sentence reports writing a note down, not using one.
pub fn is_recorded_sentence(sentence: &str) -> Result<bool, Crash> {
    let verb = rx(&RECORD_VERB)?
        .is_match(sentence)
        .map_err(|e| regex_failed(&e))?;
    if !verb {
        return Ok(false);
    }
    rx(&RECORD_TARGET)?
        .is_match(sentence)
        .map_err(|e| regex_failed(&e))
}

/// `uptake_core.note_path`.
///
/// `hit.get("path") or f"/vault/wiki/{src}"`: any truthy path is the path, whatever it is.
fn note_path(hit: &Map<String, Value>) -> Value {
    match hit.get("path") {
        Some(v) if truthy(v) => v.clone(),
        _ => Value::String(format!(
            "/vault/wiki/{}",
            hit.get("src")
                .map_or_else(String::new, super::pyfmt::py_str)
        )),
    }
}

/// `a == b` for two decoded values: numbers compare by value and `True` is `1`.
fn py_eq(a: &Value, b: &Value) -> bool {
    match (numeric(a), numeric(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

fn py_has(items: &[Value], v: &Value) -> bool {
    items.iter().any(|i| py_eq(i, v))
}

fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// A value used as a dict key: a list or an object is not hashable.
fn path_key(v: &Value) -> Result<String, Crash> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Array(_) => Err(Crash("TypeError: unhashable type: 'list'".to_owned())),
        Value::Object(_) => Err(Crash("TypeError: unhashable type: 'dict'".to_owned())),
        other => Ok(other.to_string()),
    }
}

/// What a session did with the notes it was handed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Consumption {
    pub used: Vec<Value>,
    pub contested: Vec<Value>,
    pub supersedes: Vec<(Value, Value)>,
    /// `(kind, note path)` → the assistant sentence that carried the mark.
    pub reasons: HashMap<(&'static str, String), String>,
}

fn echoing_sentences(
    raw: &[String],
    normalized: &[String],
    hit: &Map<String, Value>,
    names: &[String],
) -> Result<Vec<String>, Crash> {
    let padded_normal: Vec<String> = normalized.iter().map(|s| padded(s)).collect();
    let by_name: Vec<String> = raw
        .iter()
        .zip(&padded_normal)
        .filter(|(_, n)| names.iter().any(|name| contains(n, name)))
        .map(|(r, _)| reason_text(r))
        .collect();
    if !by_name.is_empty() {
        return Ok(by_name);
    }
    let phrases: Vec<String> = list(hit, "phrases")?
        .iter()
        .map(|p| text_value(p).map(|s| words(s).join(" ")))
        .collect::<Result<_, _>>()?;
    Ok(raw
        .iter()
        .zip(&padded_normal)
        .filter(|(_, n)| phrases.iter().any(|p| contains(n, p)))
        .map(|(r, _)| reason_text(r))
        .collect())
}

/// `uptake_core.consumption_detail`.
pub fn consumption_detail(records: &[Value], transcript_text: &str) -> Result<Consumption, Crash> {
    let text = assistant_text(transcript_text)?;
    let blob = padded(&words(&text).join(" "));
    let raw_sentences: Vec<String> = rx(&SENTENCE)?
        .split(&text)
        .map(|s| strip(s).to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let sentences: Vec<String> = raw_sentences.iter().map(|s| words(s).join(" ")).collect();
    let mut path_by_name: HashMap<String, Value> = HashMap::new();
    let mut c = Consumption::default();
    for record in records {
        let record = object(record)?;
        let mut prompt = None;
        for hit in list(record, "hits")? {
            let prompt = prompt_once(&mut prompt, record)?;
            let hit = object(hit)?;
            let path = note_path(hit);
            let names = source_names(text_or_empty(hit, "src")?)?;
            for n in &names {
                path_by_name
                    .entry(n.clone())
                    .or_insert_with(|| path.clone());
            }
            if hit_was_used(hit, &blob, prompt)? && !py_has(&c.used, &path) {
                let echoes = echoing_sentences(&raw_sentences, &sentences, hit, &names)?;
                let mut in_work = Vec::new();
                for e in &echoes {
                    if !is_recorded_sentence(e)? {
                        in_work.push(e.clone());
                    }
                }
                if !in_work.is_empty() || echoes.is_empty() {
                    c.used.push(path.clone());
                    c.reasons.insert(
                        ("used", path_key(&path)?),
                        in_work.first().cloned().unwrap_or_default(),
                    );
                }
            }
            if !py_has(&c.contested, &path)
                && let Some(i) = sentences.iter().position(|s| argued_with(s, &names))
            {
                c.contested.push(path.clone());
                c.reasons.insert(
                    ("contested", path_key(&path)?),
                    reason_text(&raw_sentences[i]),
                );
            }
        }
    }
    for s in &sentences {
        for pair in replacements_named(s, &path_by_name)? {
            if !c
                .supersedes
                .iter()
                .any(|p| py_eq(&p.0, &pair.0) && py_eq(&p.1, &pair.1))
            {
                c.supersedes.push(pair);
            }
        }
    }
    Ok(c)
}

/// One handed note in a session's `injection_uptake` event.
#[derive(Debug, Clone, PartialEq)]
pub struct NoteEntry {
    pub note: Value,
    pub used: bool,
    pub handed_ts: Value,
}

/// `uptake_core.note_detail` — `(entries, handed)`, used ones first, at most [`NOTE_DETAIL_CAP`].
pub fn note_detail(
    records: &[Value],
    transcript_text: &str,
) -> Result<(Vec<NoteEntry>, usize), Crash> {
    let used = consumption_detail(records, transcript_text)?.used;
    let mut handed_at: Vec<(Value, Value)> = Vec::new();
    for record in records {
        let record = object(record)?;
        for hit in list(record, "hits")? {
            let path = note_path(object(hit)?);
            path_key(&path)?;
            if !handed_at.iter().any(|(p, _)| py_eq(p, &path)) {
                handed_at.push((path, record.get("ts").cloned().unwrap_or(Value::Null)));
            }
        }
    }
    let mut entries: Vec<NoteEntry> = handed_at
        .into_iter()
        .map(|(note, ts)| NoteEntry {
            used: py_has(&used, &note),
            note,
            handed_ts: ts,
        })
        .collect();
    let handed = entries.len();
    entries.sort_by_key(|e| !e.used);
    entries.truncate(NOTE_DETAIL_CAP);
    Ok((entries, handed))
}

/// `note_ref.note_fields` — the `note` and `note_reach` event attributes for one note value.
pub fn note_fields(value: &str) -> Result<(String, &'static str), Crash> {
    match rx(&WIKI_NOTE)?.captures(value) {
        Some(c) => {
            let dir = c.name("dir").map_or("", |m| m.as_str());
            let digits = &c["digits"];
            Ok((format!("{dir}wiki-{digits:0>11}.md"), "reachable"))
        }
        None => Ok((value.to_owned(), "unreachable")),
    }
}

// ───────────────────────── the ledger: read and prune ─────────────────────────

/// `uptake_core.load_records` — this session's rows, oldest first; a missing file is no rows, an
/// unreadable line is skipped, and a row that is not an object stops the read the way Python's
/// `row.get` does.
pub fn load_records(env: &Env, session_id: &str) -> Result<Vec<Value>, Crash> {
    let Ok(bytes) = std::fs::read(ledger::path(env)) else {
        return Ok(Vec::new());
    };
    let text = String::from_utf8(bytes).map_err(|e| Crash(format!("UnicodeDecodeError: {e}")))?;
    let mut out = Vec::new();
    for line in crate::ledger_probe::file_lines(&text) {
        let line = strip(&line);
        if line.is_empty() {
            continue;
        }
        let Some(row) = parse_line(line) else {
            continue;
        };
        let obj = object(&row)?;
        if obj.get("session_id").and_then(Value::as_str) == Some(session_id) {
            out.push(row);
        }
    }
    Ok(out)
}

/// Lines as `readlines()` returns them in text mode: terminators folded to `\n`, kept.
fn readlines(text: &str) -> Vec<String> {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    unified.split_inclusive('\n').map(str::to_owned).collect()
}

fn numeric(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

/// What `prune_session` took out of the ledger besides the session itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pruned {
    pub ok: bool,
    pub aged_sessions: usize,
    pub aged_rows: usize,
}

/// `uptake_core.prune_session` — drop this session's rows and the rows of sessions whose newest
/// row is older than [`LEDGER_MAX_AGE_DAYS`], reading and rewriting through one locked handle.
pub fn prune_session(env: &Env, session_id: &str, now: f64) -> Result<Pruned, Crash> {
    let failed = Pruned::default();
    let Ok(mut file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(ledger::path(env))
    else {
        return Ok(failed);
    };
    if file.lock().is_err() {
        return Ok(failed);
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Ok(failed);
    }
    let text = String::from_utf8(bytes).map_err(|e| Crash(format!("UnicodeDecodeError: {e}")))?;
    #[allow(clippy::cast_precision_loss)]
    let cutoff = now - (LEDGER_MAX_AGE_DAYS * 86400) as f64;
    // (line, session key, whether the row has a session at all)
    let mut parsed: Vec<(String, Option<String>)> = Vec::new();
    let mut newest: HashMap<String, f64> = HashMap::new();
    for line in readlines(&text) {
        let Some(row) = parse_line(&line) else {
            parsed.push((line, None));
            continue;
        };
        let obj = object(&row)?;
        let sid = match obj.get("session_id") {
            None | Some(Value::Null) => None,
            Some(Value::Array(_) | Value::Object(_)) => {
                return Err(Crash("TypeError: unhashable type".to_owned()));
            }
            Some(v) => Some(v.to_string()),
        };
        if let (Some(key), Some(ts)) = (&sid, obj.get("ts").and_then(numeric)) {
            let slot = newest.entry(key.clone()).or_insert(ts);
            if ts > *slot {
                *slot = ts;
            }
        }
        parsed.push((line, sid));
    }
    let own = Value::String(session_id.to_owned()).to_string();
    let mut kept = String::new();
    let mut aged: HashSet<String> = HashSet::new();
    let mut aged_rows = 0usize;
    for (line, sid) in &parsed {
        let Some(sid) = sid else {
            kept.push_str(line);
            continue;
        };
        if *sid == own {
            continue;
        }
        if newest.get(sid).is_some_and(|last| *last < cutoff) {
            aged.insert(sid.clone());
            aged_rows += 1;
            continue;
        }
        kept.push_str(line);
    }
    let rewrite = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| file.set_len(0))
        .and_then(|()| file.write_all(kept.as_bytes()))
        .and_then(|()| file.flush());
    if rewrite.is_err() {
        return Ok(failed);
    }
    Ok(Pruned {
        ok: true,
        aged_sessions: aged.len(),
        aged_rows,
    })
}

// ───────────────────────── writing it down: the SessionEnd measurement ─────────────────────────

fn count(n: usize) -> Value {
    json!(i64::try_from(n).unwrap_or(i64::MAX))
}

/// `distill_core.write_consumption_to_graph` — hand the graph what the session did with its notes;
/// a failed write leaves one stderr line and no `verdict_proposed` rows.
async fn write_consumption(
    env: &Env,
    session_id: &str,
    records: &[Value],
    transcript_text: &str,
    out: &mut Outcome,
) -> Result<(), Crash> {
    if events::sink_mode(env) == "spool" {
        return Ok(());
    }
    let detail = consumption_detail(records, transcript_text)?;
    if detail.used.is_empty() && detail.contested.is_empty() && detail.supersedes.is_empty() {
        return Ok(());
    }
    let observed_at = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string();
    let to_arr = |items: &[Value]| {
        super::pyfmt::J::Arr(items.iter().map(super::pyfmt::J::from_value).collect())
    };
    let mut body = vec![
        ("session_id", super::pyfmt::J::str(session_id)),
        ("observed_at", super::pyfmt::J::str(&observed_at)),
        ("judge", super::pyfmt::J::str("inferred")),
        ("used", to_arr(&detail.used)),
        ("contested", to_arr(&detail.contested)),
    ];
    if !detail.supersedes.is_empty() {
        body.push((
            "supersedes",
            super::pyfmt::J::Arr(
                detail
                    .supersedes
                    .iter()
                    .map(|(n, o)| {
                        super::pyfmt::J::Arr(vec![
                            super::pyfmt::J::from_value(n),
                            super::pyfmt::J::from_value(o),
                        ])
                    })
                    .collect(),
            ),
        ));
    }
    let payload = super::pyfmt::J::Obj(body.into_iter().map(|(k, v)| (k.to_owned(), v)).collect());
    let client = super::engine::Client::new(&env.door_url(), std::time::Duration::from_secs(10), 1)
        .map_err(|f| Crash(f.to_string()))?;
    if let Err(failure) = client.post("/consumption", &payload).await {
        out.warn(&format!(
            "[distill-session] consumption write failed: {failure}"
        ));
        return Ok(());
    }
    for (kind, notes) in [("used", &detail.used), ("contested", &detail.contested)] {
        for note in notes {
            let Value::String(text) = note else {
                out.warn(&format!(
                    "[distill-session] verdict_proposed event failed: expected string or bytes-like object, got '{}'",
                    py_type(note)
                ));
                continue;
            };
            let (path, reach) = note_fields(text)?;
            let reason = detail
                .reasons
                .get(&(kind, text.clone()))
                .cloned()
                .unwrap_or_default();
            let fields = [
                ("session_id", json!(session_id)),
                ("note", json!(path)),
                ("note_reach", json!(reach)),
                ("kind", json!(kind)),
                ("judge", json!("inferred")),
                ("reason", json!(reason)),
            ];
            if let Err(e) =
                events::append(env, "distill", "verdict_proposed", "ok", &fields, out).await
            {
                out.warn(&format!(
                    "[distill-session] verdict_proposed event failed: {e}"
                ));
            }
        }
    }
    Ok(())
}

/// `distill_core.log_uptake_event` — record whether the agent used what was injected into this
/// session. Never costs the session its note: whatever goes wrong is one stderr line.
pub async fn log_uptake_event(
    env: &Env,
    session_id: &str,
    repo: &str,
    transcript_text: &str,
    agent: &str,
    distill_skipped: bool,
    out: &mut Outcome,
) {
    if let Err(e) = measure(
        env,
        session_id,
        repo,
        transcript_text,
        agent,
        distill_skipped,
        out,
    )
    .await
    {
        out.warn(&format!("[distill-session] uptake measurement failed: {e}"));
    }
}

async fn measure(
    env: &Env,
    session_id: &str,
    repo: &str,
    transcript_text: &str,
    agent: &str,
    distill_skipped: bool,
    out: &mut Outcome,
) -> Result<(), Crash> {
    let records = load_records(env, session_id)?;
    events::try_append(
        env,
        "recall-uptake",
        "session_end",
        "ok",
        &[
            ("session_id", json!(session_id)),
            ("repo", json!(repo)),
            ("agent", json!(agent)),
            ("injected_prompts", count(records.len())),
            ("distill_skipped", json!(distill_skipped)),
        ],
        out,
    )
    .await;
    if records.is_empty() {
        return Ok(());
    }
    let uptake = session_uptake(&records, transcript_text)?;
    let (notes, handed) = note_detail(&records, transcript_text)?;
    let notes: Vec<Value> = notes
        .into_iter()
        .map(|n| json!({"note": n.note, "used": n.used, "handed_ts": n.handed_ts}))
        .collect();
    events::try_append(
        env,
        "recall-uptake",
        "injection_uptake",
        "ok",
        &[
            ("session_id", json!(session_id)),
            ("repo", json!(repo)),
            ("agent", json!(agent)),
            ("used_hits", json!(uptake.used_hits)),
            ("total_hits", json!(uptake.total_hits)),
            ("used_prompts", json!(uptake.used_prompts)),
            ("total_prompts", json!(uptake.total_prompts)),
            ("used_controls", json!(uptake.used_controls)),
            ("total_controls", json!(uptake.total_controls)),
            ("used_control_prompts", json!(uptake.used_control_prompts)),
            ("notes", Value::Array(notes)),
            ("notes_handed", count(handed)),
        ],
        out,
    )
    .await;
    write_consumption(env, session_id, &records, transcript_text, out).await?;
    #[allow(clippy::cast_precision_loss)]
    let now = chrono::Utc::now().timestamp_micros() as f64 / 1e6;
    let pruned = prune_session(env, session_id, now)?;
    if pruned.aged_sessions > 0 {
        events::try_append(
            env,
            "recall-uptake",
            "injection_unreported",
            "ok",
            &[
                ("session_id", json!(session_id)),
                ("repo", json!(repo)),
                ("agent", json!(agent)),
                ("aged_sessions", count(pruned.aged_sessions)),
                ("aged_rows", count(pruned.aged_rows)),
            ],
            out,
        )
        .await;
    }
    Ok(())
}

// ───────────────────────── the probes: can the scorer see a use ─────────────────────────

/// `uptake_core.sensitivity_probe` — `(ok, reason)`; `None` when nothing could be probed with.
pub fn sensitivity_probe(records: &[Value]) -> Result<(Option<bool>, String), Crash> {
    for record in records {
        let record = object(record)?;
        let prompt = prompt_set(record)?;
        for hit in list(record, "hits")? {
            let hit_obj = object(hit)?;
            for phrase in list(hit_obj, "phrases")? {
                let phrase = text_value(phrase)?;
                let ws = words(phrase);
                if ws.is_empty() || ws.iter().any(|w| prompt.contains(w.as_str())) {
                    continue;
                }
                let src = match text_or_empty(hit_obj, "src")? {
                    "" => "?",
                    s => s,
                };
                let mut probe = record.clone();
                probe.insert("controls".to_owned(), json!([]));
                probe.insert("hits".to_owned(), json!([hit]));
                let result =
                    session_uptake(&[Value::Object(probe)], &format!("[assistant] {phrase}"))?;
                if result.used_prompts >= 1 {
                    return Ok((Some(true), format!("phrase from {src} was detected")));
                }
                return Ok((
                    Some(false),
                    format!(
                        "a phrase injected from {src} was handed back verbatim and the scorer did not count it — the detector is blind, so a zero rate is not evidence about the channel"
                    ),
                ));
            }
        }
    }
    Ok((
        None,
        "no ledger record carries a phrase outside its own prompt — nothing to probe with"
            .to_owned(),
    ))
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `uptake_core.pipeline_probe` — the same probe asked through the transcript reader.
pub fn pipeline_probe(
    env: &Env,
    records: &[Value],
    transcript_path: &str,
) -> Result<(Option<bool>, String), Crash> {
    if transcript_path.is_empty() || !std::path::Path::new(transcript_path).exists() {
        return Ok((
            None,
            "no transcript to read — the pipeline cannot be probed without one".to_owned(),
        ));
    }
    let name = base_name(transcript_path);
    let body = match super::transcript::extract(
        transcript_path,
        super::transcript::format_of(transcript_path),
        env,
    ) {
        Ok(read) => read.text,
        Err(failure) if is_read_failure(&failure) => {
            return Ok((
                Some(false),
                format!("transcript.extract failed on {name}: {failure}"),
            ));
        }
        Err(other) => return Err(other),
    };
    if !has_turn_marker(&body)? {
        return Ok((
            Some(false),
            format!(
                "{name} read back with no turn markers at all — the reader and the turn splitter disagree, so every uptake score over it is 0 for a reason that has nothing to do with the channel"
            ),
        ));
    }
    if assistant_text(&body)?.is_empty() {
        return Ok((
            None,
            format!(
                "{name} has no assistant turns — nothing to probe with, which is not the same as a probe that failed"
            ),
        ));
    }
    for record in records {
        let record = object(record)?;
        let prompt = prompt_set(record)?;
        for hit in list(record, "hits")? {
            let hit_obj = object(hit)?;
            for phrase in list(hit_obj, "phrases")? {
                let phrase = text_value(phrase)?;
                let ws = words(phrase);
                if ws.is_empty() || ws.iter().any(|w| prompt.contains(w.as_str())) {
                    continue;
                }
                let src = match text_or_empty(hit_obj, "src")? {
                    "" => "?",
                    s => s,
                };
                let mut probe = record.clone();
                probe.insert("controls".to_owned(), json!([]));
                probe.insert("hits".to_owned(), json!([hit]));
                let result = session_uptake(
                    &[Value::Object(probe)],
                    &format!("{body}\n[assistant] {phrase}"),
                )?;
                if result.used_prompts >= 1 {
                    return Ok((
                        Some(true),
                        format!("phrase from {src} survived {name} → extract → scorer"),
                    ));
                }
                return Ok((
                    Some(false),
                    format!(
                        "a phrase from {src} was appended to a real transcript and did not survive the read — the pipeline loses uses the detector can match"
                    ),
                ));
            }
        }
    }
    Ok((
        None,
        "no ledger record carries a phrase outside its own prompt — nothing to probe with"
            .to_owned(),
    ))
}

/// `verdict_core.self_check_verdict`.
#[must_use]
pub fn self_check_verdict(cross_rate: f64, treatment_rate: Option<f64>) -> Option<bool> {
    match treatment_rate {
        Some(t) if t > 0.0 => Some(cross_rate / t <= SELF_CHECK_MAX_RATIO),
        _ => None,
    }
}

/// `((cross_used, cross_total), (own_used, own_total))` of `uptake_core.cross_session_rate`.
pub type CrossRates = ((i64, i64), (i64, i64));

/// `uptake_core.cross_session_rate` — each of the first `limit` sessions (by id) scored against
/// the next session's hits, and against its own in the same pass.
pub fn cross_session_rate(
    by_session: &[(String, Vec<Value>)],
    transcript_for: &dyn Fn(&str) -> String,
    limit: usize,
) -> Result<CrossRates, Crash> {
    let mut sessions: Vec<&(String, Vec<Value>)> = by_session.iter().collect();
    sessions.sort_by(|a, b| a.0.cmp(&b.0));
    sessions.truncate(limit);
    if sessions.len() < 2 {
        return Ok(((0, 0), (0, 0)));
    }
    let (mut used, mut total, mut own_used, mut own_total) = (0, 0, 0, 0);
    for (index, (sid, rows)) in sessions.iter().enumerate() {
        let other = &sessions[(index + 1) % sessions.len()].1;
        let text = transcript_for(sid);
        if text.is_empty() {
            continue;
        }
        let blob = padded(&words(&assistant_text(&text)?).join(" "));
        for (records, used_n, total_n) in [
            (other, &mut used, &mut total),
            (rows, &mut own_used, &mut own_total),
        ] {
            for record in records {
                let record = object(record)?;
                let mut prompt = None;
                for hit in list(record, "hits")? {
                    *total_n += 1;
                    let prompt = prompt_once(&mut prompt, record)?;
                    if hit_was_used(object(hit)?, &blob, prompt)? {
                        *used_n += 1;
                    }
                }
            }
        }
    }
    Ok(((used, total), (own_used, own_total)))
}

/// Ledger rows grouped by session id, sessions in order of first appearance.
pub type SessionRows = Vec<(String, Vec<Value>)>;

/// The rows of a ledger file grouped by session, sessions in order of first appearance.
/// `Err` is what Python raises on a row it cannot `.get` from; a missing file is `Ok(None)`.
pub fn rows_by_session(path: &str) -> Result<Option<SessionRows>, Crash> {
    let Some(text) = read_ledger(path)? else {
        return Ok(None);
    };
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    for line in crate::ledger_probe::file_lines(&text) {
        let line = strip(&line);
        if line.is_empty() {
            continue;
        }
        let Some(record) = parse_line(line) else {
            continue;
        };
        let obj = object(&record)?;
        let sid = match obj.get("session_id") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(v) if !truthy(v) => continue,
            None => continue,
            Some(_) => return Err(Crash("TypeError: session_id is not text".to_owned())),
        };
        match groups.iter_mut().find(|(s, _)| *s == sid) {
            Some((_, rows)) => rows.push(record),
            None => groups.push((sid, vec![record])),
        }
    }
    Ok(Some(groups))
}

/// The ledger's text: `None` where Python's `open` raises `OSError`, an error where decoding does.
fn read_ledger(path: &str) -> Result<Option<String>, Crash> {
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(None);
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|e| Crash(format!("UnicodeDecodeError: {e}")))
}

/// Every line of a ledger as parsed rows (`Ok(None)` for a missing file), unreadable lines left out.
pub fn all_rows(path: &str) -> Result<Option<Vec<Value>>, Crash> {
    let Some(text) = read_ledger(path)? else {
        return Ok(None);
    };
    let mut rows = Vec::new();
    for line in crate::ledger_probe::file_lines(&text) {
        let line = strip(&line);
        if line.is_empty() {
            continue;
        }
        if let Some(v) = parse_line(line) {
            rows.push(v);
        }
    }
    Ok(Some(rows))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn record(src: &str, phrase: &str) -> Value {
        json!({"session_id": "s", "ts": 1.0, "prompt_words": [], "controls": [],
               "hits": [{"src": src, "path": format!("/vault/wiki/{src}"), "phrases": [phrase]}]})
    }

    #[test]
    fn a_phrase_the_assistant_says_counts_and_one_in_a_user_turn_does_not() {
        let r = record(
            "wiki-1603.md",
            "alpha beta gamma delta epsilon zeta eta theta",
        );
        let said =
            "[user] hi\n[assistant] we use alpha beta gamma delta epsilon zeta eta theta here";
        assert_eq!(
            session_uptake(std::slice::from_ref(&r), said)
                .unwrap()
                .used_prompts,
            1
        );
        let quoted = "[user] alpha beta gamma delta epsilon zeta eta theta\n[assistant] ok";
        assert_eq!(session_uptake(&[r], quoted).unwrap().used_prompts, 0);
    }

    /// What the user's own prompt already said is not a use of the injection, whether it is a
    /// stored phrase or the source's name (`prompt_words` of the ledger row).
    #[test]
    fn what_the_prompt_already_said_is_not_a_use() {
        let phrase = "alpha beta gamma delta epsilon zeta eta theta";
        let said = format!("[user] hi\n[assistant] see wiki-1603 and {phrase} here");
        let with_prompt = |words: &[&str]| {
            json!({"session_id": "s", "ts": 1.0, "prompt_words": words, "controls": [],
                   "hits": [{"src": "wiki-1603.md", "path": "/v/wiki-1603.md", "phrases": [phrase]}]})
        };
        let used = |r: Value| session_uptake(&[r], &said).unwrap().used_prompts;
        assert_eq!(used(with_prompt(&[])), 1, "control: nothing in the prompt");
        let both: Vec<&str> = phrase.split(' ').chain(["wiki-1603"]).collect();
        assert_eq!(
            used(with_prompt(&both)),
            0,
            "name and phrase both in the prompt"
        );
        let name_only = used(json!({"session_id": "s", "ts": 1.0,
            "prompt_words": ["wiki-1603"], "controls": [],
            "hits": [{"src": "wiki-1603.md", "path": "/v/wiki-1603.md", "phrases": []}]}));
        assert_eq!(name_only, 0, "the source name alone, said in the prompt");
        let phrase_only = used(json!({"session_id": "s", "ts": 1.0,
            "prompt_words": phrase.split(' ').collect::<Vec<_>>(), "controls": [],
            "hits": [{"src": "other-9.md", "path": "/v/other-9.md", "phrases": [phrase]}]}));
        assert_eq!(
            phrase_only, 0,
            "the stored phrase alone, said in the prompt"
        );
    }

    #[test]
    fn a_note_id_is_zero_filled_to_eleven_digits() {
        assert_eq!(
            note_fields("/vault/wiki/wiki-1603.md").unwrap(),
            ("/vault/wiki/wiki-00000001603.md".to_owned(), "reachable")
        );
        assert_eq!(note_fields("notes.md").unwrap().1, "unreachable");
    }
}
