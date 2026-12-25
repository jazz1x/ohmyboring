//! The review lane's reads (`card_live._live_proposed` and what it leans on): what the agent
//! classified at session end over the last day, folded to one row per note and verdict, minus
//! what the owner held, each with the note's title and the work its session left in the vault.
//!
//! A row missing a field the card needs is a refusal, never a skipped row: a dropped row is a
//! judgment the owner was never shown.

use super::Stop;
use super::door::Door;
use super::history::attributes;
use super::py::{Exc, Py};
use super::pyd::{self, FieldError};
use super::pytime::kst_date;
use super::types::Review;
use super::vault;
use crate::advice_write::prompt::split_frontmatter;
use crate::hook::Outcome;
use crate::hook::uptake::{is_recorded_sentence, note_fields};
use std::collections::{BTreeMap, HashSet};

/// How many of the agent's classifications the lane shows.
pub const REVIEW_LIMIT: usize = 3;
/// The lane's window: what the agent proposed over the last day.
pub const REVIEW_SINCE_HOURS: i64 = 24;
/// How long a held pair stays away — a week, the advice lane's own window.
pub const REVIEW_DEFER_WINDOW_HOURS: i64 = 168;

/// What `/vault/wiki` says about a session: `(wiki number, date, work line)` per note it left.
type Works = BTreeMap<String, Vec<(u128, String, String)>>;

/// `note_ref.note_fields(value)["note"]`: a wiki path in the engine's 11-digit spelling, anything
/// else as given. What is not text and not empty is the `TypeError` `re.match` raises.
fn classify_note(value: &Py) -> Result<Py, Exc> {
    let Py::Str(text) = value else {
        if value.truthy() {
            return Err(Exc::new(
                "TypeError",
                format!(
                    "expected string or bytes-like object, got '{}'",
                    value.type_name()
                ),
            ));
        }
        return Ok(value.clone());
    };
    let (note, _) = note_fields(text).map_err(|c| Exc::new("RegexError", c.0))?;
    Ok(Py::Str(note))
}

/// One `verdict_proposed` entry as a row: `ProposedVerdict(...)` over the attributes.
fn review_of(attrs: &Py, entry: &Py) -> Result<Review, Stop> {
    let malformed = |text: &str| {
        Stop::Refused(format!(
            "malformed verdict_proposed row: {}: {text}",
            attrs.repr()
        ))
    };
    let read = || -> Result<[Py; 5], Exc> {
        let session = attrs.item("session_id")?.clone();
        let note = classify_note(attrs.item("note")?)?;
        let kind = attrs.item("kind")?.clone();
        let at = entry.item("observed_at")?.clone();
        let reason = attrs
            .get_truthy("reason")?
            .cloned()
            .unwrap_or_else(|| Py::str(""));
        Ok([session, note, kind, at, reason])
    };
    let [session, note, kind, at, reason] = match read() {
        Ok(fields) => fields,
        // what the constructor's arguments raise is what the row is refused for
        Err(e) if matches!(e.name, "KeyError" | "TypeError") => return Err(malformed(&e.text)),
        Err(e) => return Err(e.crash()),
    };
    let loc = |name: &str| vec![name.to_owned()];
    let fields = (
        pyd::string(&loc("session_id"), &session, 0),
        pyd::string(&loc("note"), &note, 0),
        pyd::literal(&loc("kind"), &kind, &["used", "contested"]),
        pyd::string(&loc("at"), &at, 0),
        pyd::string(&loc("reason"), &reason, 0),
    );
    match fields {
        (Ok(session_id), Ok(note), Ok(kind), Ok(at), Ok(reason)) => Ok(Review {
            session_id,
            note,
            kind,
            at,
            note_title: String::new(),
            work: String::new(),
            sessions: Vec::new(),
            works: Vec::new(),
            reason,
        }),
        (session, note, kind, at, reason) => {
            let errors: Vec<FieldError> = [
                session.err(),
                note.err(),
                kind.err(),
                at.err(),
                reason.err(),
            ]
            .into_iter()
            .flatten()
            .collect();
            Err(malformed(&pyd::render("ProposedVerdict", &errors)))
        }
    }
}

/// `_proposed_rows(since_hours)`: every session-end proposal as a row, in event order. A `used`
/// call whose sentence only reports writing the note down is not one, and is counted on stderr.
pub async fn proposed_rows(
    door: &Door,
    hours: i64,
    out: &mut Outcome,
) -> Result<Vec<Review>, Stop> {
    let mut parsed = Vec::new();
    let mut hidden = 0usize;
    for entry in door
        .events("verdict_proposed", hours)
        .await?
        .iterate()
        .map_err(Exc::crash)?
    {
        let attrs = attributes(&entry).map_err(Exc::crash)?;
        let row = review_of(&attrs, &entry)?;
        if row.kind == "used"
            && is_recorded_sentence(&row.reason).map_err(|c| Stop::Crashed(c.0))?
        {
            hidden += 1;
        } else {
            parsed.push(row);
        }
    }
    if hidden > 0 {
        out.warn(&format!(
            "[card] {hidden} used proposal(s) hidden — the sentence reports writing the note, not using it"
        ));
    }
    Ok(parsed)
}

