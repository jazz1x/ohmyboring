//! The uptake scorer (`agents/shared/uptake_core.py`): did the agent use what the recall hook
//! injected, read off the injection ledger and the session's transcript.
//!
//! The rules are frozen by `docs/PRD.md` §2 and are copied, not improved: the same phrase windows,
//! the same word boundaries, the same caps. The constants below carry the Python names so that
//! `tests/doctor_probe.rs` can read the Python source and fail when the two drift apart — until
//! the Python scorer is deleted there are two copies of the yardstick.
//!
//! The ledger is read as its writers write it (`ledger::injection_record`,
//! `uptake_core.injection_record`), by type, in one place: [`Record`] and [`Hit`]. A record whose
//! own fields are of another type is left out of the scoring, and so is a hit whose fields are;
//! both are counted ([`Skipped`]) and the caller says how many on stderr. Nothing here imitates
//! what Python does with a value its writers never write (C-PORT-S8-1, owner 12-13): equal answers
//! are asked for inside the writers' schema only. Pruning looks at age and session and nothing
//! else, so what the scorer left out stays in the file byte for byte.

use super::events;
use super::ledger::{self, words};
use super::pyfmt::{collapse, is_py_space, strip};
use super::transcript::{Json, is_read_failure, parse_line, read_json};
use super::{Crash, Env, Outcome};
use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Number, Value, json};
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

pub(crate) fn py_regex(pattern: &str, ignore_case: bool) -> Result<FancyRegex, fancy_regex::Error> {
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

/// One injected note of a ledger row: `ledger::fingerprints`, `uptake_core._fingerprints`. The
/// claim counts the writers also put there are not read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Hit {
    pub src: String,
    /// Rows older than the field have none.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub phrases: Vec<String>,
}

/// One row of the ledger: `ledger::injection_record`, `uptake_core.injection_record`.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub session_id: String,
    pub ts: Option<Number>,
    pub prompt_words: Vec<String>,
    pub hits: Vec<Hit>,
    pub controls: Vec<Hit>,
}

/// A row as the file has it, before its hits are read one by one: a bad hit must cost the hit,
/// not the row.
#[derive(Deserialize)]
struct RawRecord {
    session_id: String,
    #[serde(default)]
    ts: Option<Number>,
    #[serde(default)]
    prompt_words: Vec<String>,
    #[serde(default)]
    hits: Vec<Value>,
    #[serde(default)]
    controls: Vec<Value>,
}

/// What the scorer left out because the writers do not write it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Skipped {
    /// Lines serde refuses for any reason but a write cut off at its end (garbage, `NaN`,
    /// `Infinity`, a lone surrogate escape, `1e999`), lines that are JSON and are not a record, and
    /// records with a field of another type.
    pub records: usize,
    /// Hits with a field of another type, inside records that were kept.
    pub hits: usize,
}

impl Skipped {
    fn add(&mut self, other: Self) {
        self.records += other.records;
        self.hits += other.hits;
    }

    /// The one stderr line, or nothing when nothing was left out.
    #[must_use]
    pub fn line(self, tag: &str) -> Option<String> {
        (self.records + self.hits > 0).then(|| {
            format!(
                "[{tag}] ledger: left out {} record(s) and {} hit(s) outside the schema the writers use",
                self.records, self.hits
            )
        })
    }
}

/// What reading one ledger line gave.
enum Row {
    Record(Record, Skipped),
    /// A line that is not a record: counted.
    Outside,
    /// A torn write, as Python skips it, or a row of another session: not counted.
    Ignored,
}

/// The boundary: a ledger line becomes a [`Record`] or is left out, and which is decided here and
/// nowhere else. `session` limits the read to the rows that name that session.
fn read_row(line: &str, session: Option<&str>) -> Row {
    let value = match read_json(line) {
        Json::Value(v) => v,
        Json::Torn => return Row::Ignored,
        Json::Unreadable => return Row::Outside,
    };
    let Some(row) = value.as_object() else {
        return Row::Outside;
    };
    if let Some(want) = session
        && row.get("session_id").and_then(Value::as_str) != Some(want)
    {
        return Row::Ignored;
    }
    let Ok(raw) = serde_json::from_value::<RawRecord>(value) else {
        return Row::Outside;
    };
    let mut skipped = Skipped::default();
    let mut hits_of = |items: Vec<Value>| -> Vec<Hit> {
        let mut kept = Vec::new();
        for item in items {
            match serde_json::from_value::<Hit>(item) {
                Ok(hit) => kept.push(hit),
                Err(_) => skipped.hits += 1,
            }
        }
        kept
    };
    let hits = hits_of(raw.hits);
    let controls = hits_of(raw.controls);
    Row::Record(
        Record {
            session_id: raw.session_id,
            ts: raw.ts,
            prompt_words: raw.prompt_words,
            hits,
            controls,
        },
        skipped,
    )
}

