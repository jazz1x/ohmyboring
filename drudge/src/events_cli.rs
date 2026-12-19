//! `drudge events <record|recent-resolution-failures|recent-card-press-failures|stale-gates|sink-mode>` — the probes
//! `scripts/doctor.sh` ran through `src/ohmyboring/adapters/events.py`, answered by the engine.
//!
//! Same stdout bytes and exit codes as the Python (`tests/events_parity.rs` runs both against a
//! fake engine and a fake `gh`). The row a `record` writes is the one the hooks write
//! ([`crate::hook::events`]); the reads follow `events.py` line by line, Python's slice and
//! truthiness quirks included, because the doctor lines are built from them.

use crate::distill::resolution_event::UNFINISHED_REASONS;
use crate::hook::pyfmt::{py_str, splitlines, strip, truthy, utf8_error_text};
use crate::hook::{Env, Outcome, events};
use chrono::{DateTime, Duration as Span, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use serde_json::{Map, Value};
use std::fmt::Write as _;
use std::io::Read as _;
use std::time::{Duration, Instant};

const DEFAULT_RECENT_HOURS: i64 = 24;
const CARD_PRESS_FAILED: &str = "card_press_failed";
/// Rows asked of the engine at once; the door's `since_hours` accepts 1 to 8760.
const READ_LIMIT: u32 = 1000;
const MAX_SINCE_HOURS: i64 = 8760;
const GATE_WORKFLOW: &str = "ci.yml";
const GATE_JOB: &str = "eval-gate";
const DEFAULT_GATE_STALE_DAYS: i64 = 7;
const GH_TIMEOUT: Duration = Duration::from_secs(30);

/// `events._parse_field`: `key=value`, the key stripped and non-empty, the value read as JSON
/// when it is JSON (an empty one stays `""`), else kept as the text it was.
pub fn parse_field(raw: &str) -> Result<(String, Value), String> {
    let Some((key, value)) = raw.split_once('=') else {
        return Err(format!("field must be key=value: {raw}"));
    };
    let key = strip(key);
    if key.is_empty() {
        return Err(format!("field key is empty: {raw}"));
    }
    let text = strip(value);
    let coerced = if text.is_empty() {
        Value::String(String::new())
    } else {
        serde_json::from_str(text).unwrap_or_else(|_| Value::String(value.to_owned()))
    };
    Ok((key.to_owned(), coerced))
}

fn crash(msg: &str) -> Outcome {
    Outcome {
        stdout: String::new(),
        stderr: format!("[events] {msg}\n"),
        exit: 1,
    }
}

/// `--record COMPONENT EVENT STATUS [--field k=v]…`: `dict(args.field)` keeps the first place of a
/// repeated key and the last value; a field named like a positional is Python's `TypeError`.
pub async fn record(
    env: &Env,
    component: &str,
    event: &str,
    status: &str,
    fields: &[(String, Value)],
) -> Outcome {
    let mut unique: Vec<(String, Value)> = Vec::new();
    for (key, value) in fields {
        match unique.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value.clone(),
            None => unique.push((key.clone(), value.clone())),
        }
    }
    if let Some((key, _)) = unique
        .iter()
        .find(|(k, _)| matches!(k.as_str(), "component" | "event" | "status"))
    {
        return crash(&format!(
            "append_event() got multiple values for argument '{key}'"
        ));
    }
    let named: Vec<(&str, Value)> = unique
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    let mut out = Outcome::default();
    if let Err(e) = events::append(env, component, event, status, &named, &mut out).await {
        out.warn(&format!("[events] write failed: {e}"));
        out.exit = 1;
    }
    out
}

/// `--sink-mode`.
pub fn sink_mode(env: &Env) -> Outcome {
    Outcome {
        stdout: format!("{}\n", events::sink_mode(env)),
        ..Outcome::default()
    }
}

/// `--verdict-spool-loss`: spool rows of the kinds the verdict reads, split by its window. The
/// names and dates are [`crate::verdict_window`]'s. A row whose `ts` will not parse cannot be
/// placed inside the window and counts outside it, the side the open verdict cannot read.
pub fn verdict_spool_loss(env: &Env) -> Outcome {
    use crate::verdict_window::{
        VERDICT_EVENT_NAMES, WINDOW_SINCE, WINDOW_UNTIL, day_start_epoch, instant, tz,
    };
    let rows = match spool_events(env) {
        Ok(rows) => rows,
        Err(e) => return crash(&e),
    };
    let (Some(since), Some(until)) = (
        day_start_epoch(WINDOW_SINCE).and_then(|s| DateTime::from_timestamp(s, 0)),
        day_start_epoch(WINDOW_UNTIL).and_then(|s| DateTime::from_timestamp(s, 0)),
    ) else {
        return crash("the window dates are not dates");
    };
    let (mut in_rows, mut out_rows) = (0usize, 0usize);
    let mut sessions: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut oldest: Option<DateTime<Utc>> = None;
    for row in &rows {
        if !row
            .get("event")
            .and_then(Value::as_str)
            .is_some_and(|e| VERDICT_EVENT_NAMES.contains(&e))
        {
            continue;
        }
        let at = instant(row.get("ts"));
        if at.is_some_and(|a| since <= a && a < until) {
            in_rows += 1;
            let sid = match row.get("session_id").filter(|v| truthy(v)) {
                Some(v) => Some(v),
                None => match row.get("attributes") {
                    None => None,
                    Some(v) if !truthy(v) => None,
                    Some(Value::Object(m)) => m.get("session_id"),
                    Some(_) => return crash("AttributeError: attributes is not an object"),
                },
            };
            match sid {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) if s.is_empty() => {}
                Some(Value::Array(_) | Value::Object(_)) => {
                    return crash("TypeError: unhashable type");
                }
                Some(v) => {
                    sessions.insert(v.to_string());
                }
            }
            continue;
        }
        out_rows += 1;
        if let Some(a) = at
            && oldest.is_none_or(|o| a < o)
        {
            oldest = Some(a);
        }
    }
    Outcome {
        stdout: format!(
            "verdict_spool in_window_rows={in_rows} in_window_sessions={} out_of_window_rows={out_rows} oldest={} since={WINDOW_SINCE} until={WINDOW_UNTIL}\n",
            sessions.len(),
            oldest.map_or_else(
                || "undated".to_owned(),
                |o| o.with_timezone(&tz()).date_naive().to_string()
            ),
        ),
        ..Outcome::default()
    }
}

