//! The advice lane of the posting run (`card_live._live_advice_written` ·
//! `card_advice_write.written_proposals`): what the advice step stored this morning, read back as
//! it was written.
//!
//! No stored advice leaves the lane empty — the card never writes it itself. An unreadable log or a
//! row that does not rebuild is refused, never skipped: a card that cannot tell "none" from
//! "unreadable" must not ship.

use super::Stop;
use super::door::Door;
use super::history::attributes;
use super::posted::{KEYS, proposal_of, sorted_by};
use super::py::{Exc, Py};
use super::pytime::KST_HOURS;
use super::types::Proposal;
use chrono::{DateTime, Duration, Utc};

/// `card_advice_write.EVENT`.
const EVENT: &str = "card_advice_written";
/// `card_advice_write.WINDOW_HOURS`.
const WINDOW_HOURS: i64 = 48;
/// `card_types.ADVICE_WRITTEN_PROMPT_VERSION`.
const PROMPT_VERSION: i64 = 1;

/// `attrs.get(name) == value` for a number: `1`, `1.0` and `True` are all one.
fn is_number(found: Option<&Py>, want: i64) -> bool {
    #[allow(clippy::cast_precision_loss, clippy::float_cmp)]
    match found {
        Some(Py::Int(i)) => *i == want,
        Some(Py::Float(f)) => *f == want as f64,
        Some(Py::Bool(b)) => i64::from(*b) == want,
        _ => false,
    }
}

/// `written_proposals(entries, day)`: `day`'s rows of this prompt version, the newest run's only,
/// in rank order. A row that does not rebuild is `ValueError("malformed … row: …")`.
fn written_proposals(entries: &Py, day: &str) -> Result<Vec<Proposal>, Stop> {
    let mut rows: Vec<Py> = Vec::new();
    for entry in entries.iterate().map_err(Exc::crash)? {
        let attrs = attributes(&entry).map_err(Exc::crash)?;
        let version = attrs.get("prompt_version").map_err(Exc::crash)?;
        let on_day = attrs.get("day").map_err(Exc::crash)?.and_then(Py::as_str) == Some(day);
        if is_number(version, PROMPT_VERSION) && on_day {
            rows.push(attrs);
        }
    }
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let malformed = |e: &str| Stop::Refused(format!("malformed {EVENT} row: {e}"));
    // `max(str(row["run"]) for row in rows)`
    let mut newest: Option<String> = None;
    for row in &rows {
        let run = row.item("run").map_err(|e| malformed(&e.text))?.text();
        if newest.as_ref().is_none_or(|n| run > *n) {
            newest = Some(run);
        }
    }
    let newest = newest.unwrap_or_default();
    let mut picked = Vec::new();
    for row in rows {
        if row.item("run").map_err(|e| malformed(&e.text))?.text() == newest {
            picked.push(row);
        }
    }
    let mut out = Vec::new();
    for row in sorted_by(picked, "rank").map_err(|e| malformed(&e.text))? {
        let mut values: Vec<Py> = Vec::with_capacity(KEYS.len());
        for key in KEYS {
            values.push(row.item(key).map_err(|e| malformed(&e.text))?.clone());
        }
        let values: [Py; 7] = values
            .try_into()
            .map_err(|_| Stop::Crashed("unreachable: seven keys".to_owned()))?;
        out.push(proposal_of(&values).map_err(|why| malformed(&why))?);
    }
    Ok(out)
}

/// `_live_advice_written()`: today's advice (KST) as the advice step stored it.
pub async fn read(door: &Door, now: DateTime<Utc>) -> Result<Vec<Proposal>, Stop> {
    let day = (now + Duration::hours(KST_HOURS))
        .format("%Y-%m-%d")
        .to_string();
    written_proposals(&door.events(EVENT, WINDOW_HOURS).await?, &day)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::panic)]
    use super::*;

    fn row(run: &str, rank: i64, day: &str) -> Py {
        let text = |s: &str| Py::str(s);
        Py::Dict(vec![(
            "attributes".to_owned(),
            Py::Dict(vec![
                ("prompt_version".to_owned(), Py::Int(1)),
                ("day".to_owned(), text(day)),
                ("run".to_owned(), text(run)),
                ("rank".to_owned(), Py::Int(rank)),
                ("register".to_owned(), text("risks")),
                ("project".to_owned(), text("alpha")),
                ("subject".to_owned(), text("배포 점검 누락")),
                ("note".to_owned(), text("/vault/wiki/wiki-0100.md")),
                (
                    "bottleneck".to_owned(),
                    text("병목 문장은 열 글자를 넘는다"),
                ),
                (
                    "advice".to_owned(),
                    text("오늘 할 일 문장은 열 글자를 넘는다"),
                ),
                (
                    "evidence".to_owned(),
                    Py::List(vec![Py::Dict(vec![
                        ("note".to_owned(), text("/vault/wiki/wiki-0100.md")),
                        ("quote".to_owned(), text("인용문 하나")),
                        ("line".to_owned(), Py::Int(3)),
                    ])]),
                ),
            ]),
        )])
    }

    #[test]
    fn only_the_newest_run_of_the_day_is_read_in_rank_order() {
        let entries = Py::List(vec![
            row("2026-10-06T00:00:00+00:00", 0, "2026-10-06"),
            row("2026-10-06T00:30:00+00:00", 1, "2026-10-06"),
            row("2026-10-06T00:30:00+00:00", 0, "2026-10-06"),
            row("2026-10-07T00:30:00+00:00", 0, "2026-10-07"),
        ]);
        let found = written_proposals(&entries, "2026-10-06").expect("rebuilds");
        assert_eq!(found.len(), 2);
        assert_eq!(written_proposals(&entries, "2026-10-01").ok(), Some(vec![]));
    }

    #[test]
    fn a_row_without_its_rank_is_refused_with_the_key() {
        let mut broken = row("r", 0, "d");
        if let Py::Dict(fields) = &mut broken
            && let Some((_, Py::Dict(attrs))) = fields.first_mut()
        {
            attrs.retain(|(k, _)| k != "rank");
        }
        let Err(Stop::Refused(why)) = written_proposals(&Py::List(vec![broken]), "d") else {
            panic!("a row without a rank must be refused");
        };
        assert_eq!(why, "malformed card_advice_written row: 'rank'");
    }
}
