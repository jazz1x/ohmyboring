//! Reading a session transcript (`agents/shared/transcript.py`): the text the distiller and the
//! uptake scorer work from, and the timestamps that say how far a transcript is already in memory.
//!
//! The Python reader is the reference: same turns, same `[tool]` lines, same 200-character cut.
//! One difference is intended (C-PORT-S8-1 W4): a line or block Python dies on — a row that is not
//! an object, a `message` that is a string, a text block whose `text` is null, a Bash `command`
//! that is not text, a line serde cannot read but Python's `json` can (`NaN` or `Infinity`, a lone
//! surrogate escape) — is skipped and counted, so one unreadable row no longer costs the session. Every other shape Python raises on is still a [`Crash`].

use super::pyfmt::{py_prefix, py_repr_value, strip, truthy};
use super::{Crash, Env, HARNESS_PREFIXES, env_int};
use chrono::{Datelike as _, Local, NaiveDate, NaiveDateTime, TimeZone as _};
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

/// What a read produced: the text and how many unreadable lines were left out of it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Read {
    pub text: String,
    pub skipped_lines: usize,
}

/// `datetime.fromisoformat(text).timestamp()` — a stamp without an offset is local time, as in
/// Python. `None` is the `ValueError`.
#[must_use]
pub fn iso_epoch(text: &str) -> Option<f64> {
    let (naive, offset) = parse_iso(text)?;
    let micros = match offset {
        Some(secs_micros) => naive.and_utc().timestamp_micros() - secs_micros,
        None => match Local.from_local_datetime(&naive) {
            chrono::LocalResult::Single(t) => t.timestamp_micros(),
            chrono::LocalResult::Ambiguous(first, _) => first.timestamp_micros(),
            chrono::LocalResult::None => naive.and_utc().timestamp_micros(),
        },
    };
    #[allow(clippy::cast_precision_loss)]
    Some(micros as f64 / 1e6)
}

fn digits(s: &str, n: usize) -> Option<u32> {
    let part = s.get(..n)?;
    if part.bytes().all(|b| b.is_ascii_digit()) {
        part.parse().ok()
    } else {
        None
    }
}

fn parse_date(s: &str) -> Option<(NaiveDate, &str)> {
    let b = s.as_bytes();
    // YYYY-Www[-D] and YYYYWww[D]
    let week = |year: u32, rest: &str, dashed: bool| -> Option<(NaiveDate, usize)> {
        let w = digits(rest, 2)?;
        let after = &rest[2..];
        let (day, used) = if dashed {
            match after.strip_prefix('-') {
                Some(d) => (digits(d, 1)?, 4),
                None => (1, 2),
            }
        } else {
            match digits(after, 1) {
                Some(d) => (d, 3),
                None => (1, 2),
            }
        };
        let weekday = match day {
            1 => chrono::Weekday::Mon,
            2 => chrono::Weekday::Tue,
            3 => chrono::Weekday::Wed,
            4 => chrono::Weekday::Thu,
            5 => chrono::Weekday::Fri,
            6 => chrono::Weekday::Sat,
            7 => chrono::Weekday::Sun,
            _ => return None,
        };
        let date = NaiveDate::from_isoywd_opt(i32::try_from(year).ok()?, w, weekday)?;
        Some((date, used))
    };
    let year = digits(s, 4)?;
    if b.get(4) == Some(&b'-') {
        if b.get(5) == Some(&b'W') {
            let (date, used) = week(year, s.get(6..)?, true)?;
            return Some((date, s.get(6 + used..)?));
        }
        let month = digits(s.get(5..)?, 2)?;
        if b.get(7) != Some(&b'-') {
            return None;
        }
        let day = digits(s.get(8..)?, 2)?;
        let date = NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month, day)?;
        return Some((date, s.get(10..)?));
    }
    if b.get(4) == Some(&b'W') {
        let (date, used) = week(year, s.get(5..)?, false)?;
        return Some((date, s.get(5 + used..)?));
    }
    let month = digits(s.get(4..)?, 2)?;
    let day = digits(s.get(6..)?, 2)?;
    let date = NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month, day)?;
    Some((date, s.get(8..)?))
}

