//! C-PORT-S1: the `slice_history` tool — every `run` claim of one `slice/<contract>` key, in
//! `valid_from` order, read as `n`, `a`, `b`. A port of the Python door's
//! `src/ohmyboring/registers/slice_history.py`: same input schema, same payload.
//!
//! The claim line a permit or verdict note writes is `subject=slice/<contract>`,
//! `predicate=run`, `value=end=<a>/<total> ledger=<line>` | `end=unmeasured ledger=<line>` |
//! `end=<total>/<total> closed`. This module only reads. `n` is nobody's to write — it is the
//! 1-based place in the history. The ledger file lives on the host, so the caller passes the
//! line range it counted (`ledger_from`, `ledger_to`).
//!
//! The store hands back plain rows (`Store::slice_run_rows`, pg or Surreal); the parsing, the
//! ordering and the counting live here, so the two routes cannot drift apart.

use std::collections::BTreeMap;
use std::time::SystemTime;

use serde::Serialize;
use serde_json::{Value, json};

use crate::store::Store;

pub const KEY_PREFIX: &str = "slice/";
pub const RUN_PREDICATE: &str = "run";
const NOT_YET: &str = "아직";
const MAX_LEDGER_SPAN: i64 = 10_000;

/// One `run` claim as the store holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceRunRow {
    pub subject: String,
    pub value: String,
    pub valid_from: SystemTime,
    pub superseded: bool,
    pub source_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceArgs {
    pub key: String,
    pub ledger_range: Option<(i64, i64)>,
}

#[derive(Debug, thiserror::Error)]
pub enum SliceError {
    /// The arguments cannot name anything: the Python door's `-32602` message.
    #[error("{0}")]
    BadInput(String),
    #[error("{0:#}")]
    Store(#[from] anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Measured(u64, u64),
    Unmeasured,
    Unparsed,
}

struct Run {
    subject: String,
    end: End,
    closed: bool,
    ledger: Option<u64>,
    valid_from: SystemTime,
    superseded: bool,
    source_path: String,
    raw: String,
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// `^end=(\d+)/(\d+)$` | `^end=unmeasured$`; anything else is unparsed.
fn end_of(token: &str) -> End {
    let Some(rest) = token.strip_prefix("end=") else {
        return End::Unparsed;
    };
    if rest == "unmeasured" {
        return End::Unmeasured;
    }
    let Some((done, total)) = rest.split_once('/') else {
        return End::Unparsed;
    };
    if !all_digits(done) || !all_digits(total) {
        return End::Unparsed;
    }
    match (done.parse(), total.parse()) {
        (Ok(done), Ok(total)) => End::Measured(done, total),
        _ => End::Unparsed,
    }
}

fn run_of(row: SliceRunRow) -> Run {
    let tokens: Vec<&str> = row.value.split_whitespace().collect();
    let ledger = tokens
        .iter()
        .find_map(|t| t.strip_prefix("ledger=").filter(|d| all_digits(d)))
        .and_then(|d| d.parse().ok());
    let end = tokens
        .iter()
        .find(|t| t.starts_with("end="))
        .map_or(End::Unparsed, |t| end_of(t));
    Run {
        subject: row.subject,
        end,
        closed: tokens.contains(&"closed"),
        ledger,
        valid_from: row.valid_from,
        superseded: row.superseded,
        source_path: row.source_path,
        raw: row.value,
    }
}

/// Boundary parse, the same refusals and words as the Python door.
///
/// # Errors
/// `BadInput` when `key` is missing or blank, or the ledger range is half-given, not integers
/// `>= 1`, reversed, or wider than 10 000 lines.
pub fn parse_args(args: Option<&Value>) -> Result<SliceArgs, SliceError> {
    let get = |name: &str| args.and_then(|a| a.get(name)).filter(|v| !v.is_null());
    let key = get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| SliceError::BadInput("missing argument: key".to_owned()))?;
    let (lo, hi) = (get("ledger_from"), get("ledger_to"));
    if lo.is_none() && hi.is_none() {
        return Ok(SliceArgs {
            key: key.to_owned(),
            ledger_range: None,
        });
    }
    let line = |v: Option<&Value>| v.and_then(Value::as_i64).filter(|n| *n >= 1);
    let (Some(lo), Some(hi)) = (line(lo), line(hi)) else {
        return Err(SliceError::BadInput(
            "ledger_from and ledger_to must be integers with 1 <= ledger_from <= ledger_to"
                .to_owned(),
        ));
    };
    if lo > hi {
        return Err(SliceError::BadInput(
            "ledger_from and ledger_to must be integers with 1 <= ledger_from <= ledger_to"
                .to_owned(),
        ));
    }
    if hi - lo + 1 > MAX_LEDGER_SPAN {
        return Err(SliceError::BadInput(format!(
            "ledger range spans more than {MAX_LEDGER_SPAN} lines"
        )));
    }
    Ok(SliceArgs {
        key: key.to_owned(),
        ledger_range: Some((lo, hi)),
    })
}

fn a_of(end: End) -> Value {
    match end {
        End::Measured(done, _) => json!(done),
        End::Unmeasured => json!("unmeasured"),
        End::Unparsed => json!("unparsed"),
    }
}

fn total_of(end: End) -> Value {
    match end {
        End::Measured(_, total) => json!(total),
        End::Unmeasured => json!("unmeasured"),
        End::Unparsed => json!("unparsed"),
    }
}

/// `DateTime::to_rfc3339()` (AutoSi), the spelling the registers' `valid_from` already has.
fn rfc3339(at: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(at).to_rfc3339()
}

/// The tool's answer. Field order is the Python dict's insertion order: the door writes the text
/// with `json.dumps` (no `sort_keys`), and a `serde_json::Value` would sort the keys.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SlicePayload {
    pub key: String,
    pub runs: Vec<RunOut>,
    pub ledger_without_slice_claim: LedgerGap,
    pub single_run_keys: Vec<String>,
}

