//! The 채점 줄 and the 확인용 표본 (`card_live._live_score` · `tally` · `pick_confirm_samples`): how
//! often the owner's presses agreed with the agent's session-end calls, and — while that tally is
//! still too short to trust — the day's random draw of calls the owner has not looked at yet.
//!
//! A tally that cannot be read is a value the card prints as such, never a number; a sample pool
//! that cannot be read draws nothing and says why on stderr.

use super::Stop;
use super::door::Door;
use super::history::attributes;
use super::mt::Twister;
use super::py::{Exc, Py};
use super::review::{self, REVIEW_DEFER_WINDOW_HOURS};
use super::types::{Review, Score};
use crate::hook::Outcome;
use crate::hook::pyfmt::collapse;
use chrono::NaiveDate;
use std::collections::{BTreeMap, HashSet};

/// The tally's reach: every owner press since the review lane began.
const SCORE_WINDOW_HOURS: i64 = 24 * 90;
/// The sample's population: session-end calls this recent.
const SAMPLE_POPULATION_HOURS: i64 = 72;
/// How far back a 「보인」 record keeps a pair from being asked again.
const SAMPLE_SHOWN_WINDOW_HOURS: i64 = REVIEW_DEFER_WINDOW_HOURS;
/// At most this many samples a day.
const CONFIRM_SAMPLE_MAX: usize = 2;
/// `label_core.MIN_COMPARED`: below it the tally is not a rate.
pub const MIN_COMPARED: i64 = 20;
/// `label_core.AGREEMENT_FLOOR`.
pub const AGREEMENT_FLOOR: f64 = 0.80;

/// `(session id, note path)`.
type Pair = (String, String);

/// `_row_pairs(attrs)`: the pairs one `verdict_reviewed` row speaks for — a hold or delegate row
/// carries every grouped session, an agree or flip row one.
fn row_pairs(attrs: &Py) -> Result<Vec<Pair>, Exc> {
    let sessions = match attrs.get_truthy("sessions")? {
        Some(listed) => listed.clone(),
        None => Py::List(vec![attrs.get("session_id")?.cloned().unwrap_or(Py::None)]),
    };
    let note = match attrs.get("note")? {
        Some(Py::Str(note)) if !note.is_empty() => note.clone(),
        _ => return Ok(Vec::new()),
    };
    Ok(sessions
        .iterate()?
        .iter()
        .filter_map(Py::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| (s.to_owned(), note.clone()))
        .collect())
}

/// `tally(reviewed)`: agree and flip presses folded to one per pair, the last press winning;
/// how many agreed, how many pairs were compared.
fn tally(reviewed: &Py) -> Result<(i64, i64), Stop> {
    let mut last: BTreeMap<Pair, (String, bool)> = BTreeMap::new();
    for entry in reviewed.iterate().map_err(Exc::crash)? {
        let attrs = attributes(&entry).map_err(Exc::crash)?;
        let choice = attrs.get("choice").map_err(Exc::crash)?;
        let agreed = match choice.and_then(Py::as_str) {
            Some("agree") => true,
            Some("flip") => false,
            _ => continue,
        };
        let pairs = row_pairs(&attrs).map_err(Exc::crash)?;
        let at = entry.get("observed_at").map_err(Exc::crash)?;
        let (true, Some(Py::Str(at))) = (pairs.len() == 1, at) else {
            return Err(Stop::Refused(format!(
                "malformed verdict_reviewed {} row: {}",
                choice.map(Py::text).unwrap_or_default(),
                attrs.repr()
            )));
        };
        let key = pairs.into_iter().next().unwrap_or_default();
        if last
            .get(&key)
            .is_none_or(|(seen, _)| at.as_str() >= seen.as_str())
        {
            last.insert(key, (at.clone(), agreed));
        }
    }
    let agreed = last.values().filter(|(_, agree)| *agree).count();
    Ok((
        i64::try_from(agreed).unwrap_or(i64::MAX),
        i64::try_from(last.len()).unwrap_or(i64::MAX),
    ))
}