/// `(hour, minute, second, microsecond)` of the time part, without the zone.
#[allow(clippy::many_single_char_names)]
fn parse_time(t: &str, has_zone: bool) -> Option<(u32, u32, u32, u32)> {
    let (clock, fraction) = match t.find(['.', ',']) {
        Some(at) => (&t[..at], Some(&t[at + 1..])),
        None => (t, None),
    };
    let (h, m, s) = match clock.len() {
        2 => (digits(clock, 2)?, 0, 0),
        4 => (digits(clock, 2)?, digits(&clock[2..], 2)?, 0),
        5 if clock.as_bytes()[2] == b':' => (digits(clock, 2)?, digits(&clock[3..], 2)?, 0),
        6 => (
            digits(clock, 2)?,
            digits(&clock[2..], 2)?,
            digits(&clock[4..], 2)?,
        ),
        8 if clock.as_bytes()[2] == b':' && clock.as_bytes()[5] == b':' => (
            digits(clock, 2)?,
            digits(&clock[3..], 2)?,
            digits(&clock[6..], 2)?,
        ),
        _ => return None,
    };
    let micros = match fraction {
        None => 0,
        Some("") if has_zone => 0,
        Some("") => return None,
        Some(f) => {
            if clock.len() < 6 || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let head: String = f.chars().take(6).collect();
            let value: u32 = head.parse().ok()?;
            value * 10u32.pow(u32::try_from(6 - head.len()).ok()?)
        }
    };
    if m > 59 || s > 59 || h > 24 || (h == 24 && (m, s, micros) != (0, 0, 0)) {
        return None;
    }
    Some((h, m, s, micros))
}

/// Seconds-and-microseconds east of UTC for `Z`, `+HH`, `+HHMM`, `+HH:MM`, `+HH:MM:SS[.ffffff]`.
#[allow(clippy::many_single_char_names)]
fn parse_offset(z: &str) -> Option<i64> {
    if z == "Z" {
        return Some(0);
    }
    let sign = match z.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let body = &z[1..];
    let (clock, fraction) = match body.find(['.', ',']) {
        Some(at) => (&body[..at], Some(&body[at + 1..])),
        None => (body, None),
    };
    let (h, m, s) = match clock.len() {
        2 => (digits(clock, 2)?, 0, 0),
        4 => (digits(clock, 2)?, digits(&clock[2..], 2)?, 0),
        5 if clock.as_bytes()[2] == b':' => (digits(clock, 2)?, digits(&clock[3..], 2)?, 0),
        6 => (
            digits(clock, 2)?,
            digits(&clock[2..], 2)?,
            digits(&clock[4..], 2)?,
        ),
        8 if clock.as_bytes()[2] == b':' && clock.as_bytes()[5] == b':' => (
            digits(clock, 2)?,
            digits(&clock[3..], 2)?,
            digits(&clock[6..], 2)?,
        ),
        _ => return None,
    };
    let micros = match fraction {
        None => 0,
        Some(f) => {
            if clock.len() < 6 || f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let head: String = f.chars().take(6).collect();
            let value: u32 = head.parse().ok()?;
            value * 10u32.pow(u32::try_from(6 - head.len()).ok()?)
        }
    };
    if h > 23 || m > 59 || s > 59 {
        return None;
    }
    let total =
        (i64::from(h) * 3600 + i64::from(m) * 60 + i64::from(s)) * 1_000_000 + i64::from(micros);
    Some(sign * total)
}

fn parse_iso(text: &str) -> Option<(NaiveDateTime, Option<i64>)> {
    let (date, rest) = parse_date(text)?;
    if rest.is_empty() {
        return Some((date.and_hms_opt(0, 0, 0)?, None));
    }
    let mut chars = rest.chars();
    let separator = chars.next()?;
    if !separator.is_ascii() {
        return None;
    }
    let tail = chars.as_str();
    let zone_at = tail.find(['Z', '+', '-']);
    let (time_text, zone) = match zone_at {
        Some(at) => (&tail[..at], Some(&tail[at..])),
        None => (tail, None),
    };
    let (h, m, s, micros) = parse_time(time_text, zone.is_some())?;
    let offset = match zone {
        Some(z) => Some(parse_offset(z)?),
        None => None,
    };
    let (date, h) = if h == 24 {
        (date.succ_opt()?, 0)
    } else {
        (date, h)
    };
    if date.year() < 1 {
        return None;
    }
    let naive = date.and_hms_micro_opt(h, m, s, micros)?;
    Some((naive, offset))
}

