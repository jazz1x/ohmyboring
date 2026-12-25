//! The execute lane's reads (`card._nodes.read_repairs` · `card_live._live_repairs` ·
//! `_live_concept_repairs` · `_live_merged_yesterday` · `_held_repair_subjects` ·
//! `card_repair_judge.judged_map`): the door's groups of spellings, kept only when the repair
//! judge called them the same name or could not tell, plus one concept-name group.
//!
//! A group that does not rebuild is a refusal, never a skipped row: a dropped row here is a
//! merge the owner was never shown.

use super::Stop;
use super::door::Door;
use super::history::{attributes, to_int};
use super::py::{Exc, Py};
use super::pyd::{self, FieldError};
use super::review::REVIEW_DEFER_WINDOW_HOURS;
use super::types::{PLURAL_BATCH_SUBJECT, Repair, RepairJudgment, RepairKind};
use crate::ingest::group_key;
use crate::verdict_window::py_repr;
use std::collections::{BTreeMap, HashSet};

/// How many groups the lane shows.
pub const REPAIRS_LIMIT: usize = 3;
/// How many groups it asks the door for: the door's own ceiling, judged and filtered afterwards.
const REPAIRS_SCAN_LIMIT: i64 = 50;
/// `card_types.COMMENT_WINDOW_HOURS`: how far back the owner's comment still rests its group.
const COMMENT_WINDOW_HOURS: i64 = 168;
/// How far back a judgment is still read — thirty days.
const JUDGED_WINDOW_HOURS: i64 = 24 * 30;
/// `card_types.REPAIR_JUDGE_VERDICTS`.
const VERDICTS: [&str; 3] = ["same_name", "generic", "unsure"];
/// `card_types.REPAIR_JUDGE_PROMPT_VERSION`: a judgment asked under another version is not read.
const PROMPT_VERSION: i64 = 2;

/// `card.CONCEPT_LIST_LIMIT`: the bundles that are not plural-only, listed one by one under the
/// batch row.
const CONCEPT_LIST_LIMIT: usize = 3;

/// `group` without `key` (`{k: v for k, v in group.items() if k != key}`); anything but a dict is
/// left for `repair_of` to refuse as Python's `**` would.
fn without_key(group: &Py, key: &str) -> Py {
    match group {
        Py::Dict(pairs) => Py::Dict(pairs.iter().filter(|(k, _)| k != key).cloned().collect()),
        other => other.clone(),
    }
}

/// `batch.get(name) or 0`, as a whole number.
fn count_or_zero(batch: &Py, name: &str) -> Result<i64, Stop> {
    match batch.get(name).map_err(Exc::crash)? {
        None | Some(Py::None) => Ok(0),
        Some(Py::Int(n)) => Ok(*n),
        Some(Py::Bool(b)) => Ok(i64::from(*b)),
        Some(other) => Err(Stop::Crashed(format!(
            "unsupported: plural_batch {name} is a {}, not a whole number",
            other.type_name()
        ))),
    }
}

/// `card._plural_batch_rows`: the batch row the door's GET offers — none when no bundle differs
/// only by a plural any more, or when the owner held or dropped it within the week.
fn plural_batch_row(batch: &Py, held: &HashSet<String>) -> Result<Option<Repair>, Stop> {
    let bundles = count_or_zero(batch, "bundles")?;
    if bundles <= 0 || held.contains(PLURAL_BATCH_SUBJECT) {
        return Ok(None);
    }
    let listed = match batch.get("examples").map_err(Exc::crash)? {
        Some(v) if v.truthy() => v.iterate().map_err(Exc::crash)?,
        _ => Vec::new(),
    };
    let text_of = |v: &Py| -> Result<String, Stop> {
        v.as_str()
            .map(str::to_owned)
            .ok_or_else(|| Stop::Crashed(format!("unsupported: plural_batch name {}", v.repr())))
    };
    let mut variants = Vec::new();
    let mut examples = Vec::new();
    for example in &listed {
        let to = text_of(example.item("to").map_err(Exc::crash)?)?;
        let from = example
            .item("from")
            .and_then(Py::iterate)
            .map_err(Exc::crash)?
            .iter()
            .map(text_of)
            .collect::<Result<Vec<_>, _>>()?;
        examples.push(format!("{} → {to}", from.join(", ")));
        variants.push(to);
        variants.extend(from);
    }
    if variants.len() < 2 {
        variants = vec![PLURAL_BATCH_SUBJECT.to_owned(); 2];
    }
    Ok(Some(Repair {
        subject: PLURAL_BATCH_SUBJECT.to_owned(),
        variants,
        rows: bundles,
        notes: count_or_zero(batch, "notes")?,
        change_rows: None,
        change_notes: None,
        judgment: None,
        kind: RepairKind::ConceptPlural,
        examples,
    }))
}