/// `pick_confirm_samples`: the day's random draw, seeded by the date so a second run of the same
/// day draws the same rows. The pool is ordered by (session, note) first, so event order never
/// moves the pick; once the tally is a rate the draw is empty.
fn pick(
    population: Vec<Review>,
    excluded: &HashSet<Pair>,
    day: NaiveDate,
    compared: i64,
) -> Vec<Review> {
    if compared >= MIN_COMPARED {
        return Vec::new();
    }
    let mut pool: BTreeMap<Pair, Review> = BTreeMap::new();
    for row in population {
        let key = (row.session_id.clone(), row.note.clone());
        if !excluded.contains(&key) {
            pool.entry(key).or_insert(row);
        }
    }
    let ordered: Vec<Review> = pool.into_values().collect();
    Twister::seeded_by(&day.format("%Y-%m-%d").to_string()).sample(&ordered, CONFIRM_SAMPLE_MAX)
}

/// The pairs named by every entry's attributes.
fn pairs_of(entries: &Py) -> Result<HashSet<Pair>, Stop> {
    let mut out = HashSet::new();
    for entry in entries.iterate().map_err(Exc::crash)? {
        let attrs = attributes(&entry).map_err(Exc::crash)?;
        out.extend(row_pairs(&attrs).map_err(Exc::crash)?);
    }
    Ok(out)
}

/// What a refused read is: the tally unreadable, or no sample.
fn refused<T>(result: Result<T, Stop>) -> Result<Result<T, String>, Stop> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(Stop::Refused(why)) => Ok(Err(collapse(&why))),
        Err(crashed @ Stop::Crashed(_)) => Err(crashed),
    }
}

/// `_live_score(reviews, day)`: the tally of the owner's presses and the day's sample, titled and
/// placed like the review rows.
pub async fn read_score(
    door: &Door,
    vault_dir: &str,
    reviews: &[Review],
    day: NaiveDate,
    out: &mut Outcome,
) -> Result<(Score, Vec<Review>), Stop> {
    let read = async {
        let reviewed = door.events("verdict_reviewed", SCORE_WINDOW_HOURS).await?;
        let (agreed, compared) = tally(&reviewed)?;
        Ok::<_, Stop>((reviewed, agreed, compared))
    };
    let Ok((reviewed, agreed, compared)) = refused(read.await)? else {
        return Ok((Score::Unreadable, Vec::new()));
    };
    let score = Score::Scored { agreed, compared };
    let drawn = async {
        let mut excluded = pairs_of(
            &door
                .events("verdict_sample_shown", SAMPLE_SHOWN_WINDOW_HOURS)
                .await?,
        )?;
        let on_lane: Vec<Pair> = reviews
            .iter()
            .flat_map(|r| {
                r.session_ids()
                    .into_iter()
                    .map(|s| (s.to_owned(), r.note.clone()))
            })
            .collect();
        let population = review::proposed_rows(door, SAMPLE_POPULATION_HOURS, out).await?;
        excluded.extend(pairs_of(&reviewed)?);
        excluded.extend(on_lane);
        Ok::<_, Stop>(pick(population, &excluded, day, compared))
    };
    match refused(drawn.await)? {
        Ok(samples) => Ok((
            score,
            review::with_titles_and_works(vault_dir, samples, out)?,
        )),
        Err(why) => {
            out.warn(&format!("[card] 확인 표본을 못 뽑았다: {why}"));
            Ok((score, Vec::new()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review(session: &str, note: &str) -> Review {
        Review {
            session_id: session.to_owned(),
            note: note.to_owned(),
            kind: "used".to_owned(),
            at: "2026-10-05T00:00:00Z".to_owned(),
            note_title: String::new(),
            work: String::new(),
            sessions: Vec::new(),
            works: Vec::new(),
            reason: String::new(),
        }
    }

    #[test]
    fn a_twentieth_compared_pair_ends_the_draw() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap_or_default();
        let pool = vec![review("a", "/n1"), review("b", "/n2"), review("c", "/n3")];
        let none = HashSet::new();
        assert_eq!(pick(pool.clone(), &none, day, 19).len(), 2);
        assert_eq!(pick(pool.clone(), &none, day, 20).len(), 0);
        let skip = HashSet::from([("a".to_owned(), "/n1".to_owned())]);
        let drawn = pick(pool, &skip, day, 0);
        assert!(drawn.iter().all(|r| r.session_id != "a"));
    }
}