/// One line of a JSON-lines file, read.
pub(crate) enum Json {
    Value(Value),
    /// Not JSON at all, a torn write: Python skips it without a word and so does this.
    Torn,
    /// Python's `json.loads` takes the line and serde does not: `NaN` · `Infinity` ·
    /// `-Infinity`, an escape for half of a surrogate pair (`\ud800`), a number past `f64`
    /// (`1e999`). No writer of these files writes them, so the line is an unreadable one
    /// (C-PORT-S8-1 12-13, 12-15): the caller leaves it out and counts it.
    Nonstandard,
}

/// `json.loads(line)` as far as standard JSON goes. When serde refuses a line, the line is
/// [`Json::Nonstandard`] if Python's `json` would still take it ([`python_json_accepts`]) and
/// [`Json::Torn`] if Python raises `JSONDecodeError` on it too — what Python skips in silence,
/// this skips in silence.
pub(crate) fn read_json(line: &str) -> Json {
    match serde_json::from_str::<Value>(line) {
        Ok(v) => Json::Value(v),
        Err(_) if python_json_accepts(line) => Json::Nonstandard,
        Err(_) => Json::Torn,
    }
}

/// How deep Python's `json` goes before it dies with `RecursionError` (not a `JSONDecodeError`).
const PY_JSON_DEPTH: usize = 1000;

/// True when `json.loads(line)` returns: Python's grammar (the C scanner, `strict=True`), which
/// is standard JSON plus `NaN` · `Infinity` · `-Infinity`, any `\uXXXX` (a lone surrogate too) and
/// numbers of any size. The test is the grammar, not serde's error text, so what serde adds or
/// renames later cannot move a line from one side to the other. A line nested deeper than
/// Python's limit is not accepted (Python dies on it, which no `Torn` skip should hide, but it is
/// not a shape any writer makes).
pub(crate) fn python_json_accepts(line: &str) -> bool {
    let mut at = Scan {
        bytes: line.as_bytes(),
        pos: 0,
    };
    at.skip_ws();
    if !at.value(0) {
        return false;
    }
    at.skip_ws();
    at.pos == at.bytes.len()
}

struct Scan<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Scan<'_> {
    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, word: &str) -> bool {
        if self.bytes[self.pos..].starts_with(word.as_bytes()) {
            self.pos += word.len();
            true
        } else {
            false
        }
    }

    fn digits(&mut self) -> bool {
        let start = self.pos;
        while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
            self.pos += 1;
        }
        self.pos > start
    }

    fn value(&mut self, depth: usize) -> bool {
        match self.bytes.get(self.pos) {
            Some(b'"') => self.string(),
            Some(b'{') => depth < PY_JSON_DEPTH && self.object(depth + 1),
            Some(b'[') => depth < PY_JSON_DEPTH && self.array(depth + 1),
            Some(b'n') => self.eat("null"),
            Some(b't') => self.eat("true"),
            Some(b'f') => self.eat("false"),
            Some(b'N') => self.eat("NaN"),
            Some(b'I') => self.eat("Infinity"),
            Some(b'-') => self.eat("-Infinity") || self.number(),
            Some(b'0'..=b'9') => self.number(),
            _ => false,
        }
    }

    /// `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][-+]?[0-9]+)?`, a longest match like Python's.
    fn number(&mut self) -> bool {
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        match self.bytes.get(self.pos) {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return false,
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            let before = self.pos;
            self.pos += 1;
            if !self.digits() {
                self.pos = before;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            let before = self.pos;
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.digits() {
                self.pos = before;
            }
        }
        true
    }

    fn string(&mut self) -> bool {
        self.pos += 1;
        loop {
            match self.bytes.get(self.pos) {
                None | Some(0..=0x1f) => return false,
                Some(b'"') => {
                    self.pos += 1;
                    return true;
                }
                Some(b'\\') => {
                    self.pos += 1;
                    match self.bytes.get(self.pos) {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {
                            self.pos += 1;
                        }
                        Some(b'u') => {
                            let hex = self.bytes.get(self.pos + 1..self.pos + 5);
                            if !hex.is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) {
                                return false;
                            }
                            self.pos += 5;
                        }
                        _ => return false,
                    }
                }
                Some(_) => self.pos += 1,
            }
        }
    }

    fn array(&mut self, depth: usize) -> bool {
        self.pos += 1;
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return true;
        }
        loop {
            self.skip_ws();
            if !self.value(depth) {
                return false;
            }
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return true;
                }
                _ => return false,
            }
        }
    }

    fn object(&mut self, depth: usize) -> bool {
        self.pos += 1;
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return true;
        }
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b'"') || !self.string() {
                return false;
            }
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return false;
            }
            self.pos += 1;
            self.skip_ws();
            if !self.value(depth) {
                return false;
            }
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return true;
                }
                _ => return false,
            }
        }
    }
}