/// `_group_reviews`: the same note judged the same way is one row, the first sighting leading.
fn group(rows: Vec<Review>) -> Vec<Review> {
    let mut order: Vec<(String, String)> = Vec::new();
    let mut groups: BTreeMap<(String, String), Vec<Review>> = BTreeMap::new();
    for row in rows {
        let key = (row.note.clone(), row.kind.clone());
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        groups.entry(key).or_default().push(row);
    }
    order
        .into_iter()
        .filter_map(|key| groups.remove(&key))
        .map(|members| {
            let mut first = members[0].clone();
            if members.len() > 1 {
                first.sessions = members.iter().map(|m| m.session_id.clone()).collect();
                first.reason = members
                    .iter()
                    .find(|m| !m.reason.is_empty())
                    .map(|m| m.reason.clone())
                    .unwrap_or_default();
            }
            first
        })
        .collect()
}

/// A text field that is one of `used` / `contested`.
fn is_kind(v: Option<&Py>) -> bool {
    matches!(v.and_then(Py::as_str), Some("used" | "contested"))
}

/// `_delegated_reasons`: the reason the model gave for every pair it judged when handed the call.
async fn delegated(door: &Door, hours: i64) -> Result<BTreeMap<(String, String), String>, Stop> {
    let mut out: BTreeMap<(String, String), (String, String)> = BTreeMap::new();
    for entry in door
        .events("verdict_reviewed", hours)
        .await?
        .iterate()
        .map_err(Exc::crash)?
    {
        let attrs = attributes(&entry).map_err(Exc::crash)?;
        let get = |name: &str| attrs.get(name).map_err(Exc::crash);
        if get("choice")?.and_then(Py::as_str) != Some("delegate") {
            continue;
        }
        let (note, proposed) = (get("note")?, get("proposed_kind")?);
        let (kind, reason) = (get("kind")?, get("reason")?);
        let at = entry.get("observed_at").map_err(Exc::crash)?;
        let (
            Some(Py::Str(note)),
            Some(Py::Str(proposed)),
            Some(Py::Str(reason)),
            Some(Py::Str(at)),
        ) = (note, proposed, reason, at)
        else {
            continue;
        };
        if note.is_empty()
            || reason.is_empty()
            || !is_kind(Some(&Py::str(proposed)))
            || !is_kind(kind)
        {
            continue;
        }
        let key = (note.clone(), proposed.clone());
        if out
            .get(&key)
            .is_none_or(|(_, seen)| at.as_str() >= seen.as_str())
        {
            out.insert(key, (reason.clone(), at.clone()));
        }
    }
    Ok(out
        .into_iter()
        .map(|(k, (reason, _))| (k, reason))
        .collect())
}

/// `_deferred_review_pairs`: the pairs the owner held within the week.
async fn deferred(door: &Door) -> Result<HashSet<(String, String)>, Stop> {
    let mut out = HashSet::new();
    for entry in door
        .events("verdict_reviewed", REVIEW_DEFER_WINDOW_HOURS)
        .await?
        .iterate()
        .map_err(Exc::crash)?
    {
        let attrs = attributes(&entry).map_err(Exc::crash)?;
        let get = |name: &str| attrs.get(name).map_err(Exc::crash);
        if get("choice")?.and_then(Py::as_str) != Some("defer") {
            continue;
        }
        let (note, kind) = (get("note")?, get("proposed_kind")?);
        let note = note.and_then(Py::as_str).filter(|n| !n.is_empty());
        let (Some(note), true) = (note, is_kind(kind)) else {
            return Err(Stop::Refused(format!(
                "malformed verdict_reviewed hold row: {}",
                attrs.repr()
            )));
        };
        out.insert((note.to_owned(), kind.map(Py::text).unwrap_or_default()));
    }
    Ok(out)
}

/// `_frontmatter_fields(text)`: the four keys the card reads from a note's frontmatter, quotes
/// stripped; a key written twice keeps its last value.
fn frontmatter_fields(text: &str) -> BTreeMap<String, String> {
    let Some((front, _)) = split_frontmatter(text) else {
        return BTreeMap::new();
    };
    let mut fields = BTreeMap::new();
    for line in front.split('\n') {
        for key in ["title", "project", "date", "omb_session_id"] {
            if let Some(value) = line
                .strip_prefix(key)
                .and_then(|rest| rest.strip_prefix(':'))
            {
                fields.insert(
                    key.to_owned(),
                    value
                        .trim_matches([' ', '\t'])
                        .trim_matches(['\'', '"'])
                        .to_owned(),
                );
            }
        }
    }
    fields
}

