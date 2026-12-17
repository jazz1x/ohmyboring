//! The daily distillation budget: today's spend, counted from the engine's `distill_resolution`
//! rows, folded into Within, Exceeded or Unmeasured (`distill/budget.py`, `config.distill_budget`,
//! and the `_budget_*` functions of `agents/hermes/ingest-worker.py`).
//!
//! A day that cannot be counted is Unmeasured, never $0: the caller waits instead of spending on a
//! guess.

use super::model::Usage;
use super::text::py_float;
use crate::events_cli::{fetch_engine_events_query, parse_iso};
use crate::hook::pyfmt::{py_str, strip, truthy};
use crate::hook::{Crash, Env, Outcome, events};
use crate::verdict_window::{py_repr, tz};
use chrono::{
    DateTime, Duration, FixedOffset, Local, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone as _,
    Utc,
};
use serde_json::{Map, Value, json};

/// Rows read back for one day; a full page may hide older rows of the day.
pub const READ_LIMIT: u32 = 1000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DistillBudget {
    pub daily_usd: f64,
    pub price_in_per_mtok: f64,
    pub price_out_per_mtok: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BudgetState {
    Within(f64),
    Exceeded { spent: f64, limit: f64 },
    Unmeasured(String),
}

/// One knob: `_env_number(env, (name,), 1)`. `Ok(None)` = unset or blank.
fn env_number(env: &Env, name: &str) -> Result<Option<f64>, String> {
    let Some(raw) = env.get(name) else {
        return Ok(None);
    };
    if strip(raw).is_empty() {
        return Ok(None);
    }
    let Some(number) = py_float(raw) else {
        return Err(format!("{name} must be a number, got {}", py_repr(raw)));
    };
    if number < 0.0 {
        return Err(format!("{name} must be > 0, got {}", py_repr(raw)));
    }
    Ok(Some(number))
}

/// `config.distill_budget()`: $1.00 a day at $0.10 in and $0.50 out per million tokens, each
/// overridable; `Err` is the reason a knob cannot be read.
pub fn distill_budget(env: &Env) -> Result<DistillBudget, String> {
    let knob = |name: &str, default: f64| env_number(env, name).map(|n| n.unwrap_or(default));
    Ok(DistillBudget {
        daily_usd: knob("BORING_DISTILL_DAILY_USD", 1.0)?,
        price_in_per_mtok: knob("BORING_DISTILL_PRICE_IN_PER_MTOK", 0.10)?,
        price_out_per_mtok: knob("BORING_DISTILL_PRICE_OUT_PER_MTOK", 0.50)?,
    })
}

fn type_error(value: &Value) -> Crash {
    let name = crate::hook::pyfmt::py_type_name(value);
    Crash(match value {
        Value::String(_) | Value::Array(_) => {
            "TypeError: can't multiply sequence by non-int of type 'float'".to_owned()
        }
        _ => format!("TypeError: unsupported operand type(s) for *: '{name}' and 'float'"),
    })
}

/// `event.get(key) or 0`, as the number Python would multiply by a price.
fn tokens(event: &Map<String, Value>, key: &str) -> Result<f64, Crash> {
    match event.get(key) {
        None => Ok(0.0),
        Some(v) if !truthy(v) => Ok(0.0),
        Some(Value::Bool(_)) => Ok(1.0),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0)),
        Some(other) => Err(type_error(other)),
    }
}

/// `budget._cost`: rows written before the token fields existed carry none, which is 0 tokens.
fn cost(event: &Map<String, Value>, budget: &DistillBudget) -> Result<f64, Crash> {
    let tokens_in = tokens(event, "llm_input_tokens")?;
    let tokens_out = tokens(event, "llm_output_tokens")?;
    Ok(
        (tokens_in * budget.price_in_per_mtok + tokens_out * budget.price_out_per_mtok)
            / 1_000_000.0,
    )
}

/// `datetime.fromisoformat(str(ts)).astimezone(tz).date()`: a time with no offset is the machine's
/// local time, as Python's `astimezone` takes it.
fn event_day(event: &Map<String, Value>) -> Option<NaiveDate> {
    let text = event.get("ts").map_or_else(|| "None".to_owned(), py_str);
    let (naive, offset) = parse_iso(&text)?;
    Some(at_window_tz(naive, offset)?.date_naive())
}