/// [`read_json`] for a caller that has no use for telling the two failures apart.
pub(crate) fn parse_line(line: &str) -> Option<Value> {
    match read_json(line) {
        Json::Value(v) => Some(v),
        Json::Torn | Json::Nonstandard => None,
    }
}

/// The lines of a transcript file as Python's text mode yields them (`\r\n` and `\r` are line
/// ends too). A file that cannot be read or is not UTF-8 is the `OSError` / `UnicodeDecodeError`.
pub(crate) fn read_lines(path: &str) -> Result<Vec<String>, Crash> {
    let bytes = std::fs::read(path).map_err(|e| Crash(format!("OSError: {e}")))?;
    let text = String::from_utf8(bytes).map_err(|e| Crash(format!("UnicodeDecodeError: {e}")))?;
    Ok(crate::ledger_probe::file_lines(&text))
}

/// `transcript._after` — a stamp strictly after `since`; anything unreadable is not after.
fn after(obj: &Map<String, Value>, since: f64) -> bool {
    match obj.get("timestamp") {
        Some(Value::String(ts)) => iso_epoch(ts).is_some_and(|at| at > since),
        _ => false,
    }
}

/// `transcript.last_timestamp` — epoch seconds of the last row that carries a stamp (after
/// `since`, when given); where the slice of conversation ends.
pub fn last_timestamp(path: &str, since: Option<f64>) -> Result<Option<f64>, Crash> {
    let mut last = None;
    for line in read_lines(path)? {
        let Some(Value::Object(obj)) = parse_line(&line) else {
            continue;
        };
        let Some(Value::String(ts)) = obj.get("timestamp") else {
            continue;
        };
        let Some(at) = iso_epoch(ts) else { continue };
        if since.is_none_or(|s| at > s) {
            last = Some(at);
        }
    }
    Ok(last)
}

/// `transcript.has_user_turn`.
#[must_use]
pub fn has_user_turn(text: &str) -> bool {
    text.starts_with("[user] ") || text.contains("\n[user] ")
}

static COMMAND_ARGS: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"(?s)<command-args>(.*?)</command-args>"));

/// `_CLAUDE_USER_NOISE_MARKERS` after the harness prefixes.
const CLAUDE_NOISE_EXTRA: [&str; 5] = [
    "<command-message>",
    "<command-name>",
    "<local-command-stdout>",
    "<bash-stdout>",
    "<system-reminder>",
];

/// `_claude_owner_text` — what the owner typed in a role=user row; empty when the harness wrote it.
fn owner_text(obj: &Map<String, Value>, text: &str) -> String {
    if text.starts_with("<command-message>") || text.starts_with("<command-name>") {
        return match &*COMMAND_ARGS {
            Ok(re) => re
                .captures(text)
                .map(|c| strip(&c[1]).to_owned())
                .unwrap_or_default(),
            Err(_) => String::new(),
        };
    }
    let flagged = |k: &str| obj.get(k).is_some_and(truthy);
    if flagged("isMeta")
        || flagged("isCompactSummary")
        || HARNESS_PREFIXES
            .iter()
            .chain(CLAUDE_NOISE_EXTRA.iter())
            .any(|p| text.starts_with(p))
    {
        return String::new();
    }
    text.to_owned()
}

