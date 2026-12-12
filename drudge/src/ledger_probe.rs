//! `drudge doctor-probe duplicate-injections [ledger]` — `agents/shared/uptake_core.py
//! --duplicate-injections`, answered by the engine: how many ledger rows are a second recording of
//! one prompt, over the last seven days (the alarm) and inside the verdict's window (the record).
//!
//! Same stdout line and exit code as `uptake_core._main`. Where Python dies on a ledger it cannot
//! sort or hash (a row that is not an object, a `session_id` that is not text, a `ts` that
//! `datetime.fromtimestamp` refuses) this exits 1 with nothing on stdout, which doctor reads as
//! "cannot be measured". A line holding `NaN` or `Infinity` that serde refuses is the same: Python
//! would take it, and the answer is not guessed.

use crate::hook::pyfmt::{strip, truthy};
use crate::hook::{Env, Outcome, ledger};
use crate::verdict_window::{WINDOW_SINCE, WINDOW_UNTIL, day_start_epoch, tz};
use chrono::DateTime;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// `uptake_core.DUPLICATE_WINDOW_S`: a real repeat cannot arrive inside it.
const DUPLICATE_WINDOW_S: f64 = 1.0;
/// `uptake_core.RECENT_DAYS`: doctor's double-fire alarm reads this many trailing days.
const RECENT_DAYS: i64 = 7;

