//! `drudge doctor-probe midpoint` — `scripts/uptake-verdict.py --midpoint`, answered by the engine:
//! the one-time progress gate of the injection verdict (docs/PRD.md §2). Reads the engine's
//! `/events` for the three kinds the verdict reads, keeps what was observed after the ledger
//! repair, counts scored sessions per adapter, and says whether each cleared the floor.
//!
//! Exit codes and wording are the script's: 0 floor met, 3 short, 4 nothing readable, 5 outside the
//! gate's window (silent by contract), 2 engine unreachable. Python's uncaught exceptions are
//! exit 1 with nothing on stdout. Output order is Python's too: stderr lines first, then the one
//! stdout line the script prints before it buffers out. Where Python takes a value this does not
//! model (an `agent` that is not text, a `session_id` that is a list), the run ends as a crash
//! rather than guessing.

use crate::hook::pyfmt::{py_str, truthy};
use crate::hook::{Env, Outcome};
use crate::verdict_window::{
    LEDGER_REPAIR_AT, MIDPOINT, MIDPOINT_MIN_SCORED, Raised, VERDICT_EVENT_NAMES, WINDOW_SINCE,
    WINDOW_UNTIL, day_start_epoch, instant, py_repr, window_day, window_today,
};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::time::Duration;

const DEFAULT_URL: &str = "http://127.0.0.1:7700";
const EVENT_LIMIT: u32 = 5000;
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

struct Page {
    entries: Vec<Map<String, Value>>,
    maybe_truncated: bool,
    limit_applied: String,
}

/// `uptake-verdict.hours_since`: whole hours from the start of the window until now, rounded up
/// and padded by one so the request can only be wider than the window.
fn hours_since(now: DateTime<Utc>) -> Option<i64> {
    let start = day_start_epoch(WINDOW_SINCE)?;
    #[allow(clippy::cast_precision_loss)]
    let hours = (now.timestamp() - start) as f64 / 3600.0
        + f64::from(now.timestamp_subsec_micros()) / 3.6e9;
    #[allow(clippy::cast_possible_truncation)]
    Some(1.max(hours.ceil() as i64 + 1))
}

/// One `/events` page, or the reason it could not be had (the text after the URL on the line
/// Python prints).
async fn fetch_page(
    base: &str,
    name: &str,
    since_hours: i64,
) -> Result<Result<Page, Raised>, (String, String)> {
    let url = format!(
        "{}/events?limit={EVENT_LIMIT}&since_hours={since_hours}&event={name}",
        base.trim_end_matches('/')
    );
    let down = |why: String| (url.clone(), why);
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .map_err(|e| down(e.to_string()))?;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| down(format!("<urlopen error {e}>")))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(down(format!(
            "HTTP Error {}: {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or_default()
        )));
    }
    let bytes = resp.bytes().await.map_err(|e| down(e.to_string()))?;
    let text = std::str::from_utf8(&bytes).map_err(|e| down(e.to_string()))?;
    let body: Value = serde_json::from_str(text).map_err(|e| down(e.to_string()))?;
    Ok(read_body(&body))
}