/// How the block-level shapes the intended fix covers are told apart from the rest.
enum Block {
    Text(String),
    /// A block Python dies on and this skips.
    Unreadable,
}

fn crash<T>(why: &str) -> Result<T, Crash> {
    Err(Crash(why.to_owned()))
}

/// `args.get(key, default)` where a missing key and an explicit null differ.
fn arg<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    args.get(key)
}

/// `(x or "").strip()` where `x` must be text when it is truthy.
fn stripped_text(v: Option<&Value>) -> Result<String, Crash> {
    match v {
        None => Ok(String::new()),
        Some(Value::String(s)) => Ok(strip(s).to_owned()),
        Some(other) if !truthy(other) => Ok(String::new()),
        Some(_) => crash("AttributeError: object has no attribute 'strip'"),
    }
}

/// The text the allowlisted tool call `name` contributes, before the `.strip()` and the cut.
fn claude_signature(name: &str, args: &Map<String, Value>) -> Result<Block, Crash> {
    match name {
        "Bash" => {
            let command = match arg(args, "command") {
                None => "",
                Some(Value::String(s)) => s,
                Some(_) => return Ok(Block::Unreadable),
            };
            let mut text = command.to_owned();
            if let Some(d) = arg(args, "description").filter(|d| truthy(d)) {
                text.push_str("  # ");
                text.push_str(&py_str_deep(d));
            }
            Ok(Block::Text(strip(&text).to_owned()))
        }
        "Edit" | "Write" => Ok(Block::Text(stripped_text(arg(args, "file_path"))?)),
        "TodoWrite" => {
            let todos = match arg(args, "todos") {
                Some(Value::Array(items)) => items.clone(),
                Some(v) if !truthy(v) => Vec::new(),
                // Iterating a string or a dict yields no dicts; a number is not iterable.
                None | Some(Value::String(_) | Value::Object(_)) => Vec::new(),
                Some(_) => return crash("TypeError: object is not iterable"),
            };
            let parts: Vec<String> = todos
                .iter()
                .filter_map(Value::as_object)
                .map(|t| {
                    let status = t.get("status").map_or_else(|| "?".to_owned(), py_str_deep);
                    let content = t.get("content").map_or_else(String::new, py_str_deep);
                    format!("{status}:{content}")
                })
                .collect();
            Ok(Block::Text(strip(&parts.join("; ")).to_owned()))
        }
        _ => Ok(Block::Text(String::new())),
    }
}

/// `f"{value}"`: text as it is, anything else as Python prints it.
fn py_str_deep(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr_value(other),
    }
}

fn tool_arg_chars(env: &Env, name: &str) -> Result<i64, Crash> {
    env_int(env, name, 200)
}

/// `transcript._extract_claude_jsonl`.
pub fn extract_claude(path: &str, since: Option<f64>, env: &Env) -> Result<Read, Crash> {
    let cap = tool_arg_chars(env, "CLAUDE_TOOL_ARG_CHARS")?;
    let mut out: Vec<String> = Vec::new();
    let mut skipped_lines = 0usize;
    for line in read_lines(path)? {
        let row = match read_json(&line) {
            Json::Value(row) => row,
            Json::Torn => continue,
            Json::Nonstandard => {
                skipped_lines += 1;
                continue;
            }
        };
        let Value::Object(obj) = row else {
            skipped_lines += 1;
            continue;
        };
        if let Some(since) = since
            && !after(&obj, since)
        {
            continue;
        }
        let mut skipped_here = false;
        match claude_row(&obj, cap, &mut out, &mut skipped_here)? {
            RowEnd::Ok => {}
            RowEnd::SkipLine => {
                skipped_lines += 1;
                continue;
            }
        }
        if skipped_here {
            skipped_lines += 1;
        }
    }
    Ok(Read {
        text: out.join("\n"),
        skipped_lines,
    })
}