/// What the lane hands the card.
#[derive(Debug)]
pub struct Lane {
    pub repairs: Vec<Repair>,
    pub total_groups: i64,
    pub merged_yesterday: Option<i64>,
}

/// `(subject, sorted variants)`: the identity of a group.
type Key = (String, Vec<String>);

/// `_held_repair_subjects`: what the owner held or dropped within the week. A concept row's hold
/// must not hide a claim subject of the same spelling.
async fn held(door: &Door) -> Result<HashSet<String>, Stop> {
    let mut out = HashSet::new();
    for entry in door
        .events("repair_reviewed", REVIEW_DEFER_WINDOW_HOURS)
        .await?
        .iterate()
        .map_err(Exc::crash)?
    {
        let attrs = attributes(&entry).map_err(Exc::crash)?;
        let subject = attrs.get("subject").map_err(Exc::crash)?;
        let Some(Py::Str(subject)) = subject.filter(|s| s.truthy()) else {
            return Err(Stop::Refused(format!(
                "malformed repair_reviewed row: {}",
                entry.repr()
            )));
        };
        let concept =
            attrs.get("kind").map_err(Exc::crash)?.and_then(Py::as_str) == Some("concept");
        out.insert(if concept {
            format!("concept:{subject}")
        } else {
            subject.clone()
        });
    }
    // the owner's comment on a repair row rests its group too (C-CARD-POLISH1 W7)
    for entry in door
        .events("card_comment", COMMENT_WINDOW_HOURS)
        .await?
        .iterate()
        .map_err(Exc::crash)?
    {
        let attrs = attributes(&entry).map_err(Exc::crash)?;
        let text_of = |name: &str| -> Result<Option<String>, Stop> {
            Ok(attrs
                .get(name)
                .map_err(Exc::crash)?
                .and_then(Py::as_str)
                .map(str::to_owned))
        };
        if text_of("judge")?.as_deref() != Some("owner")
            || text_of("lane")?.as_deref() != Some("repair")
        {
            continue;
        }
        let subject = attrs.get("subject").map_err(Exc::crash)?;
        let Some(Py::Str(subject)) = subject.filter(|s| s.truthy()) else {
            return Err(Stop::Refused(format!(
                "malformed card_comment row: {}",
                entry.repr()
            )));
        };
        out.insert(subject.clone());
    }
    Ok(out)
}

/// `judged_map(entries)`: the newest judgment of each group. A row of the wrong shape is a
/// refusal; the missing judgment would come back as a generic group or a second model call.
fn judged_map(entries: &Py) -> Result<BTreeMap<Key, (String, RepairJudgment)>, Stop> {
    let mut out: BTreeMap<Key, (String, RepairJudgment)> = BTreeMap::new();
    for entry in entries.iterate().map_err(Exc::crash)? {
        let attrs = attributes(&entry).map_err(Exc::crash)?;
        let get = |name: &str| attrs.get(name).map_err(Exc::crash);
        let version = get("prompt_version")?;
        let current = match version {
            Some(Py::Int(v)) => *v == PROMPT_VERSION,
            #[allow(clippy::cast_precision_loss, clippy::float_cmp)] // `2.0 == 2` is True
            Some(Py::Float(v)) => *v == PROMPT_VERSION as f64,
            _ => false,
        };
        if !current {
            continue;
        }
        let at = entry.get("observed_at").map_err(Exc::crash)?;
        let row = (|| {
            let subject = get("subject").ok()??.as_str().filter(|s| !s.is_empty())?;
            let Py::List(variants) = get("variants").ok()?? else {
                return None;
            };
            let variants: Vec<&str> = variants.iter().map(Py::as_str).collect::<Option<_>>()?;
            let verdict = get("verdict")
                .ok()??
                .as_str()
                .filter(|v| VERDICTS.contains(v))?;
            let reason = get("reason").ok()??.as_str().filter(|s| !s.is_empty())?;
            let at = at?.as_str()?;
            (!variants.is_empty()).then_some((subject, variants, verdict, reason, at))
        })();
        let Some((subject, variants, verdict, reason, at)) = row else {
            return Err(Stop::Refused(format!(
                "malformed repair_judged row: {}",
                attrs.repr()
            )));
        };
        let mut sorted: Vec<String> = variants.into_iter().map(str::to_owned).collect();
        sorted.sort();
        let key = (subject.to_owned(), sorted.clone());
        if out.get(&key).is_some_and(|(seen, _)| at < seen.as_str()) {
            continue;
        }
        if sorted.len() < 2 {
            let shown = Py::List(sorted.iter().map(Py::str).collect());
            return Err(Stop::Refused(pyd::render(
                "RepairJudgment",
                &[pyd::list_too_short(
                    &["variants".to_owned()],
                    &shown,
                    2,
                    sorted.len(),
                )],
            )));
        }
        out.insert(
            key,
            (
                at.to_owned(),
                RepairJudgment {
                    verdict: verdict.to_owned(),
                    reason: reason.to_owned(),
                    variants: sorted,
                },
            ),
        );
    }
    Ok(out)
}