/// A shape Python's code raises on.
#[derive(Debug)]
struct Raised(&'static str);

fn crashed(why: &Raised) -> Outcome {
    Outcome {
        stdout: String::new(),
        stderr: format!("[doctor-probe] {}\n", why.0),
        exit: 1,
    }
}

/// `for line in open(path, encoding="utf-8")`: universal newlines, a missing last newline is fine.
pub(crate) fn file_lines(text: &str) -> Vec<String> {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = unified.split('\n').map(str::to_owned).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

/// True when `NaN` / `Infinity` / `-Infinity` stands outside any string — Python's `json` takes
/// them, serde does not.
pub(crate) fn has_nonfinite_literal(line: &str) -> bool {
    let mut in_string = false;
    let mut escaped = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else if b == b'"' {
            in_string = true;
        } else if bytes[i..].starts_with(b"NaN") || bytes[i..].starts_with(b"Infinity") {
            return true;
        }
        i += 1;
    }
    false
}

/// `json.loads(line)` or `ValueError` (`Ok(None)`); `Err` where Python would have taken a line
/// serde cannot read.
fn parse_line(line: &str) -> Result<Option<Value>, Raised> {
    match serde_json::from_str::<Value>(line) {
        Ok(v) => Ok(Some(v)),
        Err(_) if has_nonfinite_literal(line) => Err(Raised("NaN or Infinity in a ledger row")),
        Err(_) => Ok(None),
    }
}

/// A `ts` Python's `isinstance(ts, (int, float))` accepts (a bool is an int there).
fn numeric_ts(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

/// `row.get("session_id") or ""`, sortable. Text only: any other truthy id compares and hashes in
/// ways this does not model.
fn sort_session(row: &Value) -> Result<String, Raised> {
    match row.get("session_id") {
        None => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(v) if !truthy(v) => Ok(String::new()),
        Some(_) => Err(Raised("TypeError: session_id is not text")),
    }
}

/// `row.get("session_id")` as a dict key: `None` and `""` are different keys.
fn raw_session(row: &Value) -> Result<String, Raised> {
    match row.get("session_id") {
        None | Some(Value::Null) => Ok("null".to_owned()),
        Some(Value::Array(_) | Value::Object(_)) => Err(Raised("TypeError: unhashable type")),
        Some(v) => Ok(v.to_string()),
    }
}

/// `tuple(row.get("prompt_words") or [])`, each element told apart by its JSON spelling.
fn prompt_key(row: &Value) -> Result<Vec<String>, Raised> {
    let Some(words) = row.get("prompt_words").filter(|v| truthy(v)) else {
        return Ok(Vec::new());
    };
    match words {
        Value::Array(items) => items
            .iter()
            .map(|i| match i {
                Value::Array(_) | Value::Object(_) => Err(Raised("TypeError: unhashable type")),
                other => Ok(other.to_string()),
            })
            .collect(),
        Value::String(s) => Ok(s
            .chars()
            .map(|c| Value::String(c.to_string()).to_string())
            .collect()),
        Value::Object(map) => Ok(map
            .keys()
            .map(|k| Value::String(k.clone()).to_string())
            .collect()),
        _ => Err(Raised("TypeError: prompt_words is not iterable")),
    }
}

/// The instant `datetime.fromtimestamp(ts, tz)` makes: whole seconds and microseconds, the
/// microsecond rounded half to even like Python.
fn instant_parts(ts: f64) -> Result<(i64, i64), Raised> {
    let whole = ts.trunc();
    let micros = ((ts - whole) * 1e6).round_ties_even();
    // `datetime` holds years 1..=9999.
    if !(-62_135_596_800.0..=253_402_300_799.0).contains(&whole) {
        return Err(Raised("year is out of range"));
    }
    #[allow(clippy::cast_possible_truncation)]
    let (mut secs, mut us) = (whole as i64, micros as i64);
    if us >= 1_000_000 {
        secs += 1;
        us -= 1_000_000;
    } else if us < 0 {
        secs -= 1;
        us += 1_000_000;
    }
    Ok((secs, us))
}

fn isoformat(parts: (i64, i64)) -> String {
    let (secs, us) = parts;
    let at = DateTime::from_timestamp(secs, 0).map_or_else(String::new, |d| {
        d.with_timezone(&tz())
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string()
    });
    if us == 0 {
        format!("{at}+09:00")
    } else {
        format!("{at}.{us:06}+09:00")
    }
}

struct Recent {
    rows: usize,
    extra: usize,
    sessions: usize,
}

/// `uptake_core.recent_duplicates`: duplicates among rows of the last `RECENT_DAYS` days.
fn recent_duplicates(lines: &[String], now: f64) -> Result<Recent, Raised> {
    #[allow(clippy::cast_precision_loss)]
    let cutoff = now - (RECENT_DAYS * 86_400) as f64;
    let mut recent: Vec<(Value, f64)> = Vec::new();
    for line in lines {
        let Some(row) = parse_line(line)? else {
            continue;
        };
        let Some(ts) = row.get("ts").and_then(numeric_ts) else {
            continue;
        };
        if ts >= cutoff {
            recent.push((row, ts));
        }
    }
    let mut keyed: Vec<(String, f64, &Value)> = Vec::new();
    for (row, ts) in &recent {
        keyed.push((sort_session(row)?, *ts, row));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let mut seen: HashMap<(String, Vec<String>), f64> = HashMap::new();
    let (mut extra, mut sessions) = (0usize, HashSet::new());
    for (_, ts, row) in keyed {
        let key = (raw_session(row)?, prompt_key(row)?);
        match seen.get(&key) {
            Some(previous) if ts - previous <= DUPLICATE_WINDOW_S => {
                extra += 1;
                sessions.insert(key.0);
            }
            _ => {
                seen.insert(key, ts);
            }
        }
    }
    Ok(Recent {
        rows: recent.len(),
        extra,
        sessions: sessions.len(),
    })
}

#[derive(Default)]
struct Window {
    extra_in: usize,
    extra_out: usize,
    total_in: usize,
    total_out: usize,
    sessions_in: usize,
    sessions_out: usize,
    oldest_out: Option<(i64, i64)>,
}

/// The `or 0` sort key of a ledger row's `ts`: a number, a string, or something that cannot be
/// compared with either.
enum TsKey {
    Num(f64),
    Text(String),
    Other,
}

fn ts_key(row: &Value) -> TsKey {
    match row.get("ts") {
        None => TsKey::Num(0.0),
        Some(v) if !truthy(v) => TsKey::Num(0.0),
        Some(Value::String(s)) => TsKey::Text(s.clone()),
        Some(v) => numeric_ts(v).map_or(TsKey::Other, TsKey::Num),
    }
}

/// `uptake_core.duplicate_injections`: split by the verdict's window.
fn window_duplicates(lines: &[String]) -> Result<Window, Raised> {
    let (Some(since), Some(until)) = (day_start_epoch(WINDOW_SINCE), day_start_epoch(WINDOW_UNTIL))
    else {
        return Err(Raised("the window dates are not dates"));
    };
    let mut rows: Vec<Value> = Vec::new();
    for line in lines {
        if let Some(row) = parse_line(strip(line))?.filter(|_| !strip(line).is_empty()) {
            rows.push(row);
        }
    }
    // `sorted(rows, key=lambda r: (r.get("session_id") or "", r.get("ts") or 0))`: `.get` on
    // anything but an object raises, and a tuple whose second parts are a number and a string
    // cannot be ordered.
    let mut keyed: Vec<(String, TsKey, &Value)> = Vec::new();
    for row in &rows {
        if !row.is_object() {
            return Err(Raised("AttributeError: a ledger row is not an object"));
        }
        keyed.push((sort_session(row)?, ts_key(row), row));
    }
    let mut kinds: HashMap<&str, (usize, bool, bool)> = HashMap::new();
    for (sid, key, _) in &keyed {
        let slot = kinds.entry(sid.as_str()).or_default();
        slot.0 += 1;
        match key {
            TsKey::Num(_) => slot.1 = true,
            TsKey::Text(_) => slot.2 = true,
            // Compared with a neighbour of the same session it cannot be ordered; alone it is
            // never compared.
            TsKey::Other => {
                slot.1 = true;
                slot.2 = true;
            }
        }
    }
    if kinds.values().any(|(n, num, text)| *n > 1 && *num && *text) {
        return Err(Raised(
            "TypeError: '<' not supported between a number and a string",
        ));
    }
    keyed.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| match (&a.1, &b.1) {
            (TsKey::Num(x), TsKey::Num(y)) => x.total_cmp(y),
            (TsKey::Text(x), TsKey::Text(y)) => x.cmp(y),
            _ => std::cmp::Ordering::Equal,
        })
    });
    let mut report = Window::default();
    let (mut sessions_in, mut sessions_out) = (HashSet::new(), HashSet::new());
    let mut seen: HashMap<(String, Vec<String>), f64> = HashMap::new();
    for (_, _, row) in keyed {
        let Some(ts) = row.get("ts").and_then(numeric_ts) else {
            report.total_out += 1;
            continue;
        };
        let parts = instant_parts(ts)?;
        let inside = since <= parts.0 && parts.0 < until;
        if inside {
            report.total_in += 1;
        } else {
            report.total_out += 1;
        }
        let key = (raw_session(row)?, prompt_key(row)?);
        match seen.get(&key) {
            Some(previous) if ts - previous <= DUPLICATE_WINDOW_S => {
                if inside {
                    report.extra_in += 1;
                    sessions_in.insert(key.0);
                } else {
                    report.extra_out += 1;
                    sessions_out.insert(key.0);
                    if report.oldest_out.is_none_or(|old| parts < old) {
                        report.oldest_out = Some(parts);
                    }
                }
            }
            _ => {
                seen.insert(key, ts);
            }
        }
    }
    report.sessions_in = sessions_in.len();
    report.sessions_out = sessions_out.len();
    Ok(report)
}