// ───────────────────────── timestamps ─────────────────────────

fn digits(s: &str) -> Option<u32> {
    (!s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// The clock part of an ISO time: `HH`, `HHMM`, `HHMMSS`, `HH:MM`, `HH:MM:SS`, each with an optional
/// fraction (more than six digits are cut at six, as `fromisoformat` does).
fn parse_clock(text: &str) -> Option<NaiveTime> {
    let (main, frac) = match text.split_once('.') {
        Some((m, f)) => (m, Some(f)),
        None => (text, None),
    };
    let (h, m, s) = if main.contains(':') {
        let mut it = main.split(':');
        let h = digits(it.next()?)?;
        let m = it.next().map_or(Some(0), digits)?;
        let s = it.next().map_or(Some(0), digits)?;
        if it.next().is_some() {
            return None;
        }
        (h, m, s)
    } else {
        match main.len() {
            2 => (digits(main)?, 0, 0),
            4 => (digits(&main[..2])?, digits(&main[2..])?, 0),
            6 => (
                digits(&main[..2])?,
                digits(&main[2..4])?,
                digits(&main[4..])?,
            ),
            _ => return None,
        }
    };
    let micros = match frac {
        None => 0,
        Some(f) => {
            digits(f)?;
            let cut: String = f.chars().chain(std::iter::repeat('0')).take(6).collect();
            digits(&cut)?
        }
    };
    NaiveTime::from_hms_micro_opt(h, m, s, micros)
}

/// `+HH`, `+HH:MM`, `+HHMM` (seconds ignored): seconds east of UTC.
fn parse_offset(text: &str) -> Option<i64> {
    let sign = match text.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let body = &text[1..];
    let (h, m) = if body.contains(':') {
        let mut it = body.split(':');
        (digits(it.next()?)?, it.next().map_or(Some(0), digits)?)
    } else {
        match body.len() {
            2 => (digits(body)?, 0),
            4 | 6 => (digits(&body[..2])?, digits(&body[2..4])?),
            _ => return None,
        }
    };
    (h < 24 && m < 60).then(|| sign * (i64::from(h) * 3600 + i64::from(m) * 60))
}

/// `events._parse_ts`: ISO text → an instant in UTC (no offset reads as UTC); `None` when it is
/// empty or will not parse.
pub fn parse_ts(value: &str) -> Option<DateTime<Utc>> {
    let (naive, offset) = parse_iso(value)?;
    Some(naive.and_utc() - Span::seconds(offset.unwrap_or(0)))
}

/// The wall clock of an ISO time and its offset in seconds east of UTC (`None` = it names none).
pub(crate) fn parse_iso(value: &str) -> Option<(NaiveDateTime, Option<i64>)> {
    if value.is_empty() {
        return None;
    }
    let text = value.replace('Z', "+00:00");
    let (date, rest) =
        if text.len() >= 10 && text.is_char_boundary(10) && text.as_bytes()[4] == b'-' {
            (
                NaiveDate::parse_from_str(&text[..10], "%Y-%m-%d").ok()?,
                &text[10..],
            )
        } else if text.len() >= 8 && text.is_char_boundary(8) {
            (
                NaiveDate::parse_from_str(&text[..8], "%Y%m%d").ok()?,
                &text[8..],
            )
        } else {
            return None;
        };
    if rest.is_empty() {
        return Some((date.and_time(NaiveTime::MIN), None));
    }
    let mut chars = rest.chars();
    chars.next()?;
    let tail = chars.as_str();
    let split = tail.find(['+', '-']).unwrap_or(tail.len());
    let clock = parse_clock(&tail[..split])?;
    let offset = if split == tail.len() {
        None
    } else {
        Some(parse_offset(&tail[split..])?)
    };
    Some((date.and_time(clock), offset))
}

// ───────────────────────── the engine read ─────────────────────────

/// Already vetted by `recent_resolution_failures`, so a bad value cannot reach the fallback.
fn timeout(env: &Env) -> Duration {
    events::sink_timeout(env).map_or(Duration::from_millis(500), Duration::from_secs_f64)
}

/// `events._normalize_engine_event`.
fn normalize(entry: &Map<String, Value>) -> Map<String, Value> {
    let mut event = Map::new();
    if let Some(Value::Object(attributes)) = entry.get("attributes") {
        event.extend(attributes.clone());
    }
    event.extend(entry.clone());
    if event.contains_key("event_name") && !event.contains_key("event") {
        let name = event["event_name"].clone();
        event.insert("event".to_owned(), name);
    }
    if event.contains_key("observed_at") && !event.contains_key("ts") {
        let at = event["observed_at"].clone();
        event.insert("ts".to_owned(), at);
    }
    event
}

/// `events._fetch_engine_events(limit, event_name=…)`: `None` = the sink is off or the read failed
/// (one stderr line says why, except for a reply that is JSON of the wrong shape). `Err` = a reply
/// body that is not UTF-8, which Python lets escape.
pub(crate) async fn fetch_engine_events(
    env: &Env,
    limit: u32,
    event_name: &str,
    out: &mut Outcome,
) -> Result<Option<Vec<Map<String, Value>>>, String> {
    let limit_text = limit.to_string();
    fetch_engine_events_query(
        env,
        &[("limit", limit_text.as_str()), ("event", event_name)],
        out,
    )
    .await
}

/// [`fetch_engine_events`] with the query the caller names, in the order it names it
/// (`events._fetch_engine_events(limit, component, event_name, status, since_hours)`).
pub(crate) async fn fetch_engine_events_query(
    env: &Env,
    params: &[(&str, &str)],
    out: &mut Outcome,
) -> Result<Option<Vec<Map<String, Value>>>, String> {
    let Some(url) = events::sink_url(env) else {
        return Ok(None);
    };
    if checked_timeout(env)? {
        out.warn(&format!(
            "[event-log] DB read failed: {}",
            in_progress_text()
        ));
        return Ok(None);
    }
    let Some(query) = reqwest::Url::parse_with_params("http://q/", params)
        .ok()
        .and_then(|u| u.query().map(str::to_owned))
    else {
        return Ok(None);
    };
    let span = timeout(env);
    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(span)
        .read_timeout(span)
        .build()
    else {
        return Ok(None);
    };
    let reply = async {
        let resp = client
            .get(format!("{url}?{query}"))
            .send()
            .await
            .map_err(|e| Fetch::Warn(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(Fetch::Warn(format!(
                "HTTP Error {}: {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or_default()
            )));
        }
        let bytes = resp.bytes().await.map_err(|e| Fetch::Warn(e.to_string()))?;
        // `resp.read().decode("utf-8")` raises a UnicodeDecodeError that the `except` clause
        // of `_fetch_engine_events` does not list, so it escapes instead of being a warning
        let text = std::str::from_utf8(&bytes).map_err(|e| {
            Fetch::Raise(format!(
                "UnicodeDecodeError: {}",
                utf8_error_text(&bytes, &e)
            ))
        })?;
        serde_json::from_str::<Value>(text).map_err(|e| Fetch::Warn(e.to_string()))
    }
    .await;
    let body = match reply {
        Ok(body) => body,
        Err(Fetch::Warn(why)) => {
            out.warn(&format!("[event-log] DB read failed: {why}"));
            return Ok(None);
        }
        Err(Fetch::Raise(why)) => return Err(why),
    };
    let Some(entries) = body.get("entries").and_then(Value::as_array) else {
        return Ok(None);
    };
    Ok(Some(
        entries
            .iter()
            .rev()
            .filter_map(Value::as_object)
            .map(normalize)
            .collect(),
    ))
}

/// What `urlopen(url, timeout=float(BORING_EVENT_SINK_TIMEOUT))` raises for a number a socket
/// cannot take, outside the `except` of `_fetch_engine_events`: NaN and a negative are a
/// `ValueError`, one beyond the platform's time range (2**63 ns, 9223372036.854776 s) an
/// `OverflowError`. `Ok(true)` = zero (or -0): a non-blocking connect, which never completes, so
/// `urlopen` raises the `OSError` the `except` does catch.
fn checked_timeout(env: &Env) -> Result<bool, String> {
    let Some(raw) = env.nonempty("BORING_EVENT_SINK_TIMEOUT") else {
        return Ok(false);
    };
    let Ok(parsed) = strip(raw).parse::<f64>() else {
        return Ok(false);
    };
    refused_timeout(parsed)
}

/// [`checked_timeout`] for a number already read; the repair judge's door reads share it.
pub(crate) fn refused_timeout(parsed: f64) -> Result<bool, String> {
    if parsed.is_nan() {
        Err("ValueError: Invalid value NaN (not a number)".to_owned())
    } else if parsed < 0.0 && parsed.is_finite() {
        Err("ValueError: Timeout value out of range".to_owned())
    } else if parsed.abs() >= 9_223_372_036.854_776 {
        Err("OverflowError: timestamp out of range for platform time_t".to_owned())
    } else {
        Ok(parsed == 0.0)
    }
}

/// `str(URLError)` of the refused non-blocking connect: `EINPROGRESS`, whose number is the
/// platform's.
pub(crate) fn in_progress_text() -> String {
    let errno = if cfg!(target_os = "macos") { 36 } else { 115 };
    format!("<urlopen error [Errno {errno}] Operation now in progress>")
}

/// How the engine read fails: a line on stderr and the spool instead, or an exception that ends
/// the run.
enum Fetch {
    Warn(String),
    Raise(String),
}

/// `events.recent_events(limit, event_name=…)`, oldest first: the engine's rows when it answers,
/// else the spool's last `limit` rows of that event. `Err` = a spool read that raised.
pub(crate) async fn recent_events(
    env: &Env,
    limit: u32,
    event_name: &str,
    out: &mut Outcome,
) -> Result<Vec<Map<String, Value>>, String> {
    if let Some(rows) = fetch_engine_events(env, limit, event_name, out).await? {
        return Ok(rows);
    }
    let mut named: Vec<Map<String, Value>> = spool_events(env)?
        .into_iter()
        .filter(|row| row.get("event").and_then(Value::as_str) == Some(event_name))
        .collect();
    let keep_from = named
        .len()
        .saturating_sub(usize::try_from(limit).unwrap_or(usize::MAX));
    Ok(named.split_off(keep_from))
}

/// `events.iter_events()`: the spool's JSON-object lines; `Err` = a read that raised.
pub(crate) fn spool_events(env: &Env) -> Result<Vec<Map<String, Value>>, String> {
    let path = events::spool_path(env);
    if !std::path::Path::new(&path).exists() {
        return Ok(Vec::new());
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let text = String::from_utf8(bytes).map_err(|e| format!("{path} is not UTF-8: {e}"))?;
    Ok(splitlines(&text)
        .into_iter()
        .filter(|line| !strip(line).is_empty())
        .filter_map(|line| match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(map)) => Some(map),
            _ => None,
        })
        .collect())
}

fn text_of(event: &Map<String, Value>, key: &str) -> String {
    event
        .get(key)
        .filter(|v| truthy(v))
        .map(py_str)
        .unwrap_or_default()
}

fn is_failure(event: &Map<String, Value>) -> bool {
    event.get("verifier_status").and_then(Value::as_str) == Some("failed")
        || event.get("status").and_then(Value::as_str) == Some("failed")
}

/// `",".join(event.get("missing_fields") or [])`: `None` where Python's `join` raises.
fn join_missing(value: Option<&Value>) -> Option<String> {
    let Some(v) = value.filter(|v| truthy(v)) else {
        return Some(String::new());
    };
    match v {
        Value::Array(items) => items
            .iter()
            .map(|i| i.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .map(|s| s.join(",")),
        Value::String(s) => Some(s.chars().map(String::from).collect::<Vec<_>>().join(",")),
        Value::Object(map) => Some(map.keys().cloned().collect::<Vec<_>>().join(",")),
        _ => None,
    }
}

fn env_int(env: &Env, name: &str, default: i64) -> Result<i64, String> {
    match env.nonempty(name) {
        None => Ok(default),
        Some(raw) => strip(raw)
            .replace('_', "")
            .parse::<i64>()
            .map_err(|_| format!("{name}={raw:?} is not an integer")),
    }
}

/// Where `items[-limit:]` starts: 0 is the whole list, a negative limit drops that many from the front.
fn tail_start(len: usize, limit: i64) -> usize {
    match limit {
        n if n > 0 => len.saturating_sub(usize::try_from(n).unwrap_or(usize::MAX)),
        0 => 0,
        n => len.min(usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX)),
    }
}

/// A run that spent tokens and ended with no verdict says nothing about the note, so it must not
/// replace the session's earlier verdict (a failure, then one of these, would read as none).
fn is_unfinished(event: &Map<String, Value>) -> bool {
    event
        .get("reason")
        .and_then(Value::as_str)
        .is_some_and(|r| UNFINISHED_REASONS.contains(&r))
}

/// `--recent-resolution-failures [--max N] [--hours H]`: exit 0 = none, 1 = some, 2 = the log could
/// not be read (engine down or wrong shape; spool-only with no file) — never a 0 read from nothing.
pub async fn recent_resolution_failures(env: &Env, max: i64, hours: Option<i64>) -> Outcome {
    let hours = match hours {
        Some(h) => h,
        None => match env_int(env, "BORING_EVENT_RECENT_HOURS", DEFAULT_RECENT_HOURS) {
            Ok(h) => h,
            Err(e) => return crash(&e),
        },
    };
    let Some(cutoff) = Span::try_hours(hours).and_then(|s| Utc::now().checked_sub_signed(s)) else {
        return crash("hours out of range");
    };
    if events::sink_url(env).is_some()
        && let Err(e) = events::sink_timeout(env)
    {
        return crash(&e);
    }
    let mut out = Outcome::default();
    let limit = READ_LIMIT.to_string();
    let params = [("limit", limit.as_str()), ("event", "distill_resolution")];
    let rows = match read_log_strict(env, &params, &mut out).await {
        Ok(rows) => rows,
        Err(why) => return unmeasured(&why),
    };
    let mut latest: Vec<((String, String), usize)> = Vec::new();
    let mut anonymous: Vec<usize> = Vec::new();
    for (idx, event) in rows.iter().enumerate() {
        if event.get("event").and_then(Value::as_str) != Some("distill_resolution")
            || is_unfinished(event)
        {
            continue;
        }
        if let Some(ts) = parse_ts(&text_of(event, "ts"))
            && ts < cutoff
        {
            continue;
        }
        let session = ["session_id", "run_id"]
            .iter()
            .find_map(|k| event.get(*k).filter(|v| truthy(v)));
        let Some(session) = session else {
            if is_failure(event) {
                anonymous.push(idx);
            }
            continue;
        };
        let key = (py_str(session), text_of(event, "resolution"));
        match latest.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = idx,
            None => latest.push((key, idx)),
        }
    }
    let mut failures: Vec<usize> = anonymous
        .into_iter()
        .chain(
            latest
                .into_iter()
                .map(|(_, i)| i)
                .filter(|i| is_failure(&rows[*i])),
        )
        .collect();
    failures.sort_unstable();
    let failures = &failures[tail_start(failures.len(), max)..];
    let log = events::spool_path(env);
    if failures.is_empty() {
        out.stdout = format!("resolution_quality recent_failures=0 log={log}\n");
        return out;
    }
    out.stdout = format!(
        "resolution_quality recent_failures={} log={log}\n",
        failures.len()
    );
    for &idx in failures {
        let event = &rows[idx];
        let shown = |key: &str| event.get(key).map_or_else(String::new, py_str);
        let Some(missing) = join_missing(event.get("missing_fields")) else {
            out.stderr.push_str("[events] can only join an iterable\n");
            out.exit = 1;
            return out;
        };
        let _ = writeln!(
            out.stdout,
            "  session={} resolution={} remember={} missing={missing}",
            shown("session_id"),
            shown("resolution"),
            shown("remember_status"),
        );
    }
    out.exit = 1;
    out
}

/// A read that gave no answer: exit 2, which doctor folds into a red "cannot measure" line. Exit 1
/// is kept for "there are failures", so an unreadable log can never look like either 0 or 1.
fn unmeasured(msg: &str) -> Outcome {
    Outcome {
        stdout: String::new(),
        stderr: format!("[events] {msg}\n"),
        exit: 2,
    }
}

/// The rows a doctor check reads, with no fall-back that turns "cannot read" into "none": from the
/// engine when the sink has one (a failed or oddly shaped answer is `Err`), from the spool only when
/// the sink is spool-only (a path with no file is `Err`; an empty file is no rows). Shared by d4 and d4c.
async fn read_log_strict(
    env: &Env,
    params: &[(&str, &str)],
    out: &mut Outcome,
) -> Result<Vec<Map<String, Value>>, String> {
    let log = events::spool_path(env);
    if events::sink_url(env).is_some() {
        // The engine is the store. The spool holds rows only where a write to the engine failed, so
        // reading it in place of a failed engine read would turn "cannot read" into "none".
        match fetch_engine_events_query(env, params, out).await {
            Ok(Some(rows)) => Ok(rows),
            Ok(None) => {
                let why = out
                    .stderr
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("the reply had no entries list");
                Err(format!("engine read failed — {why}"))
            }
            Err(e) => Err(format!("engine read failed — {e}")),
        }
    } else if std::path::Path::new(&log).exists() {
        spool_events(env)
    } else {
        // A path with no file cannot be told from a path with a letter wrong; an empty file is "none".
        Err(format!("cannot measure — no log file at {log}"))
    }
}

/// `recent-card-press-failures [--max N] [--hours H]`: the `card_press_failed` 사건 of the last
/// hours: from the engine when the sink reads it (a failed or oddly shaped answer is exit 2, never
/// a fall-back to the spool), from the spool only when the sink is spool-only. Exit 0 = none,
/// 1 = some (the count and the window on the first line, then the newest `max` as stage · reason),
/// 2 = the log could not be read.
pub async fn recent_card_press_failures(env: &Env, max: i64, hours: Option<i64>) -> Outcome {
    let hours = match hours {
        Some(h) => h,
        None => match env_int(env, "BORING_EVENT_RECENT_HOURS", DEFAULT_RECENT_HOURS) {
            Ok(h) => h,
            Err(e) => return unmeasured(&e),
        },
    };
    if hours < 1 {
        return unmeasured(&format!("hours must be at least 1, got {hours}"));
    }
    let Some(cutoff) = Span::try_hours(hours).and_then(|s| Utc::now().checked_sub_signed(s)) else {
        return unmeasured("hours out of range");
    };
    if events::sink_url(env).is_some()
        && let Err(e) = events::sink_timeout(env)
    {
        return unmeasured(&e);
    }
    let mut out = Outcome::default();
    let limit = READ_LIMIT.to_string();
    let since = hours.to_string();
    let mut params = vec![("limit", limit.as_str()), ("event", CARD_PRESS_FAILED)];
    // the window rides on the engine request; the spool has no such query, so it is cut below too
    if hours <= MAX_SINCE_HOURS {
        params.push(("since_hours", since.as_str()));
    }
    let log = events::spool_path(env);
    let rows = match read_log_strict(env, &params, &mut out).await {
        Ok(rows) => rows,
        Err(why) => return unmeasured(&why),
    };
    // a row whose time cannot be read cannot be placed outside the window, so it counts (as d4 does)
    let failures: Vec<&Map<String, Value>> = rows
        .iter()
        .filter(|e| e.get("event").and_then(Value::as_str) == Some(CARD_PRESS_FAILED))
        .filter(|e| parse_ts(&text_of(e, "ts")).is_none_or(|ts| ts >= cutoff))
        .collect();
    out.stdout = format!(
        "{} card press failure(s) in the last {hours}h log={log}\n",
        failures.len()
    );
    if failures.is_empty() {
        return out;
    }
    for event in &failures[tail_start(failures.len(), max)..] {
        let shown = |key: &str| event.get(key).map_or_else(String::new, py_str);
        let _ = writeln!(
            out.stdout,
            "  stage={} reason={}",
            shown("stage"),
            shown("reason")
        );
    }
    out.exit = 1;
    out
}

// ───────────────────────── the eval gate ─────────────────────────

/// `gh` argv tail → (return code, output). The seam the unit tests replace.
pub type GhCall<'a> = &'a dyn Fn(&[String]) -> (i32, String);

#[derive(Debug, PartialEq, Eq)]
pub enum GateState {
    Fresh(i64),
    Stale(i64),
    Failed(String, i64),
    Unmeasurable(String),
}

fn py_list_repr(args: &[String]) -> String {
    let items: Vec<String> = args.iter().map(|a| format!("'{a}'")).collect();
    format!("[{}]", items.join(", "))
}

/// `events._run_gh`: `gh` from PATH, 30 seconds. A start failure or a timeout is (127, why).
#[must_use]
pub fn run_gh(args: &[String]) -> (i32, String) {
    use std::os::unix::process::ExitStatusExt as _;
    let mut child = match std::process::Command::new("gh")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            let why = match e.kind() {
                std::io::ErrorKind::NotFound => {
                    "FileNotFoundError: [Errno 2] No such file or directory: 'gh'".to_owned()
                }
                std::io::ErrorKind::PermissionDenied => {
                    "PermissionError: [Errno 13] Permission denied: 'gh'".to_owned()
                }
                _ => format!("OSError: {e}"),
            };
            return (127, why);
        }
    };
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= GH_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                let mut full = vec!["gh".to_owned()];
                full.extend_from_slice(args);
                return (
                    127,
                    format!(
                        "TimeoutExpired: Command '{}' timed out after 30 seconds",
                        py_list_repr(&full)
                    ),
                );
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return (127, format!("OSError: {e}")),
        }
    };
    let code = status
        .code()
        .or_else(|| status.signal().map(|s| -s))
        .unwrap_or(-1);
    let (out, err) = (
        stdout.join().unwrap_or_default(),
        stderr.join().unwrap_or_default(),
    );
    if code == 0 {
        (code, out)
    } else {
        (code, strip(&err).to_owned())
    }
}