/// `sorted(variants)` as the judged groups are keyed: `None` when the spellings are not text (no
/// judgment is keyed by them), the `TypeError` when they cannot be ordered at all.
fn sorted_spellings(variants: &Py) -> Result<Option<Vec<String>>, Exc> {
    let items = variants.iterate()?;
    if let Some(text) = items.iter().map(Py::as_str).collect::<Option<Vec<&str>>>() {
        let mut sorted: Vec<String> = text.into_iter().map(str::to_owned).collect();
        sorted.sort();
        return Ok(Some(sorted));
    }
    let number = |v: &Py| matches!(v, Py::Int(_) | Py::Float(_) | Py::Bool(_));
    for pair in items.windows(2) {
        let comparable = (number(&pair[0]) && number(&pair[1]))
            || (matches!(
                (&pair[0], &pair[1]),
                (Py::Str(_), Py::Str(_)) | (Py::List(_), Py::List(_))
            ));
        if !comparable {
            return Err(Exc::new(
                "TypeError",
                format!(
                    "'<' not supported between instances of '{}' and '{}'",
                    pair[1].type_name(),
                    pair[0].type_name()
                ),
            ));
        }
    }
    Ok(None)
}

/// `Repair(**group, judgment=…)` or `Repair(**group, kind="concept")`: pydantic reads the group's
/// own keys and ignores the ones the model does not have.
#[allow(clippy::too_many_lines)] // one pydantic model, field by field, as `card_types.Repair` reads it
fn repair_of(
    group: &Py,
    judgment: Option<&RepairJudgment>,
    kind: RepairKind,
) -> Result<Repair, Stop> {
    let extra = if kind == RepairKind::Concept {
        "kind"
    } else {
        "judgment"
    };
    if group.get(extra).map_err(Exc::crash)?.is_some() {
        return Err(Exc::new(
            "TypeError",
            format!("card_types.Repair() got multiple values for keyword argument '{extra}'"),
        )
        .crash());
    }
    let Py::Dict(pairs) = group else {
        return Err(Exc::new(
            "TypeError",
            format!(
                "card_types.Repair() argument after ** must be a mapping, not {}",
                group.type_name()
            ),
        )
        .crash());
    };
    let kwargs = {
        let mut shown: Vec<String> = pairs
            .iter()
            .map(|(k, v)| format!("{}: {}", py_repr(k), v.repr()))
            .collect();
        shown.push(match judgment {
            Some(j) => format!(
                "'judgment': RepairJudgment(subject={}, variants={}, verdict={}, reason={}, judge='agent:repair-judge', prompt_version=2, comment_ids=[])",
                py_repr(&group.item("subject").map(Py::text).unwrap_or_default()),
                Py::List(j.variants.iter().map(Py::str).collect()).repr(),
                py_repr(&j.verdict),
                py_repr(&j.reason)
            ),
            None => "'kind': 'concept'".to_owned(),
        });
        format!("{{{}}}", shown.join(", "))
    };
    let mut errors: Vec<FieldError> = Vec::new();
    let subject = field(group, "subject", &kwargs, &mut errors, |loc, v| {
        pyd::string(loc, v, 0).map_err(|e| vec![e])
    })?;
    let variants = field(group, "variants", &kwargs, &mut errors, |loc, v| {
        pyd::string_list(loc, v, 2)
    })?;
    let rows = field(group, "rows", &kwargs, &mut errors, |loc, v| {
        pyd::int_lax(loc, v).map_err(|e| vec![e])
    })?;
    let notes = field(group, "notes", &kwargs, &mut errors, |loc, v| {
        pyd::int_lax(loc, v).map_err(|e| vec![e])
    })?;
    // `int | None = None`: absent or null is None. A malformed value's error text is this
    // port's own (pydantic's union reports two lines); no parity case feeds one.
    let mut optional_int = |name: &str| -> Result<Option<i64>, Stop> {
        match group.get(name).map_err(Exc::crash)? {
            None | Some(Py::None) => Ok(None),
            Some(v) => match pyd::int_lax(&[name.to_owned()], v) {
                Ok(n) => Ok(Some(n)),
                Err(e) => {
                    errors.push(e);
                    Ok(None)
                }
            },
        }
    };
    let change_rows = optional_int("change_rows")?;
    let change_notes = optional_int("change_notes")?;
    let given = match (kind, group.get("kind").map_err(Exc::crash)?) {
        (RepairKind::Subject, Some(v)) => {
            match pyd::literal(&["kind".to_owned()], v, &["subject", "concept"]) {
                Ok(name) => Some(name),
                Err(e) => {
                    errors.push(e);
                    None
                }
            }
        }
        _ => None,
    };
    let (Some(subject), Some(variants), Some(rows), Some(notes)) = (subject, variants, rows, notes)
    else {
        return Err(Stop::Refused(pyd::render("Repair", &errors)));
    };
    if !errors.is_empty() {
        return Err(Stop::Refused(pyd::render("Repair", &errors)));
    }
    let kind = match given.as_deref() {
        Some("concept") => RepairKind::Concept,
        Some(_) => RepairKind::Subject,
        None => kind,
    };
    Ok(Repair {
        subject,
        variants,
        rows,
        notes,
        change_rows,
        change_notes,
        judgment: judgment.cloned(),
        kind,
        examples: Vec::new(),
    })
}