/// `uptake_core._main(["--duplicate-injections", …])`.
pub fn duplicate_injections(env: &Env, ledger_arg: Option<&str>, now: f64) -> Outcome {
    let target = ledger_arg
        .filter(|p| !p.is_empty())
        .map_or_else(|| ledger::path(env), str::to_owned);
    let (readable, lines) = match std::fs::read(&target) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => (true, file_lines(&text)),
            Err(_) => return crashed(&Raised("UnicodeDecodeError: the ledger is not UTF-8")),
        },
        Err(_) => (false, Vec::new()),
    };
    let recent = if readable {
        match recent_duplicates(&lines, now) {
            Ok(r) => r,
            Err(why) => return crashed(&why),
        }
    } else {
        Recent {
            rows: 0,
            extra: 0,
            sessions: 0,
        }
    };
    let window = match window_duplicates(&lines) {
        Ok(w) => w,
        Err(why) => return crashed(&why),
    };
    let stdout = format!(
        "injection_ledger readable={} recent_days={RECENT_DAYS} recent_duplicates={} recent_rows={} recent_sessions={} in_window_duplicates={} in_window_rows={} in_window_sessions={} out_of_window_duplicates={} out_of_window_rows={} oldest_out={} since={WINDOW_SINCE} until={WINDOW_UNTIL}\n",
        i32::from(readable),
        recent.extra,
        recent.rows,
        recent.sessions,
        window.extra_in,
        window.total_in,
        window.sessions_in,
        window.extra_out,
        window.total_out,
        window.oldest_out.map_or_else(|| "-".to_owned(), isoformat),
    );
    if !readable || recent.rows == 0 {
        return Outcome {
            stdout,
            stderr: "  cannot measure: ledger unreadable or no rows in the recent window\n"
                .to_owned(),
            exit: 1,
        };
    }
    if recent.extra > 0 {
        return Outcome {
            stdout,
            stderr: "  a prompt recorded twice means the recall hook fired twice; the uptake rate looks unchanged while the sample floor counts double\n".to_owned(),
            exit: 1,
        };
    }
    Outcome {
        stdout,
        stderr: String::new(),
        exit: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn universal_newlines_split_like_a_text_file() {
        assert_eq!(file_lines("a\r\nb\rc\nd"), vec!["a", "b", "c", "d"]);
        assert_eq!(file_lines("a\n\nb\n"), vec!["a", "", "b"]);
        assert_eq!(file_lines("").len(), 0);
    }

    #[test]
    fn nonfinite_literals_are_found_outside_strings_only() {
        assert!(has_nonfinite_literal(r#"{"ts": NaN}"#));
        assert!(has_nonfinite_literal(r#"{"ts": -Infinity}"#));
        assert!(!has_nonfinite_literal(r#"{"note": "NaN \" Infinity"}"#));
    }
}