/// `uptake_core.hit_was_used` — the assistant echoed the hit's source name or one of its phrases,
/// and the user had not already said it.
fn hit_was_used(hit: &Hit, assistant_padded: &str, prompt_padded: &str) -> Result<bool, Crash> {
    for name in source_names(&hit.src)? {
        if contains(assistant_padded, &name) && !contains(prompt_padded, &name) {
            return Ok(true);
        }
    }
    for stored in &hit.phrases {
        let phrase = words(stored).join(" ");
        if contains(assistant_padded, &phrase) && !contains(prompt_padded, &phrase) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `" ".join(record["prompt_words"])`, padded.
fn prompt_blob(record: &Record) -> String {
    padded(&record.prompt_words.join(" "))
}

/// The row [`sensitivity_probe`] and [`pipeline_probe`] ask the scorer about: one hit, no controls.
fn probe_of(record: &Record, hit: &Hit) -> Record {
    Record {
        hits: vec![hit.clone()],
        controls: Vec::new(),
        ..record.clone()
    }
}

/// `uptake_core.session_uptake`.
pub fn session_uptake(records: &[Record], transcript_text: &str) -> Result<Uptake, Crash> {
    let assistant = padded(&words(&assistant_text(transcript_text)?).join(" "));
    let mut u = Uptake::default();
    for record in records {
        let prompt = prompt_blob(record);
        u.total_hits += i64::try_from(record.hits.len()).unwrap_or(i64::MAX);
        let mut used_here = 0;
        for h in &record.hits {
            if hit_was_used(h, &assistant, &prompt)? {
                used_here += 1;
            }
        }
        u.used_hits += used_here;
        if used_here > 0 {
            u.used_prompts += 1;
        }
        u.total_controls += i64::try_from(record.controls.len()).unwrap_or(i64::MAX);
        let mut used_control_here = 0;
        for c in &record.controls {
            if hit_was_used(c, &assistant, &prompt)? {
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
    path_by_name: &HashMap<String, String>,
) -> Result<Vec<(String, String)>, Crash> {
    let mut out = Vec::new();
    for form in rx(&SUPERSEDES)? {
        for m in form.captures_iter(sentence) {
            let m = m.map_err(|e| regex_failed(&e))?;
            let newer = m.name("newer").and_then(|g| path_by_name.get(g.as_str()));
            let older = m.name("older").and_then(|g| path_by_name.get(g.as_str()));
            if let (Some(newer), Some(older)) = (newer, older)
                && !newer.is_empty()
                && !older.is_empty()
                && newer != older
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
fn note_path(hit: &Hit) -> String {
    match hit.path.as_deref() {
        Some(path) if !path.is_empty() => path.to_owned(),
        _ => format!("/vault/wiki/{}", hit.src),
    }
}

/// What a session did with the notes it was handed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Consumption {
    pub used: Vec<String>,
    pub contested: Vec<String>,
    pub supersedes: Vec<(String, String)>,
    /// `(kind, note path)` → the assistant sentence that carried the mark.
    pub reasons: HashMap<(&'static str, String), String>,
}

fn echoing_sentences(
    raw: &[String],
    normalized: &[String],
    hit: &Hit,
    names: &[String],
) -> Vec<String> {
    let padded_normal: Vec<String> = normalized.iter().map(|s| padded(s)).collect();
    let by_name: Vec<String> = raw
        .iter()
        .zip(&padded_normal)
        .filter(|(_, n)| names.iter().any(|name| contains(n, name)))
        .map(|(r, _)| reason_text(r))
        .collect();
    if !by_name.is_empty() {
        return by_name;
    }
    let phrases: Vec<String> = hit.phrases.iter().map(|p| words(p).join(" ")).collect();
    raw.iter()
        .zip(&padded_normal)
        .filter(|(_, n)| phrases.iter().any(|p| contains(n, p)))
        .map(|(r, _)| reason_text(r))
        .collect()
}

/// `uptake_core.consumption_detail`.
pub fn consumption_detail(records: &[Record], transcript_text: &str) -> Result<Consumption, Crash> {
    let text = assistant_text(transcript_text)?;
    let blob = padded(&words(&text).join(" "));
    let raw_sentences: Vec<String> = rx(&SENTENCE)?
        .split(&text)
        .map(|s| strip(s).to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let sentences: Vec<String> = raw_sentences.iter().map(|s| words(s).join(" ")).collect();
    let mut path_by_name: HashMap<String, String> = HashMap::new();
    let mut c = Consumption::default();
    for record in records {
        let prompt = prompt_blob(record);
        for hit in &record.hits {
            let path = note_path(hit);
            let names = source_names(&hit.src)?;
            for n in &names {
                path_by_name
                    .entry(n.clone())
                    .or_insert_with(|| path.clone());
            }
            if hit_was_used(hit, &blob, &prompt)? && !c.used.contains(&path) {
                let echoes = echoing_sentences(&raw_sentences, &sentences, hit, &names);
                let mut in_work = Vec::new();
                for e in &echoes {
                    if !is_recorded_sentence(e)? {
                        in_work.push(e.clone());
                    }
                }
                if !in_work.is_empty() || echoes.is_empty() {
                    c.used.push(path.clone());
                    c.reasons.insert(
                        ("used", path.clone()),
                        in_work.first().cloned().unwrap_or_default(),
                    );
                }
            }
            if !c.contested.contains(&path)
                && let Some(i) = sentences.iter().position(|s| argued_with(s, &names))
            {
                c.contested.push(path.clone());
                c.reasons
                    .insert(("contested", path.clone()), reason_text(&raw_sentences[i]));
            }
        }
    }
    for s in &sentences {
        for pair in replacements_named(s, &path_by_name)? {
            if !c.supersedes.contains(&pair) {
                c.supersedes.push(pair);
            }
        }
    }
    Ok(c)
}

/// One handed note in a session's `injection_uptake` event.
#[derive(Debug, Clone, PartialEq)]
pub struct NoteEntry {
    pub note: String,
    pub used: bool,
    pub handed_ts: Value,
}

/// `uptake_core.note_detail` — `(entries, handed)`, used ones first, at most [`NOTE_DETAIL_CAP`].
pub fn note_detail(
    records: &[Record],
    transcript_text: &str,
) -> Result<(Vec<NoteEntry>, usize), Crash> {
    let used = consumption_detail(records, transcript_text)?.used;
    let mut handed_at: Vec<(String, Value)> = Vec::new();
    for record in records {
        for hit in &record.hits {
            let path = note_path(hit);
            if !handed_at.iter().any(|(p, _)| *p == path) {
                let ts = record.ts.clone().map_or(Value::Null, Value::Number);
                handed_at.push((path, ts));
            }
        }
    }
    let mut entries: Vec<NoteEntry> = handed_at
        .into_iter()
        .map(|(note, ts)| NoteEntry {
            used: used.contains(&note),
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

/// `uptake_core.load_records` — this session's rows, oldest first, and what was left out; a
/// missing file is no rows and a torn line is skipped.
pub fn load_records(env: &Env, session_id: &str) -> Result<(Vec<Record>, Skipped), Crash> {
    let Ok(bytes) = std::fs::read(ledger::path(env)) else {
        return Ok((Vec::new(), Skipped::default()));
    };
    let text = String::from_utf8(bytes).map_err(|e| Crash(format!("UnicodeDecodeError: {e}")))?;
    Ok(read_rows(&text, Some(session_id)))
}

/// The lines of a ledger through [`read_row`]: the records, and what was left out.
fn read_rows(text: &str, session: Option<&str>) -> (Vec<Record>, Skipped) {
    let mut records = Vec::new();
    let mut skipped = Skipped::default();
    for line in crate::ledger_probe::file_lines(text) {
        let line = strip(&line);
        if line.is_empty() {
            continue;
        }
        match read_row(line, session) {
            Row::Record(record, left_out) => {
                records.push(record);
                skipped.add(left_out);
            }
            Row::Outside => skipped.records += 1,
            Row::Ignored => {}
        }
    }
    (records, skipped)
}

/// Lines as `readlines()` returns them in text mode: terminators folded to `\n`, kept.
fn readlines(text: &str) -> Vec<String> {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    unified.split_inclusive('\n').map(str::to_owned).collect()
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
/// A line that does not name its session as text, or whose `ts` is not a number, is no session's
/// and no age's: it stays, byte for byte.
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
    // (line, the session it names)
    let mut parsed: Vec<(String, Option<String>)> = Vec::new();
    let mut newest: HashMap<String, f64> = HashMap::new();
    for line in readlines(&text) {
        let Some(row) = parse_line(&line) else {
            parsed.push((line, None));
            continue;
        };
        let sid = row
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let (Some(key), Some(ts)) = (&sid, row.get("ts").and_then(Value::as_f64)) {
            let slot = newest.entry(key.clone()).or_insert(ts);
            if ts > *slot {
                *slot = ts;
            }
        }
        parsed.push((line, sid));
    }
    let mut kept = String::new();
    let mut aged: HashSet<String> = HashSet::new();
    let mut aged_rows = 0usize;
    for (line, sid) in &parsed {
        let Some(sid) = sid else {
            kept.push_str(line);
            continue;
        };
        if sid == session_id {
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
    records: &[Record],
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
    let to_arr =
        |items: &[String]| super::pyfmt::J::Arr(items.iter().map(super::pyfmt::J::str).collect());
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
                        super::pyfmt::J::Arr(vec![super::pyfmt::J::str(n), super::pyfmt::J::str(o)])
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
            let (path, reach) = note_fields(note)?;
            let reason = detail
                .reasons
                .get(&(kind, note.clone()))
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
    let (records, skipped) = load_records(env, session_id)?;
    if let Some(line) = skipped.line("distill-session") {
        out.warn(&line);
    }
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
pub fn sensitivity_probe(records: &[Record]) -> Result<(Option<bool>, String), Crash> {
    for record in records {
        let prompt: HashSet<&str> = record.prompt_words.iter().map(String::as_str).collect();
        for hit in &record.hits {
            for phrase in &hit.phrases {
                let ws = words(phrase);
                if ws.is_empty() || ws.iter().any(|w| prompt.contains(w.as_str())) {
                    continue;
                }
                let src = if hit.src.is_empty() { "?" } else { &hit.src };
                let probe = probe_of(record, hit);
                let result = session_uptake(&[probe], &format!("[assistant] {phrase}"))?;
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
    records: &[Record],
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
        let prompt: HashSet<&str> = record.prompt_words.iter().map(String::as_str).collect();
        for hit in &record.hits {
            for phrase in &hit.phrases {
                let ws = words(phrase);
                if ws.is_empty() || ws.iter().any(|w| prompt.contains(w.as_str())) {
                    continue;
                }
                let src = if hit.src.is_empty() { "?" } else { &hit.src };
                let probe = probe_of(record, hit);
                let result = session_uptake(&[probe], &format!("{body}\n[assistant] {phrase}"))?;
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
    by_session: &[(String, Vec<Record>)],
    transcript_for: &dyn Fn(&str) -> String,
    limit: usize,
) -> Result<CrossRates, Crash> {
    let mut sessions: Vec<&(String, Vec<Record>)> = by_session.iter().collect();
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
                let prompt = prompt_blob(record);
                for hit in &record.hits {
                    *total_n += 1;
                    if hit_was_used(hit, &blob, &prompt)? {
                        *used_n += 1;
                    }
                }
            }
        }
    }
    Ok(((used, total), (own_used, own_total)))
}

/// Ledger rows grouped by session id, sessions in order of first appearance.
pub type SessionRows = Vec<(String, Vec<Record>)>;

/// The rows of a ledger file grouped by session, sessions in order of first appearance, and what
/// was left out; a missing file is `Ok(None)`.
pub fn rows_by_session(path: &str) -> Result<Option<(SessionRows, Skipped)>, Crash> {
    let Some((rows, skipped)) = all_rows(path)? else {
        return Ok(None);
    };
    let mut groups: SessionRows = Vec::new();
    for record in rows {
        match groups.iter_mut().find(|(s, _)| *s == record.session_id) {
            Some((_, of_session)) => of_session.push(record),
            None => groups.push((record.session_id.clone(), vec![record])),
        }
    }
    Ok(Some((groups, skipped)))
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

/// Every record of a ledger, oldest first, and what was left out (`Ok(None)` for a missing file).
pub fn all_rows(path: &str) -> Result<Option<(Vec<Record>, Skipped)>, Crash> {
    let Some(text) = read_ledger(path)? else {
        return Ok(None);
    };
    Ok(Some(read_rows(&text, None)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    /// A row through the boundary, which must keep it whole.
    fn typed(row: &Value) -> Record {
        match read_row(&row.to_string(), None) {
            Row::Record(record, skipped) => {
                assert_eq!(skipped, Skipped::default(), "{row}");
                record
            }
            _ => panic!("the boundary left out {row}"),
        }
    }

    fn record(src: &str, phrase: &str) -> Record {
        typed(
            &json!({"session_id": "s", "ts": 1.0, "prompt_words": [], "controls": [],
               "hits": [{"src": src, "path": format!("/vault/wiki/{src}"), "phrases": [phrase]}]}),
        )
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
        let used = |r: Value| session_uptake(&[typed(&r)], &said).unwrap().used_prompts;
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
