//! The injection verdict's registered window (docs/PRD.md §2), the one place Rust holds its dates.
//!
//! `agents/shared/verdict_core.py` still owns them: the briefing and the verdict script are Python
//! and read them there. `tests/doctor_probe.rs` reads that file and fails when a value below
//! differs from it, when the file cannot be read, or when a name is not found — so a new window
//! cannot be registered in Python alone. The drudge Docker image copies only `drudge/`, which is
//! why the values are held here and checked, not read at build time.

use crate::hook::pyfmt::{py_str, strip};
use chrono::{DateTime, FixedOffset, NaiveDate, Offset as _, TimeZone as _, Utc};
use serde_json::Value;
use std::fmt::Write as _;

pub const WINDOW_SINCE: &str = "2026-12-22";
pub const WINDOW_UNTIL: &str = "2026-12-28";
pub const MIDPOINT: &str = "2026-12-25";
/// Scored sessions required at the midpoint, per adapter.
pub const MIDPOINT_MIN_SCORED: u32 = 10;
/// The window's own calendar is the owner's: UTC+09:00.
pub const WINDOW_TZ_HOURS: i32 = 9;
/// Rows observed before this instant were scored by a different instrument.
pub const LEDGER_REPAIR_AT: &str = "2026-09-17T01:51:35+00:00";
/// The event names the verdict reads (`scripts/uptake-verdict.py` `VERDICT_EVENT_NAMES`).
pub const VERDICT_EVENT_NAMES: [&str; 4] = [
    "injection_uptake",
    "distill_resolution",
    "session_end",
    "injection_unreported",
];

#[must_use]
pub fn tz() -> FixedOffset {
    FixedOffset::east_opt(WINDOW_TZ_HOURS * 3600).unwrap_or_else(|| Utc.fix())
}

/// Midnight of a `YYYY-MM-DD` day on the window's calendar, as seconds since the epoch.
#[must_use]
pub fn day_start_epoch(day: &str) -> Option<i64> {
    let date = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    let at = tz()
        .from_local_datetime(&date.and_hms_opt(0, 0, 0)?)
        .single()?;
    Some(at.timestamp())
}

/// `verdict_core._instant`: an event timestamp as an instant, no offset meaning UTC; `None` when
/// it will not parse.
#[must_use]
pub fn instant(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let text = value.map_or_else(|| "None".to_owned(), py_str);
    crate::events_cli::parse_ts(&text)
}

/// A shape Python's code raises on.
#[derive(Debug, PartialEq, Eq)]
pub struct Raised(pub &'static str);

/// `verdict_core.window_day`: the owner's calendar day of an RFC3339 stamp. A stamp that will not
/// parse keeps its first ten characters, so an odd clock does not make a row vanish.
pub fn window_day(observed_at: Option<&Value>) -> Result<String, Raised> {
    let stamp = match observed_at {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => strip(s).to_owned(),
        Some(v) if !crate::hook::pyfmt::truthy(v) => String::new(),
        Some(_) => return Err(Raised("AttributeError")),
    };
    if stamp.is_empty() {
        return Ok(String::new());
    }
    Ok(match crate::events_cli::parse_ts(&stamp) {
        Some(moment) => moment.with_timezone(&tz()).date_naive().to_string(),
        None => stamp.chars().take(10).collect(),
    })
}

/// `verdict_core.window_today()`: `BORING_TODAY` when it is `YYYY-MM-DD`, else the real day. A
/// malformed override says so on `stderr` and falls back to the clock.
#[must_use]
pub fn window_today(raw_override: Option<&str>, now: DateTime<Utc>, stderr: &mut String) -> String {
    if let Some(stamp) = raw_override.filter(|s| !s.is_empty()) {
        if is_date(stamp) {
            return stamp.to_owned();
        }
        let _ = writeln!(
            stderr,
            "[verdict] BORING_TODAY={} is not YYYY-MM-DD — using the real date instead. A lexical compare would have taken it and turned the window gate off silently.",
            py_repr(stamp)
        );
    }
    now.with_timezone(&tz()).date_naive().to_string()
}

/// `re.match(r"^\d{4}-\d{2}-\d{2}$", s)`: `$` also matches before one trailing newline.
fn is_date(s: &str) -> bool {
    regex::Regex::new(r"\A\d{4}-\d{2}-\d{2}\n?\z").is_ok_and(|re| re.is_match(s))
}

/// `repr(str)`.
#[must_use]
pub fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}
