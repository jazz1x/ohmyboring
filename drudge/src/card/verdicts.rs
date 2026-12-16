//! What the card lets rest or drops (`card_verdicts.py`): a pair that got a 해/빼 in the last
//! seven days, or was shown and never answered in the last three, is not asked again.

use super::Stop;
use super::history::History;
use super::pytime::{Moment, from_iso};
use super::types::Proposal;
use chrono::{DateTime, Duration, Utc};
use std::collections::HashSet;

/// The suppression window, hours — 7 days, matching the contract's "지난 7일" rule.
pub const SUPPRESS_WINDOW_HOURS: i64 = 168;
/// The rest window, hours — 사흘: a proposal shown but never judged rests this long.
pub const REST_HOURS: i64 = 72;

/// (note, evidence note, evidence line).
type PairKey = (String, String, i64);

/// `datetime.fromisoformat(at) < cutoff` — a timestamp without an offset cannot be compared with
/// one that has it, and a string that is no timestamp is no row this function can place in time.
fn before(at: &str, cutoff: DateTime<Utc>) -> Result<bool, Stop> {
    match from_iso(at).map_err(Stop::Refused)? {
        Moment::Aware(t) => Ok(t < cutoff),
        Moment::Naive(_) => Err(Stop::Crashed(
            "TypeError: can't compare offset-naive and offset-aware datetimes".to_owned(),
        )),
    }
}

/// `_window_sets`: the pairs judged 해/빼 within the suppression window and the shown-but-unanswered
/// ones within the rest window. 미뤄 is in neither: a key carrying any verdict is never rested.
fn window_sets(
    past: &History,
    now: DateTime<Utc>,
) -> Result<(HashSet<PairKey>, HashSet<PairKey>), Stop> {
    let cutoff = now - Duration::hours(SUPPRESS_WINDOW_HOURS);
    let rest_cutoff = now - Duration::hours(REST_HOURS);
    let judged: HashSet<PairKey> = past
        .judged
        .iter()
        .map(|v| (v.note.clone(), v.evidence_note.clone(), v.evidence_line))
        .collect();
    let mut recent = HashSet::new();
    for verdict in &past.judged {
        if !matches!(verdict.choice.as_str(), "do" | "drop") || before(&verdict.at, cutoff)? {
            continue;
        }
        recent.insert((
            verdict.note.clone(),
            verdict.evidence_note.clone(),
            verdict.evidence_line,
        ));
    }
    let mut rested = HashSet::new();
    for pair in &past.unanswered {
        let key = (
            pair.note.clone(),
            pair.evidence_note.clone(),
            pair.evidence_line,
        );
        if judged.contains(&key) || before(&pair.at, rest_cutoff)? {
            continue;
        }
        rested.insert(key);
    }
    Ok((recent, rested))
}

/// `resting_notes`: the note-level view of the same windows, so advise can skip a candidate before
/// spending a model call on it. Coarser on purpose — `suppressed` stays the source of truth.
pub fn resting_notes(past: &History, now: DateTime<Utc>) -> Result<HashSet<String>, Stop> {
    let (recent, rested) = window_sets(past, now)?;
    Ok(recent
        .into_iter()
        .chain(rested)
        .map(|(note, _, _)| note)
        .collect())
}

/// `suppressed`: split resolved candidates into (kept, dropped) by their note and first evidence.
pub fn suppressed(
    candidates: Vec<Proposal>,
    past: &History,
    now: DateTime<Utc>,
) -> Result<(Vec<Proposal>, Vec<Proposal>), Stop> {
    let (recent, rested) = window_sets(past, now)?;
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for candidate in candidates {
        let Some(first) = candidate.evidence.first() else {
            kept.push(candidate);
            continue;
        };
        let key = (candidate.note.clone(), first.note.clone(), first.line);
        if recent.contains(&key) || rested.contains(&key) {
            dropped.push(candidate);
        } else {
            kept.push(candidate);
        }
    }
    Ok((kept, dropped))
}
