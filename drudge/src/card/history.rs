//! The card's own judged history (`card_live._live_past_verdicts`): every `card_proposal` event
//! joined to the `card_verdict` that answered it, by `(card_ts, idx)`.
//!
//! A press can land up to `CARD_ANSWERABLE_HOURS` after its card posted, so proposals are read
//! over a window that much wider than verdicts. A verdict with no proposal, or a row that does
//! not rebuild, is a refusal naming the row — a dropped row here would be a suppression pair
//! going missing without anyone knowing.

use super::Stop;
use super::door::Door;
use super::py::{Exc, Py};
use super::pyd::{self, FieldError};
use std::collections::HashSet;

/// One past button press, joined back to the note and evidence its proposal named.
#[derive(Debug, Clone)]
pub struct VerdictPair {
    pub note: String,
    pub evidence_note: String,
    pub evidence_line: i64,
    pub choice: String,
    pub at: String,
}

/// One proposal the card showed that nobody judged.
#[derive(Debug, Clone)]
pub struct UnansweredPair {
    pub note: String,
    pub evidence_note: String,
    pub evidence_line: i64,
    pub at: String,
}

#[derive(Debug, Clone, Default)]
pub struct History {
    pub judged: Vec<VerdictPair>,
    pub unanswered: Vec<UnansweredPair>,
}

/// A dict key as Python compares it: `1`, `1.0` and `True` are one key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    None,
    Num(u64),
    Str(String),
}

fn key_of(v: &Py) -> Result<Key, Exc> {
    let num = |f: f64| Key::Num(if f == 0.0 { 0 } else { f.to_bits() });
    #[allow(clippy::cast_precision_loss)]
    match v {
        Py::None => Ok(Key::None),
        Py::Bool(b) => Ok(num(f64::from(u8::from(*b)))),
        Py::Int(i) => Ok(num(*i as f64)),
        Py::Float(f) => Ok(num(*f)),
        Py::Str(s) => Ok(Key::Str(s.clone())),
        other => Err(Exc::new(
            "TypeError",
            format!("unhashable type: '{}'", other.type_name()),
        )),
    }
}

/// `(attrs.get("card_ts"), attrs.get("idx"))`, as the two values and as `repr()` prints the tuple.
struct Pair {
    parts: [Py; 2],
}

impl Pair {
    fn of(attrs: &Py) -> Result<Self, Exc> {
        let part = |name| Ok(attrs.get(name)?.cloned().unwrap_or(Py::None));
        Ok(Self {
            parts: [part("card_ts")?, part("idx")?],
        })
    }

    fn repr(&self) -> String {
        format!("({}, {})", self.parts[0].repr(), self.parts[1].repr())
    }

    fn both_known(&self) -> bool {
        !matches!(self.parts[0], Py::None) && !matches!(self.parts[1], Py::None)
    }

    fn hashed(&self) -> Result<(Key, Key), Exc> {
        Ok((key_of(&self.parts[0])?, key_of(&self.parts[1])?))
    }
}

/// `entry.get("attributes") or {}`.
pub fn attributes(entry: &Py) -> Result<Py, Exc> {
    Ok(entry
        .get_truthy("attributes")?
        .cloned()
        .unwrap_or(Py::Dict(Vec::new())))
}

/// `int(v)`.
pub fn to_int(v: &Py) -> Result<i64, Exc> {
    match v {
        Py::Int(i) => Ok(*i),
        Py::Bool(b) => Ok(i64::from(*b)),
        Py::Float(f) if f.is_nan() => Err(Exc::new(
            "ValueError",
            "cannot convert float NaN to integer",
        )),
        Py::Float(f) if f.is_infinite() => Err(Exc::new(
            "OverflowError",
            "cannot convert float infinity to integer",
        )),
        #[allow(clippy::cast_possible_truncation)]
        Py::Float(f) => Ok(f.trunc() as i64),
        Py::Str(s) => {
            let text = crate::hook::pyfmt::strip(s);
            let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
            let clean = !digits.is_empty()
                && !digits.starts_with('_')
                && !digits.ends_with('_')
                && !digits.contains("__")
                && digits.chars().all(|c| c.is_ascii_digit() || c == '_');
            let parsed = clean
                .then(|| text.replace('_', "").parse::<i64>().ok())
                .flatten();
            parsed.ok_or_else(|| {
                Exc::new(
                    "ValueError",
                    format!(
                        "invalid literal for int() with base 10: {}",
                        crate::verdict_window::py_repr(s)
                    ),
                )
            })
        }
        other => Err(Exc::new(
            "TypeError",
            format!(
                "int() argument must be a string, a bytes-like object or a real number, not '{}'",
                other.type_name()
            ),
        )),
    }
}

/// What `except (KeyError, TypeError, ValueError, ValidationError)` catches.
fn caught(e: &Exc) -> bool {
    matches!(e.name, "KeyError" | "TypeError" | "ValueError")
}

/// The evidence a proposal recorded, and its first item: `evidence = proposal.get("evidence") or
/// []`, refused when empty, then `evidence[0]` (which nothing catches).
fn first_evidence(key: &Pair, proposal: &Py) -> Result<Py, Stop> {
    let evidence = proposal.get_truthy("evidence").map_err(Exc::crash)?;
    let Some(evidence) = evidence else {
        return Err(Stop::Refused(format!(
            "card_proposal {} was recorded with no evidence: {}",
            key.repr(),
            proposal.repr()
        )));
    };
    evidence.first().map_err(Exc::crash)
}

/// The four fields every pair carries, read the way the Python builds its keyword arguments.
struct Read {
    note: Py,
    evidence_note: Py,
    evidence_line: i64,
}