fn gh_json(gh: GhCall<'_>, args: &[String]) -> Result<Value, String> {
    let (code, out) = gh(args);
    if code != 0 {
        return Err(format!(
            "gh failed ({code}): {}",
            out.chars().take(120).collect::<String>()
        ));
    }
    serde_json::from_str(&out).map_err(|_| "gh output is not JSON".to_owned())
}

/// `events._parse_gate_job`: `None` = this run says nothing about the gate, keep walking.
fn parse_gate_job(jobs: &Value, now: DateTime<Utc>, limit: i64) -> Option<GateState> {
    let first = jobs
        .get("jobs")
        .and_then(Value::as_array)
        .and_then(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .find(|j| j.get("name").and_then(Value::as_str) == Some(GATE_JOB))
        })?;
    let conclusion = first
        .get("conclusion")
        .filter(|v| truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if conclusion != "success" && conclusion != "failure" {
        return None;
    }
    let Some(done) = parse_ts(&text_of(first, "completed_at")) else {
        return Some(GateState::Unmeasurable(format!(
            "job {GATE_JOB} has no completed_at"
        )));
    };
    // `timedelta.days` floors, so a completion in the future reads as a negative day count.
    let micros = (now - done).num_microseconds().unwrap_or(i64::MAX);
    let days = micros.div_euclid(86_400_000_000);
    if conclusion != "success" {
        return Some(GateState::Failed(conclusion, days));
    }
    Some(if days > limit {
        GateState::Stale(days)
    } else {
        GateState::Fresh(days)
    })
}