/// One run of the history: `b` is the next run's `a`; the last run is 「아직」.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunOut {
    pub n: usize,
    pub a: Value,
    pub total: Value,
    pub b: Value,
    pub closed: bool,
    pub ledger: Option<u64>,
    pub valid_from: String,
    pub superseded: bool,
    pub source_path: String,
    pub value: String,
}

/// (가) ledger lines in range that no slice run claim cites / lines in range.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum LedgerGap {
    Measured {
        uncited: usize,
        in_range: i64,
        uncited_lines: Vec<i64>,
    },
    /// No range given: not measured.
    Unmeasured {
        uncited: &'static str,
        in_range: &'static str,
        reason: &'static str,
    },
}

fn history_of(runs: &[&Run]) -> Vec<RunOut> {
    runs.iter()
        .enumerate()
        .map(|(i, run)| RunOut {
            n: i + 1,
            a: a_of(run.end),
            total: total_of(run.end),
            b: runs
                .get(i + 1)
                .map_or_else(|| json!(NOT_YET), |next| a_of(next.end)),
            closed: run.closed,
            ledger: run.ledger,
            valid_from: rfc3339(run.valid_from),
            superseded: run.superseded,
            source_path: run.source_path.clone(),
            value: run.raw.clone(),
        })
        .collect()
}

fn ledger_gap_of(runs: &[Run], range: Option<(i64, i64)>) -> LedgerGap {
    let Some((lo, hi)) = range else {
        return LedgerGap::Unmeasured {
            uncited: "unmeasured",
            in_range: "unmeasured",
            reason: "ledger_from/ledger_to not given",
        };
    };
    let cited: std::collections::HashSet<u64> = runs.iter().filter_map(|r| r.ledger).collect();
    let missing: Vec<i64> = (lo..=hi)
        .filter(|n| u64::try_from(*n).is_ok_and(|n| !cited.contains(&n)))
        .collect();
    LedgerGap::Measured {
        uncited: missing.len(),
        in_range: hi - lo + 1,
        uncited_lines: missing,
    }
}

/// (나) `slice/*` keys with exactly one run — the typo detector.
fn single_run_keys_of(runs: &[Run]) -> Vec<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for run in runs {
        *counts.entry(run.subject.as_str()).or_default() += 1;
    }
    counts
        .into_iter()
        .filter(|(_, n)| *n == 1)
        .map(|(k, _)| k.to_owned())
        .collect()
}

