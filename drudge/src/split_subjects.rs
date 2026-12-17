//! `/repairs/split-subjects` — claim subjects that differ only in spelling, grouped by `ingest::group_key`.
//! Same wire as the Python door (`agents/door/door.py` `_repairs_split_subjects_*`): rows in, structs
//! out, struct field order is the JSON key order.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::approved::py_int;
use crate::claim_source::{all_params, is_py_space, last_param_opt};
use crate::ingest::group_key;

/// Live claim rows, one `(subject, source_path)` per claim.
pub const SUBJECTS_SQL: &str = "select subject, source_path from claim where superseded_at is null";

pub const DEFAULT_LIMIT: usize = 3;
pub const LIMIT_ERROR: &str = "limit must be an integer 1..50";
pub const VARIANT_ERROR: &str = "variant must be given 1..10 times";
const MIN_LIMIT: i128 = 1;
const MAX_LIMIT: i128 = 50;
const MAX_VARIANTS: usize = 10;
pub const SAMPLE_LIMIT: i64 = 5;
pub const SAMPLE_VALUE_CHARS: i32 = 160;

/// `left(value, 160)` of the longest value, per predicate, most rows first.
pub const SAMPLES_SQL: &str = "select predicate, count(*), \
    (array_agg(left(value, $1::int) order by length(value) desc, value))[1] \
    from claim where subject = any($2) and superseded_at is null \
    group by predicate order by 2 desc, 1 limit $3::bigint";

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Group {
    pub subject: String,
    pub variants: Vec<String>,
    pub rows: i64,
    pub notes: usize,
    /// Rows (and the notes carrying them) whose spelling is NOT `subject` — what the merge changes.
    pub change_rows: i64,
    pub change_notes: usize,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Groups {
    pub groups: Vec<Group>,
    pub total_groups: usize,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Sample {
    pub predicate: String,
    pub rows: i64,
    pub value: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Samples {
    pub samples: Vec<Sample>,
}

/// The 202 body of `POST /repairs/split-subjects`. The door adds `remaining_variants` and `sync`.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Merged {
    pub subject: String,
    pub deleted_rows: u64,
    pub reread_notes: u64,
    pub owner_held: Vec<String>,
}

/// The 202 body once this process settles the merge itself: what the Python door answered, with
/// `remaining_variants` null (the recount comes after the reread) and `sync` started.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Settled {
    pub subject: String,
    pub deleted_rows: u64,
    pub reread_notes: u64,
    pub remaining_variants: Option<u64>,
    pub owner_held: Vec<String>,
    pub sync: &'static str,
}

impl Settled {
    #[must_use]
    pub fn of(merged: &Merged) -> Self {
        Self {
            subject: merged.subject.clone(),
            deleted_rows: merged.deleted_rows,
            reread_notes: merged.reread_notes,
            remaining_variants: None,
            owner_held: merged.owner_held.clone(),
            sync: "started",
        }
    }
}

pub const DELETE_SQL: &str =
    "delete from claim where subject = any($1) and source_path = any($2) and superseded_at is null";
pub const BLANK_SHA_SQL: &str = "update document set sha = '' where source_path = any($1)";
/// The merge's decision, kept: the group's key → the spelling it was merged into. Ingest reads it
/// so a reread of any note of the group writes that spelling, not its own folded one.
pub const ALIAS_UPSERT_SQL: &str = "insert into claim_subject_alias (group_key, representative) values ($1, $2) \
    on conflict (group_key) do update set representative = excluded.representative, merged_at = now()";
pub const ALIAS_SELECT_SQL: &str =
    "select group_key, representative from claim_subject_alias where group_key = any($1)";

/// The `subject` of a POST body as Python's `body.get("subject")` truthiness reads it: anything
/// falsy (or a body that is no object) is missing; a truthy non-string names no group.
#[derive(Debug, PartialEq, Eq)]
pub enum Subject {
    Missing,
    Text(String),
    NotText,
}

pub fn parse_subject(body: &serde_json::Value) -> Subject {
    use serde_json::Value;
    match body.get("subject") {
        None | Some(Value::Null | Value::Bool(false)) => Subject::Missing,
        Some(Value::String(text)) if text.is_empty() => Subject::Missing,
        Some(Value::String(text)) => Subject::Text(text.clone()),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => Subject::Missing,
        Some(Value::Array(items)) if items.is_empty() => Subject::Missing,
        Some(Value::Object(fields)) if fields.is_empty() => Subject::Missing,
        Some(_) => Subject::NotText,
    }
}

/// The group a merge acts on: the spelling it merges INTO, every spelling it holds, and the notes
/// whose claims carry one of them (sorted).
#[derive(Debug, PartialEq, Eq)]
pub struct Found {
    pub representative: String,
    pub variants: Vec<String>,
    pub notes: Vec<String>,
}

/// The group `subject` names. `subject` is the group's representative spelling or its folded
/// ([`group_key`]) name: a button value posted before the representative moved still finds its
/// group. Any other spelling of the group names nothing (the door's 404).
pub fn find_group(rows: &[(String, String)], subject: &str) -> Option<Found> {
    let group = group_split_subjects(rows)
        .into_iter()
        .find(|g| g.subject == subject || group_key(&g.subject) == subject)?;
    let notes: BTreeSet<&str> = rows
        .iter()
        .filter(|(spelling, _)| group.variants.contains(spelling))
        .map(|(_, path)| path.as_str())
        .collect();
    Some(Found {
        representative: group.subject,
        variants: group.variants,
        notes: notes.into_iter().map(str::to_owned).collect(),
    })
}

/// What the `variant` query values turned out to be.
#[derive(Debug, PartialEq, Eq)]
pub enum Variants {
    Valid(Vec<String>),
    /// Not 1..=10 non-blank values: the 400.
    WrongCount,
    /// A value holds NUL: Postgres refuses it and the Python door answers a bare 500.
    Nul,
}

/// The spelling the group is merged into and named by: the raw spelling with the most rows. On a
/// tie the folded name ([`group_key`]) when it is itself one of the tied leaders; otherwise a
/// leader — those without a space first, then the smallest in code point order — so the name is
/// always a spelling some row really uses.
fn representative(folded: &str, spellings: &BTreeMap<&str, i64>) -> String {
    let top = spellings.values().copied().max().unwrap_or(0);
    let leaders: Vec<&str> = spellings
        .iter()
        .filter(|(_, rows)| **rows == top)
        .map(|(spelling, _)| *spelling)
        .collect();
    if leaders.contains(&folded) {
        return folded.to_owned();
    }
    // `spellings` iterates in code point order, so the first match is the smallest.
    let pick = leaders
        .iter()
        .find(|s| !s.contains(' '))
        .or(leaders.first())
        .copied()
        .unwrap_or(folded);
    pick.to_owned()
}

/// Buckets by [`group_key`] (`ingest::canon`, a dot counting like `-`); a bucket with 2+ distinct
/// raw spellings is a repair candidate, named by its most-used raw spelling (a tie: see
/// `representative`). Most rows first; a tie goes to the smaller key in code point order (Rust `str` order is
/// the UTF-8 byte order, which is code point order).
pub fn group_split_subjects(rows: &[(String, String)]) -> Vec<Group> {
    type Bucket<'a> = (BTreeMap<&'a str, i64>, BTreeSet<&'a str>);
    let mut buckets: BTreeMap<String, Bucket<'_>> = BTreeMap::new();
    for (subject, source_path) in rows {
        let (spellings, notes) = buckets.entry(group_key(subject)).or_default();
        *spellings.entry(subject).or_insert(0) += 1;
        notes.insert(source_path);
    }
    // `buckets` iterates in canon order, so the stable sort below keeps the canon tie-break.
    let mut groups: Vec<Group> = buckets
        .into_iter()
        .filter(|(_, (spellings, _))| spellings.len() >= 2)
        .map(|(folded, (spellings, notes))| {
            let subject = representative(&folded, &spellings);
            let own = spellings.get(subject.as_str()).copied().unwrap_or(0);
            let changing: BTreeSet<&str> = rows
                .iter()
                .filter(|(s, _)| group_key(s) == folded && *s != subject)
                .map(|(_, path)| path.as_str())
                .collect();
            let total: i64 = spellings.values().sum();
            Group {
                subject,
                rows: total,
                notes: notes.len(),
                change_rows: total - own,
                change_notes: changing.len(),
                variants: spellings.into_keys().map(str::to_owned).collect(),
            }
        })
        .collect();
    groups.sort_by_key(|g| std::cmp::Reverse(g.rows));
    groups
}

/// `limit` as the door reads it: absent means 3, otherwise Python `int()` then 1..=50.
pub fn parse_limit(raw_query: Option<&str>) -> Result<usize, &'static str> {
    let Some(raw) = last_param_opt(raw_query, "limit") else {
        return Ok(DEFAULT_LIMIT);
    };
    py_int(&raw)
        .filter(|n| (MIN_LIMIT..=MAX_LIMIT).contains(n))
        .and_then(|n| usize::try_from(n).ok())
        .ok_or(LIMIT_ERROR)
}