/// `body.get("entries") or []`, `bool(body.get("maybe_truncated"))`, `body.get("limit_applied")`.
fn read_body(body: &Value) -> Result<Page, Raised> {
    let Some(map) = body.as_object() else {
        return Err(Raised("AttributeError: the reply is not an object"));
    };
    let entries = match map.get("entries") {
        None => Vec::new(),
        Some(v) if !truthy(v) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| {
                i.as_object()
                    .cloned()
                    .ok_or(Raised("AttributeError: an entry is not an object"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(Raised("AttributeError: entries is not a list")),
    };
    Ok(Page {
        entries,
        maybe_truncated: map.get("maybe_truncated").is_some_and(truthy),
        limit_applied: map
            .get("limit_applied")
            .map_or_else(|| "None".to_owned(), py_str),
    })
}

fn crashed(why: &Raised, stderr: &str) -> Outcome {
    Outcome {
        stdout: String::new(),
        stderr: format!("{stderr}[doctor-probe] {}\n", why.0),
        exit: 1,
    }
}

/// `attributes` as `(row.get("attributes") or {})`: an object, or nothing; any other truthy value
/// is where Python's `.get` raises.
fn attributes(row: &Map<String, Value>) -> Result<Option<&Map<String, Value>>, Raised> {
    match row.get("attributes") {
        None => Ok(None),
        Some(v) if !truthy(v) => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m)),
        Some(_) => Err(Raised("AttributeError: attributes is not an object")),
    }
}

/// `"used_control_prompts" in (row.get("attributes") or {})`.
fn attributes_hold(row: &Map<String, Value>, key: &str) -> Result<bool, Raised> {
    match row.get("attributes") {
        None => Ok(false),
        Some(v) if !truthy(v) => Ok(false),
        Some(Value::Object(m)) => Ok(m.contains_key(key)),
        Some(Value::Array(items)) => Ok(items.iter().any(|i| i.as_str() == Some(key))),
        Some(Value::String(s)) => Ok(s.contains(key)),
        Some(_) => Err(Raised("TypeError: attributes is not a container")),
    }
}

/// `row.get(key) or attributes.get(key)`.
fn field_or_attribute<'a>(
    row: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a Value>, Raised> {
    if let Some(v) = row.get(key).filter(|v| truthy(v)) {
        return Ok(Some(v));
    }
    Ok(attributes(row)?
        .and_then(|m| m.get(key))
        .filter(|v| truthy(v)))
}

/// `verdict_core.collect`: scored sessions per adapter inside the window, and how many rows were
/// skipped for predating the per-prompt control counter.
fn collect(rows: &[&Map<String, Value>]) -> Result<(BTreeMap<String, usize>, usize), Raised> {
    let mut sessions: BTreeMap<String, HashSet<String>> = BTreeMap::new();
    let mut skipped_old = 0;
    for (n, row) in rows.iter().enumerate() {
        if row.get("event").and_then(Value::as_str) != Some("injection_uptake") {
            continue;
        }
        let observed = window_day(row.get("observed_at"))?;
        if observed.as_str() < WINDOW_SINCE || observed.as_str() > WINDOW_UNTIL {
            continue;
        }
        let who = match field_or_attribute(row, "agent")? {
            None => "unknown".to_owned(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(Raised("TypeError: agent is not text")),
        };
        let has_control = row
            .get("used_control_prompts")
            .is_some_and(|v| !v.is_null())
            || attributes_hold(row, "used_control_prompts")?;
        if !has_control {
            skipped_old += 1;
            continue;
        }
        let key = match field_or_attribute(row, "session_id")? {
            None => format!("row:{n}"),
            Some(Value::Array(_) | Value::Object(_)) => {
                return Err(Raised("TypeError: unhashable type"));
            }
            Some(v) => v.to_string(),
        };
        sessions.entry(who).or_default().insert(key);
    }
    Ok((
        sessions
            .into_iter()
            .map(|(who, keys)| (who, keys.len()))
            .collect(),
        skipped_old,
    ))
}

/// `verdict_core.partition_at_repair`: rows observed at or after the repair, and the rest (a stamp
/// that will not parse counts as before).
type Rows<'a> = Vec<&'a Map<String, Value>>;

fn after_repair(rows: &[Map<String, Value>]) -> (Rows<'_>, Rows<'_>) {
    let edge = instant(Some(&Value::String(LEDGER_REPAIR_AT.to_owned())));
    let (mut pre, mut post) = (Vec::new(), Vec::new());
    for row in rows {
        let at = instant(row.get("observed_at"));
        match (at, edge) {
            (Some(at), Some(edge)) if at >= edge => post.push(row),
            _ => pre.push(row),
        }
    }
    (post, pre)
}

/// `uptake-verdict.py --midpoint`.
pub async fn midpoint(env: &Env, now: DateTime<Utc>) -> Outcome {
    let base = env.nonempty("BORING_URL").unwrap_or(DEFAULT_URL).to_owned();
    let Some(since_hours) = hours_since(now) else {
        return crashed(&Raised("the window start is not a date"), "");
    };
    let mut stderr = String::new();
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    let mut truncated: Vec<String> = Vec::new();
    for name in VERDICT_EVENT_NAMES {
        let page = match fetch_page(&base, name, since_hours).await {
            Err((url, why)) => {
                let _ = writeln!(
                    stderr,
                    "[uptake-verdict] engine unreachable at {url}: {why}"
                );
                return Outcome {
                    stdout: String::new(),
                    stderr,
                    exit: 2,
                };
            }
            Ok(Err(why)) => return crashed(&why, &stderr),
            Ok(Ok(page)) => page,
        };
        let mut others: Vec<(String, String)> = Vec::new();
        for entry in &page.entries {
            let event = entry.get("event");
            if matches!(event, Some(Value::Array(_) | Value::Object(_))) {
                return crashed(&Raised("TypeError: unhashable type"), &stderr);
            }
            let tagged = event.map_or_else(|| "null".to_owned(), Value::to_string);
            let shown = event.map_or_else(|| "None".to_owned(), py_str);
            if event.and_then(Value::as_str) != Some(name)
                && !others.iter().any(|(t, _)| *t == tagged)
            {
                others.push((tagged, shown));
            }
        }
        if !others.is_empty() {
            let mut shown: Vec<String> = others.into_iter().map(|(_, s)| s).collect();
            shown.sort();
            let _ = writeln!(
                stderr,
                "[uptake-verdict] asked /events for {} and got {} as well — the filter did not apply. The counts below are over the whole feed, not that event.",
                py_repr(name),
                shown.join(", ")
            );
        }
        if page.maybe_truncated {
            truncated.push(format!(
                "{name}={} (limit_applied={})",
                page.entries.len(),
                page.limit_applied
            ));
        }
        rows.extend(page.entries);
    }
    if !truncated.is_empty() {
        let _ = writeln!(
            stderr,
            "[uptake-verdict] the event feed came back full — {}. There may be more of the window behind it; the counts below are a lower bound, not the sample. §2 is a contract about a population, and a truncated one is not it.",
            truncated.join(", ")
        );
    }
    let (post, pre) = after_repair(&rows);
    if let Err(why) = collect(&pre) {
        return crashed(&why, &stderr);
    }
    let (per_agent, skipped_old) = match collect(&post) {
        Ok(found) => found,
        Err(why) => return crashed(&why, &stderr),
    };
    let mut stdout = String::new();
    if skipped_old > 0 {
        let _ = writeln!(
            stdout,
            "[uptake-verdict] {skipped_old}건 제외 — per-prompt 대조가 없던 시기의 이벤트 (0 으로 세면 우연율이 0 인 것처럼 읽힌다)"
        );
    }
    let today = window_today(env.nonempty("BORING_TODAY"), now, &mut stderr);
    let exit = gate(&today, &per_agent, skipped_old, &mut stderr);
    Outcome {
        stdout,
        stderr,
        exit,
    }
}

/// `uptake-verdict._midpoint`: the exit code, with its lines on `stderr`.
fn gate(
    today: &str,
    per_agent: &BTreeMap<String, usize>,
    skipped_old: usize,
    stderr: &mut String,
) -> i32 {
    if today < MIDPOINT {
        let _ = writeln!(
            stderr,
            "[midpoint] 아직 아니다 — 중간점 {MIDPOINT}, 오늘 {today}"
        );
        return 5;
    }
    if today > WINDOW_UNTIL {
        let _ = writeln!(
            stderr,
            "[midpoint] 창이 닫혔다({WINDOW_UNTIL}) — 중간점은 1회성이다"
        );
        return 5;
    }
    if per_agent.is_empty() {
        let reason = if skipped_old > 0 {
            format!("per-prompt 대조 카운터보다 오래된 이벤트 {skipped_old}건뿐")
        } else {
            "이벤트 0건".to_owned()
        };
        let _ = writeln!(
            stderr,
            "[midpoint] 읽을 표본이 없다 — {reason}. 표본 부족이 아니라 관측 불가"
        );
        return 4;
    }
    let floor = MIDPOINT_MIN_SCORED as usize;
    let short: Vec<String> = per_agent
        .iter()
        .filter(|(_, n)| **n < floor)
        .map(|(who, n)| format!("{who} {n}"))
        .collect();
    for (who, n) in per_agent {
        let _ = writeln!(stderr, "[midpoint] {who}: 채점 세션 {n} / {floor}");
    }
    if short.is_empty() {
        return 0;
    }
    let _ = writeln!(
        stderr,
        "[midpoint] 어댑터당 {floor} 미달 ({}) — PRD §2 는 창 종료를 기다리지 않고 계측 조사로 전환하도록 등록했다",
        short.join(", ")
    );
    3
}