/// The answer over the rows the store returned. Order is fixed here, not by the store: subject
/// in byte order (pg's `COLLATE "C"`), then `valid_from`, then `source_path` in byte order.
#[must_use]
pub fn payload_of(args: &SliceArgs, rows: Vec<SliceRunRow>) -> SlicePayload {
    let mut runs: Vec<Run> = rows.into_iter().map(run_of).collect();
    runs.sort_by(|a, b| {
        a.subject
            .cmp(&b.subject)
            .then(a.valid_from.cmp(&b.valid_from))
            .then(a.source_path.cmp(&b.source_path))
    });
    let own: Vec<&Run> = runs.iter().filter(|r| r.subject == args.key).collect();
    SlicePayload {
        key: args.key.clone(),
        runs: history_of(&own),
        ledger_without_slice_claim: ledger_gap_of(&runs, args.ledger_range),
        single_run_keys: single_run_keys_of(&runs),
    }
}

/// Read every `slice/*` run claim the origin policy shows, and answer.
///
/// # Errors
/// `Store` when the backend's query fails.
pub async fn answer(
    store: &Store,
    args: &SliceArgs,
    exclude_origins: &[String],
) -> Result<SlicePayload, SliceError> {
    let rows = store.slice_run_rows(exclude_origins).await?;
    Ok(payload_of(args, rows))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn row(subject: &str, value: &str, secs: u64, path: &str) -> SliceRunRow {
        SliceRunRow {
            subject: subject.to_owned(),
            value: value.to_owned(),
            valid_from: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            superseded: false,
            source_path: path.to_owned(),
        }
    }

    #[test]
    fn end_tokens_parse_like_the_python_regex() {
        assert_eq!(end_of("end=3/10"), End::Measured(3, 10));
        assert_eq!(end_of("end=unmeasured"), End::Unmeasured);
        assert_eq!(end_of("end=3/"), End::Unparsed);
        assert_eq!(end_of("end=-3/10"), End::Unparsed);
        assert_eq!(end_of("end=10"), End::Unparsed);
    }

    #[test]
    fn args_refuse_with_the_door_words() {
        let bad = |v: Value| parse_args(Some(&v)).unwrap_err().to_string();
        assert_eq!(bad(json!({})), "missing argument: key");
        assert_eq!(bad(json!({"key": "  "})), "missing argument: key");
        assert!(bad(json!({"key": "k", "ledger_from": 1})).contains("must be integers"));
        assert!(bad(json!({"key": "k", "ledger_from": 5, "ledger_to": 2})).contains("<="));
        assert!(bad(json!({"key": "k", "ledger_from": 1.5, "ledger_to": 2})).contains("integers"));
        assert!(
            bad(json!({"key": "k", "ledger_from": 1, "ledger_to": 10_001}))
                .contains("spans more than 10000 lines")
        );
        assert_eq!(
            parse_args(Some(&json!({"key": " slice/x ", "ledger_from": null})))
                .unwrap()
                .key,
            "slice/x"
        );
    }

    #[test]
    fn b_is_the_next_a_and_the_last_is_not_yet() {
        let rows = vec![
            row("slice/x", "end=1/4 ledger=2", 10, "/p/1.md"),
            row("slice/x", "end=unmeasured ledger=3", 20, "/p/2.md"),
            row("slice/x", "end=4/4 closed", 30, "/p/3.md"),
            row("slice/lonely", "end=1/2", 5, "/p/4.md"),
        ];
        let args = SliceArgs {
            key: "slice/x".to_owned(),
            ledger_range: Some((1, 4)),
        };
        let out = serde_json::to_value(payload_of(&args, rows)).unwrap();
        let runs = out["runs"].as_array().unwrap();
        assert_eq!(runs[0]["b"], json!("unmeasured"));
        assert_eq!(runs[1]["b"], json!(4));
        assert_eq!(runs[2]["b"], json!("아직"));
        assert_eq!(out["single_run_keys"], json!(["slice/lonely"]));
        assert_eq!(
            out["ledger_without_slice_claim"]["uncited_lines"],
            json!([1, 4])
        );
    }
}