fn at_window_tz(naive: NaiveDateTime, offset: Option<i64>) -> Option<DateTime<FixedOffset>> {
    let instant: DateTime<Utc> = match offset {
        Some(secs) => naive.and_utc() - Duration::seconds(secs),
        None => Local
            .from_local_datetime(&naive)
            .earliest()?
            .with_timezone(&Utc),
    };
    Some(instant.with_timezone(&tz()))
}

fn fold(spent: f64, budget: &DistillBudget) -> BudgetState {
    if spent >= budget.daily_usd {
        BudgetState::Exceeded {
            spent,
            limit: budget.daily_usd,
        }
    } else {
        BudgetState::Within(spent)
    }
}

/// `budget.judge_day_budget`: `events` are `distill_resolution` rows. A row whose `ts` cannot be
/// placed on a day makes the whole day Unmeasured.
pub fn judge_day_budget(
    events: &[Map<String, Value>],
    day: NaiveDate,
    budget: &DistillBudget,
) -> Result<BudgetState, Crash> {
    let days: Vec<Option<NaiveDate>> = events.iter().map(event_day).collect();
    if days.iter().any(Option::is_none) {
        return Ok(BudgetState::Unmeasured(
            "event with unparseable ts".to_owned(),
        ));
    }
    let mut spent = 0.0;
    for (event, d) in events.iter().zip(&days) {
        if *d == Some(day) {
            spent += cost(event, budget)?;
        }
    }
    Ok(fold(spent, budget))
}

/// Whole hours (rounded up, at least 1) from today's window midnight to `now`.
fn hours_since_window_midnight(now: DateTime<FixedOffset>) -> i64 {
    let since = now.time().signed_duration_since(chrono::NaiveTime::MIN);
    let micros = since.num_microseconds().unwrap_or(0);
    let hour = 3_600_000_000_i64;
    ((micros + hour - 1) / hour).max(1)
}

/// `_budget_state(unlogged)`: today's spend (window calendar) against the daily limit, counting the
/// `unlogged` rows a running distillation has spent but not yet written.
pub async fn budget_state(
    env: &Env,
    unlogged: &[Map<String, Value>],
    out: &mut Outcome,
) -> Result<BudgetState, Crash> {
    let budget = match distill_budget(env) {
        Ok(b) => b,
        Err(reason) => return Ok(BudgetState::Unmeasured(reason)),
    };
    let now = Utc::now().with_timezone(&tz());
    if events::sink_url(env).is_some() {
        events::sink_timeout(env).map_err(Crash)?;
    }
    // The engine store only: the local spool holds rows only where the engine failed, so reading
    // it would turn an unreachable engine into a $0 day.
    let limit = READ_LIMIT.to_string();
    let hours = hours_since_window_midnight(now).to_string();
    let rows = fetch_engine_events_query(
        env,
        &[
            ("limit", limit.as_str()),
            ("since_hours", hours.as_str()),
            ("component", "distill-session"),
            ("event", "distill_resolution"),
        ],
        out,
    )
    .await
    .map_err(Crash)?;
    let Some(mut rows) = rows else {
        return Ok(BudgetState::Unmeasured(
            "engine events unreadable".to_owned(),
        ));
    };
    if rows.len() >= READ_LIMIT as usize {
        return Ok(BudgetState::Unmeasured(format!(
            "events read clamped at {READ_LIMIT}"
        )));
    }
    rows.extend(unlogged.iter().cloned());
    judge_day_budget(&rows, now.date_naive(), &budget)
}

/// Python's `f"{x:.2f}"`.
fn dollars(x: f64) -> String {
    if x.is_nan() {
        "nan".to_owned()
    } else {
        format!("{x:.2}")
    }
}

/// `_budget_defer_reason`: `None` = go on; else why the whole drain waits.
#[must_use]
pub fn defer_reason(state: &BudgetState) -> Option<String> {
    match state {
        BudgetState::Within(_) => None,
        BudgetState::Exceeded { spent, limit } => Some(format!(
            "daily budget: ${} >= ${}",
            dollars(*spent),
            dollars(*limit)
        )),
        BudgetState::Unmeasured(reason) => Some(format!("daily budget unmeasured: {reason}")),
    }
}

