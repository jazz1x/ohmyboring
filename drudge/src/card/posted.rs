//! The advice lane of a render-only run (`card_live._live_posted_proposals`): the rows of the card
//! already posted today (KST), rebuilt from its `card_proposal` events in idx order — instead of
//! asking the model again.
//!
//! No card today, no rows. A row that does not rebuild is refused, never skipped. A [더보기]
//! page's rows (`more_of`) are not the card: counted in, the newest page would stand in for the
//! whole card.

use super::Stop;
use super::door::Door;
use super::py::{Exc, Py};
use super::pyd::{self, FieldError};
use super::pytime::{KST_HOURS, kst_date};
use super::types::{Evidence, Proposal};
use chrono::{DateTime, Duration, Utc};
use std::cmp::Ordering;

/// What `Proposal.model_validate` is handed, in the order the dict comprehension reads it.
pub(super) const KEYS: [&str; 7] = [
    "register",
    "project",
    "subject",
    "note",
    "bottleneck",
    "advice",
    "evidence",
];
const REGISTERS: [&str; 4] = ["next_actions", "risks", "stalled", "recurrences"];

/// `key=lambda a: a["idx"]`: numbers order as numbers and text as text; two kinds of key cannot
/// be ordered at all.
#[allow(clippy::cast_precision_loss)] // idx is a small counter
fn order_of(a: &Py, b: &Py) -> Result<Ordering, Exc> {
    let number = |v: &Py| match v {
        Py::Int(i) => Some(*i as f64),
        Py::Float(f) => Some(*f),
        Py::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    };
    if let (Some(x), Some(y)) = (number(a), number(b)) {
        return Ok(x.partial_cmp(&y).unwrap_or(Ordering::Equal));
    }
    if let (Py::Str(x), Py::Str(y)) = (a, b) {
        return Ok(x.cmp(y));
    }
    Err(Exc::new(
        "TypeError",
        format!(
            "'<' not supported between instances of '{}' and '{}'",
            b.type_name(),
            a.type_name()
        ),
    ))
}

/// `sorted(rows, key=lambda row: row[key])`: stable, the first comparison Python makes the later
/// key against the earlier.
pub(super) fn sorted_by(rows: Vec<Py>, key: &str) -> Result<Vec<Py>, Exc> {
    let mut keyed = Vec::with_capacity(rows.len());
    for row in rows {
        keyed.push((row.item(key)?.clone(), row));
    }
    if let Some(pair) = keyed
        .windows(2)
        .find(|w| order_of(&w[0].0, &w[1].0).is_err())
    {
        order_of(&pair[0].0, &pair[1].0)?;
    }
    keyed.sort_by(|a, b| order_of(&a.0, &b.0).unwrap_or(Ordering::Equal));
    Ok(keyed.into_iter().map(|(_, row)| row).collect())
}

fn sorted_by_idx(rows: Vec<Py>) -> Result<Vec<Py>, Stop> {
    sorted_by(rows, "idx").map_err(Exc::crash)
}

fn model_type(loc: &[String], v: &Py, model: &str) -> FieldError {
    FieldError::new(
        loc,
        "model_type",
        format!("Input should be a valid dictionary or instance of {model}"),
        v,
    )
}