/// `events.eval_gate_state`: the newest finished `ci.yml` runs on main, the first whose
/// `eval-gate` job succeeded or failed.
pub fn eval_gate_state(gh: GhCall<'_>, now: DateTime<Utc>, limit: i64) -> GateState {
    let runs_path = format!(
        "repos/{{owner}}/{{repo}}/actions/workflows/{GATE_WORKFLOW}/runs?branch=main&status=completed&per_page=20"
    );
    let runs = match gh_json(gh, &["api".to_owned(), runs_path]) {
        Ok(runs) => runs,
        Err(why) => return GateState::Unmeasurable(why),
    };
    let ids: Vec<String> = runs
        .get("workflow_runs")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .filter_map(|r| r.get("id").filter(|v| truthy(v)).map(py_str))
                .collect()
        })
        .unwrap_or_default();
    for id in &ids {
        let path = format!("repos/{{owner}}/{{repo}}/actions/runs/{id}/jobs");
        let jobs = match gh_json(gh, &["api".to_owned(), path]) {
            Ok(jobs) => jobs,
            Err(why) => return GateState::Unmeasurable(why),
        };
        if let Some(state) = parse_gate_job(&jobs, now, limit) {
            return state;
        }
    }
    GateState::Unmeasurable(format!(
        "no run of the last {} has a finished {GATE_JOB} job",
        ids.len()
    ))
}