/// What the queue drain asks once before it takes any session.
pub async fn drain_reason(env: &Env, out: &mut Outcome) -> Result<Option<String>, Crash> {
    Ok(defer_reason(&budget_state(env, &[], out).await?))
}

/// `_chunk_budget_reason`: asked before each chunk, counting what this run has spent so far.
pub async fn chunk_reason(
    env: &Env,
    usage: Usage,
    out: &mut Outcome,
) -> Result<Option<String>, Crash> {
    let now = Utc::now().with_timezone(&tz());
    let mut spent_now = Map::new();
    spent_now.insert(
        "ts".to_owned(),
        json!(now.to_rfc3339_opts(SecondsFormat::Micros, false)),
    );
    for (key, value) in usage.fields() {
        spent_now.insert(key.to_owned(), value);
    }
    Ok(defer_reason(&budget_state(env, &[spent_now], out).await?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn row(ts: &str, tokens_in: u64, tokens_out: u64) -> Map<String, Value> {
        json!({"ts": ts, "llm_input_tokens": tokens_in, "llm_output_tokens": tokens_out})
            .as_object()
            .unwrap()
            .clone()
    }

    fn budget() -> DistillBudget {
        DistillBudget {
            daily_usd: 1.0,
            price_in_per_mtok: 0.10,
            price_out_per_mtok: 0.50,
        }
    }

    #[test]
    fn a_day_is_counted_on_the_window_calendar() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        // 15:30 UTC on the 16th is 00:30 on the 17th in the window's UTC+9
        let rows = [
            row("2026-12-16T15:30:00+00:00", 1_000_000, 0),
            row("2026-12-16T14:30:00+00:00", 9_000_000, 0),
        ];
        let state = judge_day_budget(&rows, day, &budget()).unwrap();
        assert_eq!(state, BudgetState::Within(0.1));
    }

    #[test]
    fn a_spend_at_the_limit_is_exceeded() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let rows = [row("2026-12-17T01:00:00+09:00", 10_000_000, 0)];
        let state = judge_day_budget(&rows, day, &budget()).unwrap();
        assert_eq!(
            defer_reason(&state).as_deref(),
            Some("daily budget: $1.00 >= $1.00")
        );
    }

    #[test]
    fn a_row_with_no_readable_time_leaves_the_day_unmeasured() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let state = judge_day_budget(&[row("not a time", 1, 1)], day, &budget()).unwrap();
        assert_eq!(
            defer_reason(&state).as_deref(),
            Some("daily budget unmeasured: event with unparseable ts")
        );
    }

    #[test]
    fn the_knobs_default_and_refuse_what_is_not_a_number() {
        let env = Env::from_pairs(&[]);
        assert_eq!(distill_budget(&env).unwrap(), budget());
        let bad = Env::from_pairs(&[("BORING_DISTILL_DAILY_USD", "lots")]);
        assert_eq!(
            distill_budget(&bad).unwrap_err(),
            "BORING_DISTILL_DAILY_USD must be a number, got 'lots'"
        );
        let negative = Env::from_pairs(&[("BORING_DISTILL_PRICE_IN_PER_MTOK", "-1")]);
        assert_eq!(
            distill_budget(&negative).unwrap_err(),
            "BORING_DISTILL_PRICE_IN_PER_MTOK must be > 0, got '-1'"
        );
    }

    #[test]
    fn hours_round_up_and_never_reach_zero() {
        let at = |h, m| {
            tz().with_ymd_and_hms(2026, 12, 17, h, m, 0)
                .single()
                .unwrap()
        };
        assert_eq!(hours_since_window_midnight(at(0, 0)), 1);
        assert_eq!(hours_since_window_midnight(at(0, 1)), 1);
        assert_eq!(hours_since_window_midnight(at(1, 0)), 1);
        assert_eq!(hours_since_window_midnight(at(1, 1)), 2);
        assert_eq!(hours_since_window_midnight(at(23, 59)), 24);
    }
}