/// `list[Evidence]` with `min_length=1`: every item read, each failure keeping its place.
fn evidence_list(loc: &[String], value: &Py) -> Result<Vec<Evidence>, Vec<FieldError>> {
    let v = value;
    let Py::List(items) = v else {
        return Err(vec![FieldError::new(
            loc,
            "list_type",
            "Input should be a valid list",
            v,
        )]);
    };
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let at = pyd::at(loc, i.to_string());
        let Py::Dict(_) = item else {
            errors.push(model_type(&at, item, "Evidence"));
            continue;
        };
        let field = |name: &str| item.get(name).ok().flatten();
        let place = |name: &str| pyd::at(&at, name);
        let note = match field("note") {
            Some(n) => pyd::string(&place("note"), n, 0).map_err(|e| vec![e]),
            None => Err(vec![pyd::missing(&place("note"), item)]),
        };
        let quote = match field("quote") {
            Some(q) => pyd::string(&place("quote"), q, 0).map_err(|e| vec![e]),
            None => Err(vec![pyd::missing(&place("quote"), item)]),
        };
        let line = match field("line") {
            Some(l) => pyd::int_lax(&place("line"), l).map_err(|e| vec![e]),
            None => Err(vec![pyd::missing(&place("line"), item)]),
        };
        let superseded = match field("superseded_by") {
            Some(s) => pyd::string_list(&place("superseded_by"), s, 0),
            None => Ok(Vec::new()),
        };
        match (note, quote, line, superseded) {
            (Ok(note), Ok(quote), Ok(line), Ok(superseded_by)) => out.push(Evidence {
                note,
                quote,
                line,
                superseded_by,
            }),
            (note, quote, line, superseded) => {
                for found in [note.err(), quote.err(), line.err(), superseded.err()]
                    .into_iter()
                    .flatten()
                {
                    errors.extend(found);
                }
            }
        }
    }
    if errors.is_empty() && out.is_empty() {
        errors.push(pyd::list_too_short(loc, v, 1, 0));
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

/// `Proposal.model_validate({...seven keys})`.
pub(super) fn proposal_of(values: &[Py; 7]) -> Result<Proposal, String> {
    let loc = |name: &str| vec![name.to_owned()];
    let [
        register,
        project,
        subject,
        note,
        bottleneck,
        advice,
        evidence,
    ] = values;
    let subject = pyd::string(&loc("subject"), subject, 1).map_err(|e| vec![e]);
    let note = pyd::string(&loc("note"), note, 0).map_err(|e| vec![e]);
    let project = pyd::string(&loc("project"), project, 0).map_err(|e| vec![e]);
    let register = pyd::literal(&loc("register"), register, &REGISTERS).map_err(|e| vec![e]);
    let bottleneck = pyd::string(
        &loc("bottleneck"),
        bottleneck,
        super::types::MIN_BOTTLENECK_CHARS,
    )
    .map_err(|e| vec![e]);
    let advice =
        pyd::string(&loc("advice"), advice, super::types::MIN_ADVICE_CHARS).map_err(|e| vec![e]);
    let evidence = evidence_list(&loc("evidence"), evidence);
    match (
        subject, note, project, register, bottleneck, advice, evidence,
    ) {
        (
            Ok(subject),
            Ok(note),
            Ok(project),
            Ok(register),
            Ok(bottleneck),
            Ok(advice),
            Ok(evidence),
        ) => Ok(Proposal {
            subject,
            note,
            project,
            register,
            bottleneck,
            advice,
            evidence,
        }),
        (subject, note, project, register, bottleneck, advice, evidence) => {
            let errors: Vec<FieldError> = [subject, note, project, register, bottleneck, advice]
                .into_iter()
                .filter_map(Result::err)
                .flatten()
                .chain(evidence.err().into_iter().flatten())
                .collect();
            Err(pyd::render("Proposal", &errors))
        }
    }
}

/// `_live_posted_proposals()`.
pub async fn read(door: &Door, now: DateTime<Utc>) -> Result<Vec<Proposal>, Stop> {
    let today = (now + Duration::hours(KST_HOURS)).date_naive();
    let mut entries: Vec<Py> = Vec::new();
    for entry in door
        .events("card_proposal", 24)
        .await?
        .iterate()
        .map_err(Exc::crash)?
    {
        let observed = entry.item("observed_at").map_err(Exc::crash)?;
        let Py::Str(observed) = observed else {
            return Err(Exc::new(
                "AttributeError",
                format!(
                    "'{}' object has no attribute 'replace'",
                    observed.type_name()
                ),
            )
            .crash());
        };
        if kst_date(observed).map_err(Stop::Refused)? != today {
            continue;
        }
        if entry
            .item("attributes")
            .and_then(|a| a.has_member("more_of"))
            .map_err(Exc::crash)?
        {
            continue;
        }
        entries.push(entry);
    }
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    // `max(entries, key=observed_at)`: the first of equal times
    let mut newest_entry = &entries[0];
    for entry in &entries[1..] {
        let at = |e: &Py| {
            e.item("observed_at")
                .ok()
                .and_then(Py::as_str)
                .map(str::to_owned)
        };
        if at(entry) > at(newest_entry) {
            newest_entry = entry;
        }
    }
    let card_ts_of = |entry: &Py| -> Result<Py, Stop> {
        entry
            .item("attributes")
            .and_then(|a| a.item("card_ts"))
            .cloned()
            .map_err(Exc::crash)
    };
    let newest = card_ts_of(newest_entry)?;
    let mut todays: Vec<Py> = Vec::new();
    for entry in &entries {
        if card_ts_of(entry)? == newest {
            todays.push(entry.item("attributes").map_err(Exc::crash)?.clone());
        }
    }
    let mut rows = Vec::new();
    for attrs in sorted_by_idx(todays)? {
        let refused = |why: String| {
            Stop::Refused(format!(
                "malformed card_proposal row for card {}: {why}",
                newest.text()
            ))
        };
        let mut values: Vec<Py> = Vec::with_capacity(KEYS.len());
        for key in KEYS {
            values.push(attrs.item(key).map_err(|e| refused(e.text))?.clone());
        }
        let values: [Py; 7] = values
            .try_into()
            .map_err(|_| Stop::Crashed("unreachable: seven keys".to_owned()))?;
        rows.push(proposal_of(&values).map_err(refused)?);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;

    fn text(s: &str) -> Py {
        Py::str(s)
    }

    fn evidence() -> Py {
        Py::List(vec![Py::Dict(vec![
            ("note".to_owned(), text("/vault/wiki/wiki-1.md")),
            ("quote".to_owned(), text("인용문 하나")),
            ("line".to_owned(), Py::Int(3)),
        ])])
    }

    fn values() -> [Py; 7] {
        [
            text("risks"),
            text("alpha"),
            text("subject"),
            text("/vault/wiki/wiki-1.md"),
            text("병목 문장은 열 글자를 넘는다"),
            text("오늘 할 일 문장은 열 글자를 넘는다"),
            evidence(),
        ]
    }

    #[test]
    fn a_stored_row_rebuilds_into_the_proposal_it_was() {
        let p = proposal_of(&values()).expect("the row rebuilds");
        assert_eq!(
            (p.register.as_str(), p.project.as_str()),
            ("risks", "alpha")
        );
        assert_eq!(p.evidence[0].line, 3);
        assert_eq!(p.evidence[0].superseded_by.len(), 0);
    }

    #[test]
    fn a_short_sentence_and_an_empty_evidence_list_are_both_named() {
        let mut v = values();
        v[4] = text("짧다");
        v[6] = Py::List(Vec::new());
        let why = proposal_of(&v).expect_err("two errors");
        assert!(why.starts_with("2 validation errors for Proposal\nbottleneck\n"));
        assert!(why.contains("\nevidence\n  List should have at least 1 item"));
    }

    #[test]
    fn rows_of_two_kinds_of_idx_cannot_be_ordered() {
        let row = |idx: Py| Py::Dict(vec![("idx".to_owned(), idx)]);
        assert!(sorted_by_idx(vec![row(Py::Int(1)), row(text("a"))]).is_err());
        let ordered = sorted_by_idx(vec![row(Py::Int(2)), row(Py::Int(0))]).ok();
        assert_eq!(ordered.map(|r| r[0].repr()), Some("{'idx': 0}".to_owned()));
    }
}