enum RowEnd {
    Ok,
    SkipLine,
}

fn claude_row(
    obj: &Map<String, Value>,
    cap: i64,
    out: &mut Vec<String>,
    skipped_here: &mut bool,
) -> Result<RowEnd, Crash> {
    let empty = Map::new();
    let msg = match obj.get("message") {
        None => &empty,
        Some(Value::Object(m)) => m,
        Some(v) if !truthy(v) => &empty,
        Some(Value::String(_)) => return Ok(RowEnd::SkipLine),
        Some(_) => return crash("AttributeError: message has no attribute 'get'"),
    };
    let role = match [msg.get("role"), obj.get("type")]
        .into_iter()
        .flatten()
        .find(|v| truthy(v))
    {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Ok(RowEnd::Ok),
        None => String::new(),
    };
    if role != "user" && role != "assistant" {
        return Ok(RowEnd::Ok);
    }
    let owner = |text: &str| {
        if role == "user" {
            owner_text(obj, text)
        } else {
            text.to_owned()
        }
    };
    match msg.get("content") {
        Some(Value::String(c)) => {
            let t = owner(strip(c));
            if !t.is_empty() {
                out.push(format!("[{role}] {t}"));
            }
            return Ok(RowEnd::Ok);
        }
        Some(Value::Array(_)) => {}
        _ => return Ok(RowEnd::Ok),
    }
    let Some(Value::Array(blocks)) = msg.get("content") else {
        return Ok(RowEnd::Ok);
    };
    let mut pieces: Vec<&str> = Vec::new();
    for b in blocks {
        let Some(b) = b.as_object() else { continue };
        if b.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        match b.get("text") {
            None => pieces.push(""),
            Some(Value::String(s)) => pieces.push(s),
            Some(Value::Null) => *skipped_here = true,
            Some(_) => return crash("TypeError: sequence item is not a string"),
        }
    }
    let t = owner(strip(&pieces.join(" ")));
    if !t.is_empty() {
        out.push(format!("[{role}] {t}"));
    }
    for b in blocks {
        let Some(b) = b.as_object() else { continue };
        if b.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let name = match b.get("name") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(_) | Value::Object(_)) if b.get("name").is_some_and(truthy) => {
                return crash("TypeError: unhashable type");
            }
            _ => String::new(),
        };
        let Some(Value::Object(args)) = b.get("input") else {
            continue;
        };
        match claude_signature(&name, args)? {
            Block::Unreadable => *skipped_here = true,
            Block::Text(sig) => {
                let sig = py_prefix(&sig, cap);
                if !sig.is_empty() {
                    out.push(format!("[tool] {name} {sig}"));
                }
            }
        }
    }
    Ok(RowEnd::Ok)
}

const CODEX_NOISE: [&str; 11] = [
    "# AGENTS.md instructions",
    "<INSTRUCTIONS>",
    "<permissions instructions>",
    "<app-context>",
    "<environment_context>",
    "Filesystem sandboxing",
    "<filesystem>",
    "<current_date>",
    "<recommended_plugins>",
    "<shell>",
    "<cwd>",
];

fn codex_content_text(role: &str, content: Option<&Value>) -> Result<String, Crash> {
    let mut parts: Vec<String> = Vec::new();
    match content {
        Some(Value::String(s)) => parts.push(s.clone()),
        Some(Value::Object(o)) => {
            if matches!(
                o.get("type").and_then(Value::as_str),
                Some("input_text" | "output_text" | "text")
            ) {
                match o.get("text") {
                    None => parts.push(String::new()),
                    Some(Value::String(s)) => parts.push(s.clone()),
                    Some(v) if !truthy(v) => parts.push(String::new()),
                    Some(_) => return crash("TypeError: sequence item is not a string"),
                }
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                let Some(item) = item.as_object() else {
                    continue;
                };
                let t = item.get("type").and_then(Value::as_str).unwrap_or("");
                let text = |key: &str| match item.get(key) {
                    None => Ok(String::new()),
                    Some(Value::String(s)) => Ok(s.clone()),
                    Some(v) if !truthy(v) => Ok(String::new()),
                    Some(_) => crash("TypeError: sequence item is not a string"),
                };
                if role == "user" && t == "input_text" {
                    let text = text("text")?;
                    if !text.is_empty() && !CODEX_NOISE.iter().any(|m| text.contains(m)) {
                        parts.push(text);
                    }
                } else if role == "assistant" && t == "output_text" {
                    parts.push(text("text")?);
                }
            }
        }
        _ => {}
    }
    let kept: Vec<&str> = parts
        .iter()
        .map(String::as_str)
        .filter(|p| !p.is_empty())
        .collect();
    Ok(strip(&kept.join(" ")).to_owned())
}