/// `_work_line(fields)`: `project · MM-DD · title`, the parts there are — a project or a day the
/// title already names is not said a second time.
fn work_line(fields: &BTreeMap<String, String>) -> String {
    let get = |k: &str| fields.get(k).cloned().unwrap_or_default();
    let date = get("date");
    let title = get("title");
    let project = get("project");
    let day: String = if date.chars().count() >= 10 {
        date.chars().skip(5).take(5).collect()
    } else {
        date
    };
    let unless_in_title = |part: String| {
        if !part.is_empty() && title.contains(&part) {
            String::new()
        } else {
            part
        }
    };
    [
        unless_in_title(project),
        unless_in_title(day),
        title.clone(),
    ]
    .into_iter()
    .filter(|p| !p.is_empty())
    .collect::<Vec<_>>()
    .join(" · ")
}

/// `f.read(4096)` in text mode with `errors="replace"`: the first 4096 characters, newlines
/// folded to `\n`.
fn head_of(path: &std::path::Path) -> Option<String> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    let file = std::fs::File::open(path).ok()?;
    file.take(4096 * 4 + 8).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    Some(text.chars().take(4096).collect())
}

/// `int(m.group(1))` of `wiki-(\d+)\.md$` searched in the path, else 0.
fn wiki_number(path: &str) -> u128 {
    path.strip_suffix(".md")
        .and_then(|stem| stem.rsplit_once("wiki-"))
        .map(|(_, digits)| digits)
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0)
}

/// `_session_works`: every wiki note's session, over the whole vault, in file-name order.
#[allow(clippy::case_sensitive_file_extension_comparisons)] // glob("*.md") is case-sensitive
fn session_works(vault_dir: &str, out: &mut Outcome) -> Works {
    let wiki = std::path::Path::new(vault_dir).join("wiki");
    let mut names: Vec<String> = std::fs::read_dir(&wiki)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".md") && !n.starts_with('.'))
        .collect();
    names.sort();
    let mut works = Works::new();
    let mut unreadable = 0usize;
    for name in names {
        let path = wiki.join(&name);
        let Some(head) = head_of(&path) else {
            unreadable += 1;
            continue;
        };
        let fields = frontmatter_fields(&head);
        if let Some(session) = fields.get("omb_session_id").filter(|s| !s.is_empty()) {
            let date: String = fields
                .get("date")
                .map_or_else(String::new, |d| d.chars().take(10).collect());
            works.entry(session.clone()).or_default().push((
                wiki_number(&path.to_string_lossy()),
                date,
                work_line(&fields),
            ));
        }
    }
    if unreadable > 0 {
        out.warn(&format!(
            "[card] {unreadable} vault note(s) unreadable — their sessions show by id"
        ));
    }
    works
}

/// `_work_at(notes, proposal_day)`: the latest note the session left on or before the day; none
/// that early, its first note. Of equal numbers the first stays, as `max` and `min` keep it.
fn work_at(notes: &[(u128, String, String)], day: &str) -> String {
    let latest = notes
        .iter()
        .filter(|(_, date, _)| !date.is_empty() && date.as_str() <= day)
        .reduce(|best, n| if n.0 > best.0 { n } else { best });
    let first = || {
        notes.iter().reduce(|best, n| {
            if (n.0 == 0, n.0) < (best.0 == 0, best.0) {
                n
            } else {
                best
            }
        })
    };
    latest
        .or_else(first)
        .map(|(_, _, line)| line.clone())
        .unwrap_or_default()
}

/// `_with_titles_and_works(rows)`: what the vault knows of each row's note and session.
pub fn with_titles_and_works(
    vault_dir: &str,
    rows: Vec<Review>,
    out: &mut Outcome,
) -> Result<Vec<Review>, Stop> {
    let works = if rows.is_empty() {
        Works::new()
    } else {
        session_works(vault_dir, out)
    };
    let of = |session: &str, day: &str| {
        works
            .get(session)
            .map_or_else(String::new, |notes| work_at(notes, day))
    };
    let mut done = Vec::with_capacity(rows.len());
    for mut row in rows {
        let day = kst_date(&row.at)
            .map_err(Stop::Refused)?
            .format("%Y-%m-%d")
            .to_string();
        row.note_title = vault::read_note(vault_dir, &row.note)
            .and_then(|text| frontmatter_fields(&text).remove("title"))
            .unwrap_or_default();
        row.work = of(&row.session_id, &day);
        if !row.sessions.is_empty() {
            row.works = row.sessions.iter().map(|s| of(s, &day)).collect();
        }
        done.push(row);
    }
    Ok(done)
}