/// One required field of a model: read by `parse`, or `Field required` when the group lacks it.
fn field<T>(
    group: &Py,
    name: &str,
    kwargs: &str,
    errors: &mut Vec<FieldError>,
    parse: impl FnOnce(&[String], &Py) -> Result<T, Vec<FieldError>>,
) -> Result<Option<T>, Stop> {
    let loc = [name.to_owned()];
    let Some(value) = group.get(name).map_err(Exc::crash)? else {
        errors.push(pyd::missing(&loc, &Py::Dict(Vec::new())).shown_as(kwargs.to_owned()));
        return Ok(None);
    };
    Ok(match parse(&loc, value) {
        Ok(read) => Some(read),
        Err(found) => {
            errors.extend(found);
            None
        }
    })
}

/// `_live_merged_yesterday`: the sum of yesterday's `deleted_rows`, or `None` when nothing merged.
async fn merged_yesterday(door: &Door) -> Result<Option<i64>, Stop> {
    let entries = door.events("subject_merged", 24).await?;
    if !entries.truthy() {
        return Ok(None);
    }
    let mut sum = 0i64;
    for entry in entries.iterate().map_err(Exc::crash)? {
        let attrs = entry
            .get_truthy("attributes")
            .map_err(Exc::crash)?
            .cloned()
            .unwrap_or(Py::Dict(Vec::new()));
        let deleted = attrs.get_truthy("deleted_rows").map_err(Exc::crash)?;
        if let Some(deleted) = deleted {
            sum += to_int(deleted).map_err(Exc::crash)?;
        }
    }
    Ok(Some(sum))
}

/// `payload[key]` as the whole number the head line adds up.
fn count(payload: &Py, key: &str) -> Result<i64, Stop> {
    match payload.item(key).map_err(Exc::crash)? {
        Py::Int(i) => Ok(*i),
        Py::Bool(b) => Ok(i64::from(*b)),
        other => Err(Stop::Crashed(format!(
            "unsupported: {key} is a {}, not a whole number",
            other.type_name()
        ))),
    }
}