/// Every `variant` value, in order, minus the blank ones (`str.strip()` empty); the kept values go
/// to SQL as sent. Starlette `getlist("variant")`.
pub fn parse_variants(raw_query: Option<&str>) -> Variants {
    let kept: Vec<String> = all_params(raw_query, "variant")
        .into_iter()
        .filter(|v| !v.trim_matches(is_py_space).is_empty())
        .collect();
    if !(1..=MAX_VARIANTS).contains(&kept.len()) {
        return Variants::WrongCount;
    }
    if kept.iter().any(|v| v.contains('\0')) {
        return Variants::Nul;
    }
    Variants::Valid(kept)
}

pub fn page(groups: Vec<Group>, limit: usize) -> Groups {
    let total_groups = groups.len();
    Groups {
        groups: groups.into_iter().take(limit).collect(),
        total_groups,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(subject: &str, path: &str) -> (String, String) {
        (subject.to_owned(), path.to_owned())
    }

    // d06f3bf on the door: rows descending, then canon code point order — 'mid' < 'zeta' < 'éclair'.
    #[test]
    fn tied_groups_order_by_canon_code_point() {
        let rows = vec![
            row("éclair", "a"),
            row("Éclair", "b"),
            row("zeta", "c"),
            row("Zeta", "d"),
            row("mid", "e"),
            row("Mid", "f"),
            row("big", "g"),
            row("Big", "h"),
            row("BIG", "i"),
        ];
        let order: Vec<String> = group_split_subjects(&rows)
            .into_iter()
            .map(|g| g.subject)
            .collect();
        assert_eq!(order, ["big", "mid", "zeta", "éclair"]);
    }

    // C-CARD-POLISH1 W7: the group is named by the spelling most rows use, not by the folded name.
    #[test]
    fn a_group_is_named_by_its_most_used_spelling() {
        let rows = vec![
            row("Claude_MD", "a"),
            row("Claude_MD", "b"),
            row("Claude_MD", "c"),
            row("claude md", "d"),
        ];
        let groups = group_split_subjects(&rows);
        assert_eq!(groups[0].subject, "Claude_MD");
        assert_eq!(groups[0].variants, ["Claude_MD", "claude md"]);
    }

    #[test]
    fn a_tie_keeps_the_folded_name_when_it_is_one_of_the_leaders() {
        let rows = vec![
            row("claude-md", "a"),
            row("claude md", "b"),
            row("Claude_MD", "c"),
        ];
        assert_eq!(group_split_subjects(&rows)[0].subject, "claude-md");
    }

    // The folded name is no spelling any row writes: never name the group by it.
    #[test]
    fn a_tie_never_names_a_spelling_nobody_writes() {
        let rows = vec![row("Claude_MD", "a"), row("claude md", "b")];
        assert_eq!(
            group_split_subjects(&rows)[0].subject,
            "Claude_MD",
            "no space first"
        );
        let rows = vec![
            row("sonnet 4.5", "a"),
            row("sonnet.4.5", "b"),
            row("sonnet_4_5", "c"),
        ];
        assert_eq!(
            group_split_subjects(&rows)[0].subject,
            "sonnet.4.5",
            "smallest without a space"
        );
        let rows = vec![row("x y", "a"), row("x  y", "b")];
        assert_eq!(
            group_split_subjects(&rows)[0].subject,
            "x  y",
            "all spaced: smallest"
        );
    }

    #[test]
    fn the_changing_counts_leave_out_what_is_already_the_representative() {
        let rows = vec![
            row("claude.md", "n1"),
            row("claude.md", "n2"),
            row("claude.md", "n3"),
            row("claude-md", "n3"),
            row("claude md", "n4"),
            row("claude md", "n4"),
        ];
        let groups = group_split_subjects(&rows);
        assert_eq!(groups[0].subject, "claude.md");
        assert_eq!((groups[0].rows, groups[0].notes), (6, 4));
        assert_eq!((groups[0].change_rows, groups[0].change_notes), (3, 2));
    }

    // A hold or a button written under the folded name still finds a group named by another spelling.
    #[test]
    fn the_folded_name_still_finds_a_group_it_does_not_name() {
        let rows = vec![row("Claude_MD", "a"), row("claude md", "b")];
        let found = find_group(&rows, "claude-md");
        assert_eq!(
            found.as_ref().map(|f| f.representative.as_str()),
            Some("Claude_MD")
        );
        assert_eq!(find_group(&rows, "Claude_MD"), found);
    }

    #[test]
    fn a_group_is_found_by_its_representative_or_its_folded_name() {
        let rows = vec![
            row("Claude_MD", "a"),
            row("Claude_MD", "b"),
            row("claude md", "c"),
        ];
        let by_representative = find_group(&rows, "Claude_MD");
        assert_eq!(by_representative, find_group(&rows, "claude-md"));
        assert_eq!(
            by_representative.map(|found| found.notes),
            Some(vec!["a".to_owned(), "b".to_owned(), "c".to_owned()])
        );
        assert!(find_group(&rows, "other").is_none());
    }

    // The owner's 12-17 decision: a dot counts like `-`, `_` and a space, and the group is merged
    // INTO its most-used spelling.
    #[test]
    fn dotted_dashed_and_spaced_spellings_are_one_group_named_by_the_most_used() {
        let mut rows: Vec<(String, String)> =
            (0..3).map(|i| row("claude.md", &format!("n{i}"))).collect();
        rows.extend((0..2).map(|i| row("claude md", &format!("m{i}"))));
        rows.push(row("claude-md", "k"));
        let groups = group_split_subjects(&rows);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].subject, "claude.md");
        assert_eq!(groups[0].variants, ["claude md", "claude-md", "claude.md"]);
        assert_eq!(groups[0].rows, 6);
        let found = find_group(&rows, "claude.md");
        assert_eq!(
            found
                .as_ref()
                .map(|f| (f.representative.as_str(), f.notes.len())),
            Some(("claude.md", 6))
        );
        assert_eq!(find_group(&rows, "claude-md"), found);
    }

    #[test]
    fn a_tie_with_a_dotted_spelling_is_named_by_the_dotted_one() {
        let rows = vec![row("claude.md", "a"), row("claude md", "b")];
        assert_eq!(group_split_subjects(&rows)[0].subject, "claude.md");
    }

    #[test]
    fn a_dotted_subject_alone_is_not_a_group() {
        let rows = vec![row("claude.md", "a"), row("claude.md", "b")];
        assert_eq!(group_split_subjects(&rows).len(), 0);
    }

    // Python int() on the limit edge inputs, measured on the door (fixture split_subjects_python.json).
    #[test]
    fn limit_reads_like_python_int() {
        let ok = |q| parse_limit(Some(q));
        assert_eq!(parse_limit(None), Ok(3));
        assert_eq!(ok("limit=%203%20"), Ok(3));
        assert_eq!(ok("limit=%2B3"), Ok(3));
        assert_eq!(ok("limit=+3"), Ok(3));
        assert_eq!(ok("limit=%D9%A3"), Ok(3));
        assert_eq!(ok("limit=1_0"), Ok(10));
        assert_eq!(ok("limit=1&limit=2"), Ok(2));
        for bad in [
            "limit=0",
            "limit=51",
            "limit=",
            "limit=2.0",
            "limit=-1",
            "limit=abc",
        ] {
            assert_eq!(ok(bad), Err(LIMIT_ERROR), "{bad}");
        }
    }

    #[test]
    fn variants_keep_repeats_and_the_raw_text_but_drop_blanks() {
        assert_eq!(
            parse_variants(Some("variant=%20&variant=%20a&variant=a")),
            Variants::Valid(vec![" a".to_owned(), "a".to_owned()])
        );
        assert_eq!(parse_variants(Some("variant")), Variants::WrongCount);
        assert_eq!(parse_variants(Some("variant=a%00b")), Variants::Nul);
        let eleven = (0..11)
            .map(|i| format!("variant=v{i}"))
            .collect::<Vec<_>>()
            .join("&");
        assert_eq!(parse_variants(Some(&eleven)), Variants::WrongCount);
    }
}