/// `events.gate_line`: (ok, line).
#[must_use]
pub fn gate_line(state: &GateState, limit: i64) -> (bool, String) {
    match state {
        GateState::Fresh(days) => (
            true,
            format!("gate={GATE_JOB} fresh ({days}d ago, <= {limit}d)"),
        ),
        GateState::Stale(days) => (
            false,
            format!("gate={GATE_JOB} stale: last success {days}d ago (> {limit}d)"),
        ),
        GateState::Failed(conclusion, days) => (
            false,
            format!("gate={GATE_JOB} {conclusion} in latest main run ({days}d ago)"),
        ),
        GateState::Unmeasurable(reason) => (
            false,
            format!("gate={GATE_JOB} 못 잼 (unmeasurable): {reason}"),
        ),
    }
}

/// `--stale-gates`: the line, exit 0 when the gate is fresh and 1 otherwise.
pub fn stale_gates(env: &Env, gh: GhCall<'_>, now: DateTime<Utc>) -> Outcome {
    let limit = match env_int(env, "BORING_GATE_STALE_DAYS", DEFAULT_GATE_STALE_DAYS) {
        Ok(l) => l,
        Err(e) => return crash(&e),
    };
    let (ok, line) = gate_line(&eval_gate_state(gh, now, limit), limit);
    Outcome {
        stdout: format!("{line}\n"),
        stderr: String::new(),
        exit: i32::from(!ok),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn fields_are_json_when_they_can_be() {
        assert_eq!(parse_field("n=3").unwrap(), ("n".into(), Value::from(3)));
        assert_eq!(
            parse_field(" k = x y").unwrap().1,
            Value::String(" x y".into())
        );
        assert_eq!(parse_field("e=  ").unwrap().1, Value::String(String::new()));
        assert!(parse_field("novalue").is_err());
        assert!(parse_field(" =1").is_err());
    }

    /// d4's exit for a spool holding these rows of session `s`, oldest first.
    fn d4(rows: &[Value]) -> i32 {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.ndjson");
        let now = Utc::now().to_rfc3339();
        let lines: Vec<String> = rows
            .iter()
            .map(|r| {
                let mut r = r.clone();
                r["ts"] = Value::String(now.clone());
                r["event"] = Value::String("distill_resolution".into());
                r["session_id"] = Value::String("s".into());
                r["resolution"] = Value::String("evidence".into());
                r.to_string()
            })
            .collect();
        std::fs::write(&log, lines.join("\n")).unwrap();
        let log = log.to_string_lossy().into_owned();
        let env = Env::from_pairs(&[("BORING_EVENT_SINK", "spool"), ("BORING_EVENT_LOG", &log)]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(recent_resolution_failures(&env, 3, Some(1)))
            .exit
    }

    fn failed() -> Value {
        serde_json::json!({"status": "failed", "verifier_status": "failed"})
    }

    fn unfinished(reason: &str) -> Value {
        serde_json::json!({"status": "ok", "verifier_status": "skipped", "reason": reason})
    }

    #[test]
    fn a_run_with_no_verdict_after_a_failure_leaves_it_red() {
        for reason in UNFINISHED_REASONS {
            assert_eq!(d4(&[failed(), unfinished(reason)]), 1, "{reason}");
        }
    }

    #[test]
    fn a_real_success_after_a_failure_goes_green_whatever_came_between() {
        let pass = serde_json::json!({"status": "ok", "verifier_status": "pass", "remember_status": "remembered"});
        assert_eq!(d4(&[failed(), unfinished("draft_unusable"), pass]), 0);
    }

    #[test]
    fn only_runs_with_no_verdict_stay_green() {
        let rows: Vec<Value> = UNFINISHED_REASONS.iter().map(|r| unfinished(r)).collect();
        assert_eq!(d4(&rows), 0);
        // a skip the model chose is a verdict about the session and still replaces a failure
        assert_eq!(d4(&[failed(), unfinished("llm_skip")]), 0);
    }

    /// `recent-card-press-failures` against a spool of `(event, hours ago)` rows (each a press
    /// failure of stage `stage-N` unless the event is another one).
    fn press(rows: &[(&str, i64)], hours: i64, max: i64) -> Outcome {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.ndjson");
        let lines: Vec<String> = rows
            .iter()
            .enumerate()
            .map(|(n, (event, ago))| {
                let ts = (Utc::now() - Span::hours(*ago)).to_rfc3339();
                serde_json::json!({
                    "ts": ts, "component": "slack-card", "event": event, "status": "ok",
                    "stage": format!("stage-{n}"), "card_ts": "1.2", "idx": 0,
                    "reason": format!("reason {n}"),
                })
                .to_string()
            })
            .collect();
        std::fs::write(&log, lines.join("\n")).unwrap();
        press_at(&log.to_string_lossy(), hours, max)
    }

    fn press_at(log: &str, hours: i64, max: i64) -> Outcome {
        let env = Env::from_pairs(&[("BORING_EVENT_SINK", "spool"), ("BORING_EVENT_LOG", log)]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(recent_card_press_failures(&env, max, Some(hours)))
    }

    #[test]
    fn a_press_failure_in_the_window_is_rc1_with_count_and_window_on_one_line() {
        let out = press(&[("card_press_failed", 1), ("card_press_failed", 2)], 24, 3);
        assert_eq!(out.exit, 1, "{}", out.stdout);
        let first = out.stdout.lines().next().unwrap();
        assert!(
            first.starts_with("2 card press failure(s) in the last 24h"),
            "{first}"
        );
        assert!(out.stdout.contains("stage=stage-0 reason=reason 0"));
        assert!(out.stdout.contains("stage=stage-1 reason=reason 1"));
    }

    #[test]
    fn max_keeps_the_newest_lines_but_the_count_stays_whole() {
        let out = press(&[("card_press_failed", 3), ("card_press_failed", 1)], 24, 1);
        assert_eq!(out.exit, 1);
        assert!(out.stdout.starts_with("2 card press failure(s)"));
        assert!(out.stdout.contains("stage=stage-1"));
        assert!(!out.stdout.contains("stage=stage-0"));
    }

    #[test]
    fn no_press_failure_is_rc0_and_other_events_do_not_count() {
        let out = press(&[("card_press_done", 1), ("distill_resolution", 1)], 24, 3);
        assert_eq!(out.exit, 0, "{}", out.stdout);
        assert!(
            out.stdout
                .starts_with("0 card press failure(s) in the last 24h")
        );
    }

    #[test]
    fn control_a_failure_outside_the_window_is_rc0() {
        let out = press(&[("card_press_failed", 30)], 24, 3);
        assert_eq!(out.exit, 0, "{}", out.stdout);
        assert!(
            out.stdout
                .starts_with("0 card press failure(s) in the last 24h")
        );
    }

    /// `recent-card-press-failures` with the engine on (sink db) at `url`, and no spool at all.
    fn press_engine(url: &str) -> Outcome {
        let dir = tempfile::tempdir().unwrap();
        let log = dir
            .path()
            .join("no-such.ndjson")
            .to_string_lossy()
            .into_owned();
        let env = Env::from_pairs(&[
            ("BORING_EVENT_SINK", "db"),
            ("BORING_EVENT_SINK_URL", url),
            ("BORING_EVENT_LOG", &log),
        ]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(recent_card_press_failures(&env, 3, Some(24)))
    }

    /// An engine on a loopback port that answers one request with `body` (HTTP 200).
    fn engine_answering(body: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/events", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        url
    }

    #[test]
    fn a_dead_engine_is_rc2_not_a_zero_read_from_a_missing_spool() {
        let out = press_engine("http://127.0.0.1:1/events");
        assert_eq!(out.exit, 2, "{}", out.stdout);
        assert_eq!(out.stdout, "");
        assert!(out.stderr.contains("engine read failed"), "{}", out.stderr);
    }

    #[test]
    fn an_engine_answer_of_the_wrong_shape_is_rc2() {
        for body in ["not json", r#"{"rows": []}"#, "[]"] {
            let out = press_engine(&engine_answering(body));
            assert_eq!(out.exit, 2, "{body}: {}", out.stdout);
            assert_eq!(out.stdout, "", "{body}");
            assert!(
                out.stderr.contains("engine read failed"),
                "{body}: {}",
                out.stderr
            );
        }
    }

    #[test]
    fn an_engine_answer_with_no_failure_is_rc0() {
        let out = press_engine(&engine_answering(r#"{"entries": []}"#));
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert!(
            out.stdout
                .starts_with("0 card press failure(s) in the last 24h")
        );
    }

    /// `recent-resolution-failures` with the engine on (sink db) at `url`, and no spool at all.
    fn d4_engine(url: &str) -> Outcome {
        let dir = tempfile::tempdir().unwrap();
        let log = dir
            .path()
            .join("no-such.ndjson")
            .to_string_lossy()
            .into_owned();
        d4_env(&[
            ("BORING_EVENT_SINK", "db"),
            ("BORING_EVENT_SINK_URL", url),
            ("BORING_EVENT_LOG", &log),
        ])
    }

    fn d4_env(pairs: &[(&str, &str)]) -> Outcome {
        let env = Env::from_pairs(pairs);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(recent_resolution_failures(&env, 3, Some(24)))
    }

    #[test]
    fn d4_a_dead_engine_is_rc2_not_a_zero_read_from_a_missing_spool() {
        let out = d4_engine("http://127.0.0.1:1/events");
        assert_eq!(out.exit, 2, "{}", out.stdout);
        assert_eq!(out.stdout, "");
        assert!(out.stderr.contains("engine read failed"), "{}", out.stderr);
    }

    #[test]
    fn d4_an_engine_answer_of_the_wrong_shape_is_rc2() {
        for body in ["not json", r#"{"rows": []}"#, "[]"] {
            let out = d4_engine(&engine_answering(body));
            assert_eq!(out.exit, 2, "{body}: {}", out.stdout);
            assert_eq!(out.stdout, "", "{body}");
            assert!(
                out.stderr.contains("engine read failed"),
                "{body}: {}",
                out.stderr
            );
        }
    }

    #[test]
    fn d4_an_engine_answer_with_no_rows_is_rc0() {
        let out = d4_engine(&engine_answering(r#"{"entries": []}"#));
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert!(
            out.stdout
                .starts_with("resolution_quality recent_failures=0"),
            "{}",
            out.stdout
        );
    }

    #[test]
    fn d4_in_spool_mode_a_missing_log_is_rc2_with_its_path_and_an_empty_one_is_rc0() {
        let dir = tempfile::tempdir().unwrap();
        let wrong = dir.path().join("one.ndjsn").to_string_lossy().into_owned();
        let out = d4_env(&[("BORING_EVENT_SINK", "spool"), ("BORING_EVENT_LOG", &wrong)]);
        assert_eq!(out.exit, 2, "{}", out.stdout);
        assert_eq!(out.stdout, "");
        assert!(
            out.stderr
                .contains(&format!("cannot measure — no log file at {wrong}")),
            "{}",
            out.stderr
        );
        let empty = dir.path().join("empty.ndjson");
        std::fs::write(&empty, "").unwrap();
        let empty = empty.to_string_lossy().into_owned();
        let out = d4_env(&[("BORING_EVENT_SINK", "spool"), ("BORING_EVENT_LOG", &empty)]);
        assert_eq!(out.exit, 0, "{}", out.stderr);
    }

    #[test]
    fn in_spool_mode_a_missing_log_is_rc2_with_its_path_not_a_zero() {
        let dir = tempfile::tempdir().unwrap();
        // the file that holds the failure is one.ndjson; the path handed over has a letter missing
        std::fs::write(
            dir.path().join("one.ndjson"),
            serde_json::json!({"ts": Utc::now().to_rfc3339(), "event": "card_press_failed",
                "stage": "s", "reason": "r"})
            .to_string(),
        )
        .unwrap();
        let wrong = dir.path().join("one.ndjsn").to_string_lossy().into_owned();
        let out = press_at(&wrong, 24, 3);
        assert_eq!(out.exit, 2, "{}", out.stdout);
        assert_eq!(out.stdout, "");
        assert!(
            out.stderr
                .contains(&format!("cannot measure — no log file at {wrong}")),
            "{}",
            out.stderr
        );
    }

    #[test]
    fn in_spool_mode_an_empty_log_file_is_none_rc0() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("empty.ndjson");
        std::fs::write(&log, "").unwrap();
        let out = press_at(&log.to_string_lossy(), 24, 3);
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert!(
            out.stdout
                .starts_with("0 card press failure(s) in the last 24h log="),
            "{}",
            out.stdout
        );
    }

    #[test]
    fn a_window_of_no_hours_is_rc2_not_a_clean_zero() {
        let out = press(&[("card_press_failed", 1)], 0, 3);
        assert_eq!(out.exit, 2, "{}", out.stdout);
        assert!(out.stderr.contains("at least 1"), "{}", out.stderr);
    }

    #[test]
    fn an_unreadable_spool_is_rc2_not_zero() {
        let dir = tempfile::tempdir().unwrap();
        // a directory where the log should be: it exists, and reading it fails
        let out = press_at(&dir.path().to_string_lossy(), 24, 3);
        assert_eq!(out.exit, 2, "{}", out.stdout);
        assert_eq!(out.stdout, "");
        assert!(out.stderr.contains("cannot read"), "{}", out.stderr);
    }

    #[test]
    fn timestamps_read_like_fromisoformat() {
        let utc = |s: &str| parse_ts(s).map(|t| t.to_rfc3339());
        assert_eq!(
            utc("2026-12-10T08:00:00Z").as_deref(),
            Some("2026-12-10T08:00:00+00:00")
        );
        assert_eq!(
            utc("2026-12-10T17:00:00+09:00").as_deref(),
            Some("2026-12-10T08:00:00+00:00")
        );
        assert_eq!(
            utc("2026-12-10 08:00:00.5").as_deref(),
            Some("2026-12-10T08:00:00.500+00:00")
        );
        assert_eq!(
            utc("2026-12-10").as_deref(),
            Some("2026-12-10T00:00:00+00:00")
        );
        assert_eq!(utc("not a time"), None);
        assert_eq!(utc(""), None);
    }

    #[test]
    fn a_missing_gh_is_a_measurement_failure_not_a_pass() {
        let gone = |_: &[String]| (127, "FileNotFoundError: gone".to_owned());
        let state = eval_gate_state(&gone, Utc::now(), 7);
        assert_eq!(
            gate_line(&state, 7),
            (
                false,
                "gate=eval-gate 못 잼 (unmeasurable): gh failed (127): FileNotFoundError: gone"
                    .to_owned()
            )
        );
    }
}