/// `read_repairs`: the door's claim-subject groups judged same-name or unsure, kept to
/// [`REPAIRS_LIMIT`] with one slot held for the biggest concept-name group, then yesterday's
/// merged rows.
pub async fn read(door: &Door) -> Result<Lane, Stop> {
    let held = held(door).await?;
    let held_folded: HashSet<String> = held.iter().map(|s| group_key(s)).collect();
    let split = door
        .json(&format!(
            "/repairs/split-subjects?limit={REPAIRS_SCAN_LIMIT}"
        ))
        .await?;
    let judged = judged_map(&door.events("repair_judged", JUDGED_WINDOW_HOURS).await?)?;
    let concept = door
        .json(&format!(
            "/repairs/concept-variants?limit={REPAIRS_SCAN_LIMIT}&plural=exclude"
        ))
        .await?;
    let concept_groups = concept
        .item("groups")
        .and_then(Py::iterate)
        .map_err(Exc::crash)?;
    let plural_batch = concept
        .get("plural_batch")
        .map_err(Exc::crash)?
        .filter(|b| !matches!(b, Py::None));
    // every concept group is rebuilt before the first is kept: a broken one stops the run
    let mut concept_rows = Vec::new();
    if let Some(batch) = plural_batch {
        // C-MERGE-BATCH1, as `card.py`: the batch row first (one press for every plural-only
        // bundle), then three of the other bundles; a plural-only bundle is never a row of its own
        concept_rows.extend(plural_batch_row(batch, &held)?);
        let mut rest = Vec::new();
        for group in &concept_groups {
            if group
                .get("plural_only")
                .map_err(Exc::crash)?
                .is_some_and(Py::truthy)
            {
                continue;
            }
            let subject = group.item("subject").map_err(Exc::crash)?;
            if !held.contains(&format!("concept:{}", subject.text())) {
                rest.push(repair_of(
                    &without_key(group, "plural_only"),
                    None,
                    RepairKind::Concept,
                )?);
            }
        }
        rest.truncate(CONCEPT_LIST_LIMIT);
        concept_rows.extend(rest);
    } else {
        // an engine from before the batch button: one bundle, as it was
        for group in &concept_groups {
            let subject = group.item("subject").map_err(Exc::crash)?;
            if !held.contains(&format!("concept:{}", subject.text())) {
                concept_rows.push(repair_of(group, None, RepairKind::Concept)?);
            }
        }
        concept_rows.truncate(1);
    }
    let mut repairs: Vec<Repair> = Vec::new();
    for group in split
        .item("groups")
        .and_then(Py::iterate)
        .map_err(Exc::crash)?
    {
        if repairs.len() >= REPAIRS_LIMIT - concept_rows.len().min(1) {
            break;
        }
        let subject = group.item("subject").map_err(Exc::crash)?;
        subject.hashable().map_err(Exc::crash)?;
        // the group's name is its most-used spelling, which moves: a hold or comment matches by fold
        if subject
            .as_str()
            .is_some_and(|s| held.contains(s) || held_folded.contains(&group_key(s)))
        {
            continue;
        }
        let variants = group.item("variants").map_err(Exc::crash)?;
        let key = sorted_spellings(variants)
            .map_err(Exc::crash)?
            .zip(subject.as_str());
        let judgment = key.and_then(|(sorted, subject)| judged.get(&(subject.to_owned(), sorted)));
        let Some((_, judgment)) = judgment else {
            continue;
        };
        if judgment.verdict == "generic" {
            continue;
        }
        repairs.push(repair_of(&group, Some(judgment), RepairKind::Subject)?);
    }
    repairs.extend(concept_rows);
    Ok(Lane {
        repairs,
        total_groups: count(&split, "total_groups")? + count(&concept, "total_groups")?,
        merged_yesterday: merged_yesterday(door).await?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(pairs: &[(&str, Py)]) -> Py {
        Py::Dict(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        )
    }

    fn group() -> Py {
        dict(&[
            ("subject", Py::str("handoff")),
            (
                "variants",
                Py::List(vec![Py::str("handoff"), Py::str("handoffs")]),
            ),
            ("rows", Py::Int(9)),
            ("notes", Py::str("7")),
            ("canonical", Py::str("handoff")),
        ])
    }

    #[test]
    fn a_concept_group_reads_its_counts_leniently_and_ignores_the_keys_it_does_not_know() {
        let read = repair_of(&group(), None, RepairKind::Concept)
            .map(|r| (r.rows, r.notes, r.kind))
            .ok();
        assert_eq!(read, Some((9, 7, RepairKind::Concept)));
    }

    #[test]
    fn a_group_missing_a_count_is_refused_with_the_whole_row_in_the_message() {
        let Py::Dict(mut pairs) = group() else { return };
        pairs.retain(|(k, _)| k != "rows");
        let text = match repair_of(&Py::Dict(pairs), None, RepairKind::Concept) {
            Err(Stop::Refused(text)) => text,
            _ => String::new(),
        };
        assert!(text.starts_with("1 validation error for Repair\nrows\n  Field required"));
    }

    #[test]
    fn spellings_are_keyed_sorted_and_a_mixed_list_cannot_be() {
        let text = Py::List(vec![Py::str("b"), Py::str("a")]);
        assert_eq!(
            sorted_spellings(&text).ok().flatten(),
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
        let mixed = Py::List(vec![Py::Int(1), Py::str("a")]);
        assert!(sorted_spellings(&mixed).is_err());
        let numbers = Py::List(vec![Py::Int(2), Py::Int(1)]);
        assert_eq!(sorted_spellings(&numbers).ok().flatten(), None);
    }
}