fn read_pair(proposal: &Py, first: &Py) -> Result<Read, Exc> {
    let note = proposal.item("note")?.clone();
    let evidence_note = first.item("note")?.clone();
    let evidence_line = to_int(first.item("line")?)?;
    Ok(Read {
        note,
        evidence_note,
        evidence_line,
    })
}

fn malformed(what: &str, key: &Pair, text: &str) -> Stop {
    Stop::Refused(format!("malformed {what} {}: {text}", key.repr()))
}

fn loc(name: &str) -> [String; 1] {
    [name.to_owned()]
}

fn verdict_pair(proposal: &Py, first: &Py, attrs: &Py, entry: &Py) -> Result<VerdictPair, Exc> {
    let read = read_pair(proposal, first)?;
    let choice = attrs.item("choice")?;
    let at = entry.item("observed_at")?;
    match (
        pyd::string(&loc("note"), &read.note, 0),
        pyd::string(&loc("evidence_note"), &read.evidence_note, 0),
        pyd::literal(&loc("choice"), choice, &["do", "defer", "drop"]),
        pyd::string(&loc("at"), at, 0),
    ) {
        (Ok(note), Ok(evidence_note), Ok(choice), Ok(at)) => Ok(VerdictPair {
            note,
            evidence_note,
            evidence_line: read.evidence_line,
            choice,
            at,
        }),
        (a, b, c, d) => {
            let errors: Vec<FieldError> = [a.err(), b.err(), c.err(), d.err()]
                .into_iter()
                .flatten()
                .collect();
            Err(Exc::new(
                "ValueError",
                pyd::render("PastVerdictPair", &errors),
            ))
        }
    }
}

fn unanswered_pair(proposal: &Py, first: &Py, entry: &Py) -> Result<UnansweredPair, Exc> {
    let read = read_pair(proposal, first)?;
    let at = entry.item("observed_at")?;
    match (
        pyd::string(&loc("note"), &read.note, 0),
        pyd::string(&loc("evidence_note"), &read.evidence_note, 0),
        pyd::string(&loc("at"), at, 0),
    ) {
        (Ok(note), Ok(evidence_note), Ok(at)) => Ok(UnansweredPair {
            note,
            evidence_note,
            evidence_line: read.evidence_line,
            at,
        }),
        (a, b, c) => {
            let errors: Vec<FieldError> =
                [a.err(), b.err(), c.err()].into_iter().flatten().collect();
            Err(Exc::new(
                "ValueError",
                pyd::render("PastUnansweredPair", &errors),
            ))
        }
    }
}

/// `math.ceil(CARD_ANSWERABLE_HOURS)`.
fn ceil_hours(hours: f64) -> Result<i64, Stop> {
    if hours.is_nan() {
        return Err(Stop::Refused(
            "cannot convert float NaN to integer".to_owned(),
        ));
    }
    if hours.is_infinite() {
        return Err(Stop::Crashed(
            "OverflowError: cannot convert float infinity to integer".to_owned(),
        ));
    }
    #[allow(clippy::cast_possible_truncation)]
    Ok(hours.ceil() as i64)
}

/// `_live_past_verdicts(since_hours)`.
pub async fn past_verdicts(
    door: &Door,
    since_hours: i64,
    answerable_hours: f64,
) -> Result<History, Stop> {
    let window = since_hours + ceil_hours(answerable_hours)?;
    // card_proposal by (card_ts, idx): a key keeps its first place and takes its last entry
    let mut proposals: Vec<((Key, Key), Pair, Py)> = Vec::new();
    for entry in door
        .events("card_proposal", window)
        .await?
        .iterate()
        .map_err(Exc::crash)?
    {
        let attrs = attributes(&entry).map_err(Exc::crash)?;
        let pair = Pair::of(&attrs).map_err(Exc::crash)?;
        if pair.both_known() {
            let hashed = pair.hashed().map_err(Exc::crash)?;
            match proposals.iter_mut().find(|(k, _, _)| *k == hashed) {
                Some(slot) => slot.2 = entry,
                None => proposals.push((hashed, pair, entry)),
            }
        }
    }
    let mut history = History::default();
    let mut answered: HashSet<(Key, Key)> = HashSet::new();
    for entry in door
        .events("card_verdict", since_hours)
        .await?
        .iterate()
        .map_err(Exc::crash)?
    {
        let attrs = attributes(&entry).map_err(Exc::crash)?;
        let pair = Pair::of(&attrs).map_err(Exc::crash)?;
        let hashed = pair.hashed().map_err(Exc::crash)?;
        answered.insert(hashed.clone());
        let Some((_, _, proposal_entry)) = proposals.iter().find(|(k, _, _)| *k == hashed) else {
            return Err(Stop::Refused(format!(
                "card_verdict {} has no matching card_proposal event: {}",
                pair.repr(),
                attrs.repr()
            )));
        };
        let proposal = attributes(proposal_entry).map_err(Exc::crash)?;
        let first = first_evidence(&pair, &proposal)?;
        match verdict_pair(&proposal, &first, &attrs, &entry) {
            Ok(v) => history.judged.push(v),
            Err(e) if caught(&e) => {
                return Err(malformed("card_verdict/card_proposal pair", &pair, &e.text));
            }
            Err(e) => return Err(e.crash()),
        }
    }
    for (hashed, pair, proposal_entry) in &proposals {
        if answered.contains(hashed) {
            continue;
        }
        let proposal = attributes(proposal_entry).map_err(Exc::crash)?;
        let first = first_evidence(pair, &proposal)?;
        match unanswered_pair(&proposal, &first, proposal_entry) {
            Ok(u) => history.unanswered.push(u),
            Err(e) if caught(&e) => return Err(malformed("card_proposal", pair, &e.text)),
            Err(e) => return Err(e.crash()),
        }
    }
    Ok(history)
}