/// `_live_proposed(hours)`: contested first, then newest first; one row per session, note and
/// verdict; one row per note and verdict across sessions; a pair the model judged carries its
/// reason; a pair the owner held stays away; at most [`REVIEW_LIMIT`].
pub async fn read_proposed(
    door: &Door,
    vault_dir: &str,
    hours: i64,
    out: &mut Outcome,
) -> Result<Vec<Review>, Stop> {
    let mut rows = proposed_rows(door, hours, out).await?;
    // both sorts are stable, the first newest-first and the second keeping contested at the head
    rows.sort_by(|a, b| b.at.cmp(&a.at));
    rows.sort_by_key(|r| r.kind != "contested");
    let mut seen = HashSet::new();
    rows.retain(|r| seen.insert((r.session_id.clone(), r.note.clone(), r.kind.clone())));
    let mut grouped = group(rows);
    if !grouped.is_empty() {
        let judged = delegated(door, hours).await?;
        for row in &mut grouped {
            if let Some(reason) = judged.get(&(row.note.clone(), row.kind.clone())) {
                row.reason.clone_from(reason);
            }
        }
        let held = deferred(door).await?;
        grouped.retain(|r| !held.contains(&(r.note.clone(), r.kind.clone())));
    }
    grouped.truncate(REVIEW_LIMIT);
    with_titles_and_works(vault_dir, grouped, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wiki_note_is_padded_to_eleven_digits_and_anything_else_is_kept() {
        let padded = classify_note(&Py::str("/vault/wiki/wiki-0576.md")).ok();
        assert_eq!(padded, Some(Py::str("/vault/wiki/wiki-00000000576.md")));
        let other = classify_note(&Py::str("notes/today.md")).ok();
        assert_eq!(other, Some(Py::str("notes/today.md")));
        assert_eq!(classify_note(&Py::None).ok(), Some(Py::None));
        assert!(classify_note(&Py::Int(5)).is_err());
    }

    #[test]
    fn the_work_of_a_session_is_the_latest_note_on_or_before_the_day() {
        let notes = vec![
            (10, "2026-10-01".to_owned(), "a".to_owned()),
            (20, "2026-10-05".to_owned(), "b".to_owned()),
            (30, "2026-10-09".to_owned(), "c".to_owned()),
        ];
        assert_eq!(work_at(&notes, "2026-10-06"), "b");
        assert_eq!(work_at(&notes, "2026-09-30"), "a");
        assert_eq!(work_at(&[], "2026-10-06"), "");
    }

    #[test]
    fn a_work_line_keeps_the_month_and_day_and_drops_the_empty_parts() {
        let mut fields = BTreeMap::new();
        fields.insert("project".to_owned(), "alpha".to_owned());
        fields.insert("date".to_owned(), "2026-10-05T01:02:03".to_owned());
        assert_eq!(work_line(&fields), "alpha · 10-05");
        fields.insert("title".to_owned(), "배포".to_owned());
        assert_eq!(work_line(&fields), "alpha · 10-05 · 배포");
    }

    #[test]
    fn a_project_and_a_day_the_title_already_names_are_not_said_twice() {
        let mut fields = BTreeMap::new();
        fields.insert("project".to_owned(), "ds-pilot".to_owned());
        fields.insert("date".to_owned(), "2026-12-16T09:00:00".to_owned());
        fields.insert(
            "title".to_owned(),
            "[FEDEV-1301] 시계 표시 정리 (ds-pilot, 2026-12-16)".to_owned(),
        );
        assert_eq!(
            work_line(&fields),
            "[FEDEV-1301] 시계 표시 정리 (ds-pilot, 2026-12-16)"
        );
        fields.insert("title".to_owned(), "정리 (ds-pilot)".to_owned());
        assert_eq!(work_line(&fields), "12-16 · 정리 (ds-pilot)");
    }

    #[test]
    fn frontmatter_values_lose_their_quotes_and_the_last_one_wins() {
        let text = "---\ntitle: 'first'\ntitle:  \"second\" \nproject:alpha\nother: x\n---\nbody";
        let fields = frontmatter_fields(text);
        assert_eq!(fields.get("title").map(String::as_str), Some("second"));
        assert_eq!(fields.get("project").map(String::as_str), Some("alpha"));
        assert_eq!(fields.len(), 2);
    }

    #[test]
    fn a_wiki_number_is_the_digits_at_the_end_of_the_path() {
        assert_eq!(wiki_number("/v/wiki/wiki-0042.md"), 42);
        assert_eq!(wiki_number("/v/wiki/daily-brief-2026-10-05.md"), 0);
        assert_eq!(wiki_number("/v/wiki/wiki-x.md"), 0);
    }
}