fn codex_signature(name: &str, arguments: Option<&Value>) -> Result<String, Crash> {
    if name != "exec_command" && name != "update_plan" {
        return Ok(String::new());
    }
    let parsed: Value = match arguments {
        Some(Value::String(s)) => match serde_json::from_str(s) {
            Ok(v) => v,
            Err(_) => return Ok(String::new()),
        },
        Some(v) if truthy(v) => v.clone(),
        _ => Value::Object(Map::new()),
    };
    let Value::Object(args) = parsed else {
        return Ok(String::new());
    };
    let text = if name == "exec_command" {
        match args.get("cmd") {
            None => String::new(),
            Some(v) if !truthy(v) => String::new(),
            Some(Value::String(s)) => strip(s).to_owned(),
            Some(_) => return crash("AttributeError: object has no attribute 'strip'"),
        }
    } else {
        let plan = match args.get("plan") {
            Some(Value::Array(items)) => items.clone(),
            Some(v) if !truthy(v) => Vec::new(),
            None | Some(Value::String(_) | Value::Object(_)) => Vec::new(),
            Some(_) => return crash("TypeError: object is not iterable"),
        };
        let parts: Vec<String> = plan
            .iter()
            .filter_map(Value::as_object)
            .map(|s| {
                let status = s.get("status").map_or_else(|| "?".to_owned(), py_str_deep);
                let step = s.get("step").map_or_else(String::new, py_str_deep);
                format!("{status}:{step}")
            })
            .collect();
        strip(&parts.join("; ")).to_owned()
    };
    Ok(text)
}

/// `transcript._extract_codex_jsonl`.
pub fn extract_codex(path: &str, env: &Env) -> Result<Read, Crash> {
    let cap = tool_arg_chars(env, "CODEX_TOOL_ARG_CHARS")?;
    let mut out: Vec<String> = Vec::new();
    let mut skipped_lines = 0usize;
    for line in read_lines(path)? {
        let row = match read_json(&line) {
            Json::Value(row) => row,
            Json::Torn => continue,
            Json::Nonstandard => {
                skipped_lines += 1;
                continue;
            }
        };
        let Value::Object(obj) = row else {
            return crash("AttributeError: row has no attribute 'get'");
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "response_item" && kind != "event_msg" {
            continue;
        }
        let empty = Map::new();
        let payload = match obj.get("payload") {
            None => &empty,
            Some(Value::Object(p)) => p,
            Some(v) if !truthy(v) => &empty,
            Some(_) => return crash("AttributeError: payload has no attribute 'get'"),
        };
        let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "response_item" {
            if ptype == "function_call" {
                let name = match payload.get("name") {
                    Some(Value::String(s)) => s.clone(),
                    _ => String::new(),
                };
                let sig = codex_signature(&name, payload.get("arguments"))?;
                let sig = py_prefix(&sig, cap);
                if !sig.is_empty() {
                    out.push(format!("[tool] {name} {sig}"));
                }
                continue;
            }
            let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
            if role != "user" && role != "assistant" {
                continue;
            }
            let text = codex_content_text(role, payload.get("content"))?;
            if !text.is_empty() {
                out.push(format!("[{role}] {text}"));
            }
        } else if kind == "event_msg" {
            if ptype == "user_message" {
                let elements = match payload.get("text_elements") {
                    Some(Value::Array(items)) => items.clone(),
                    _ => Vec::new(),
                };
                for te in &elements {
                    let Some(te) = te.as_object() else { continue };
                    if te.get("type").and_then(Value::as_str) != Some("text") {
                        continue;
                    }
                    let text = match te.get("text") {
                        None => String::new(),
                        Some(Value::String(s)) => strip(s).to_owned(),
                        Some(_) => return crash("AttributeError: no attribute 'strip'"),
                    };
                    if !text.is_empty() {
                        out.push(format!("[user] {text}"));
                    }
                }
            } else if ptype == "agent_message"
                && let Some(Value::String(last)) = payload.get("last_agent_message")
                && !strip(last).is_empty()
            {
                out.push(format!("[assistant] {}", strip(last)));
            }
        }
    }
    Ok(Read {
        text: out.join("\n"),
        skipped_lines,
    })
}

/// `transcript.extract(path, fmt)`.
pub fn extract(path: &str, fmt: &str, env: &Env) -> Result<Read, Crash> {
    match fmt {
        "claude-json" => extract_claude(path, None, env),
        "codex-jsonl" => extract_codex(path, env),
        other => Err(Crash(format!(
            "ValueError: unsupported transcript format: {other}"
        ))),
    }
}

/// The failures Python's probes catch as `(OSError, ValueError)`; any other shape escapes them.
#[must_use]
pub fn is_read_failure(c: &Crash) -> bool {
    ["OSError", "UnicodeDecodeError", "ValueError"]
        .iter()
        .any(|kind| c.0.starts_with(kind))
}

/// `uptake_core._transcript_format` — which reader a file needs, from where it lives.
#[must_use]
pub fn format_of(path: &str) -> &'static str {
    if path.contains("/.codex/") {
        "codex-jsonl"
    } else {
        "claude-json"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_stamps_with_an_offset_are_exact() {
        assert_eq!(iso_epoch("2026-12-11T01:02:03Z"), Some(1_796_950_923.0));
        assert_eq!(
            iso_epoch("2026-12-11T01:02:03.456+09:00"),
            Some(1_796_918_523.456)
        );
        assert_eq!(iso_epoch("2026-12-11T01:02:60Z"), None);
        assert_eq!(iso_epoch("2026-02-29T00:00:00Z"), None);
    }

    #[test]
    fn a_nonstandard_number_makes_the_line_unreadable_but_a_word_in_a_string_does_not() {
        for line in [
            r#"{"a": NaN}"#,
            r#"{"a": Infinity}"#,
            r#"{"a": -Infinity, "text": "x"}"#,
        ] {
            assert!(matches!(read_json(line), Json::Nonstandard), "{line}");
        }
        assert!(matches!(
            read_json(r#"{"text": "NaN Infinity"}"#),
            Json::Value(_)
        ));
        assert!(matches!(read_json("{torn"), Json::Torn));
    }

    #[test]
    fn a_line_python_takes_and_serde_refuses_is_counted_and_one_both_refuse_is_torn() {
        for line in [
            r#"{"text": "a \ud800 b"}"#,
            r#"{"text": "\udc00"}"#,
            r#"{"text": "\ud800A"}"#,
            r#"{"x": 1e999}"#,
            r#"[NaN, "\ud800"]"#,
        ] {
            assert!(matches!(read_json(line), Json::Nonstandard), "{line}");
        }
        for line in [
            "",
            "{torn",
            r#"{"a": 1,}"#,
            r#"{"a": "line
break"}"#,
            r#"{"a": "\ud80"}"#,
            r#"{"a": "\x41"}"#,
            r#"{"a": 01}"#,
            r#"{"a": 1} x"#,
            r"{'a': 1}",
            "\u{feff}{}",
            r#"{"a": nan}"#,
        ] {
            assert!(matches!(read_json(line), Json::Torn), "{line:?}");
        }
        // Python's depth limit: deeper than it, the line is not one Python reads.
        let deep = format!("{}{}", "[".repeat(1001), "]".repeat(1001));
        assert!(matches!(read_json(&deep), Json::Torn));
        let ok = format!("{}{}", "[".repeat(200), "]".repeat(200));
        assert!(matches!(read_json(&ok), Json::Nonstandard));
    }
}
