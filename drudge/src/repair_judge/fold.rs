//! What the day's four `/events` reads fold into: which groups are judged already, what the owner
//! said about each, and which judged groups the owner spoke on afterwards.
//!
//! `card_repair_judge.py` (`judged_map` · `judged_times` · `reviews_by_subject` · `reopened_groups`
//! · `comments_by_subject` · `unclear_by_subject` · `pick`) and `card_press.owner_comments` ·
//! `owner_unclear`, line by line. A row of the wrong shape ends the run (never a skipped row: a
//! judgment that goes missing here costs a second model call, a comment that does, an owner's
//! word unread).

use super::{DAILY_JUDGE_CAP, Group, PROMPT_VERSION, Stop, VERDICTS, subject_of, variants_of};
use crate::hook::pyfmt::{py_repr_value, py_type_name, truthy};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

const OWNER: &str = "owner";
const REPAIR_LANE: &str = "repair";

/// `(subject, sorted variants)`: the identity of a group, for the judge and for the card.
pub(super) type Key = (String, Vec<String>);

/// One comment the owner left on a group, as a judgment reads it back.
#[derive(Debug, Clone)]
pub(super) struct OwnerComment {
    pub id: i64,
    pub at: String,
    pub text: String,
}

/// `entry.get("attributes") or {}`; `None` stands for the empty dict. What `.get` cannot be
/// called on ends the run, as the `AttributeError` does in Python.
fn attrs_of(entry: &Value) -> Result<Option<&Map<String, Value>>, Stop> {
    let no_get = |v: &Value| {
        Stop::Crashed(format!(
            "AttributeError: '{}' object has no attribute 'get'",
            py_type_name(v)
        ))
    };
    let Value::Object(entry) = entry else {
        return Err(no_get(entry));
    };
    match entry.get("attributes") {
        None => Ok(None),
        Some(v) if !truthy(v) => Ok(None),
        Some(Value::Object(attrs)) => Ok(Some(attrs)),
        Some(other) => Err(no_get(other)),
    }
}

fn repr_of(attrs: Option<&Map<String, Value>>) -> String {
    py_repr_value(&Value::Object(attrs.cloned().unwrap_or_default()))
}

/// `attrs.get("prompt_version") != REPAIR_JUDGE_PROMPT_VERSION`, with Python's `2.0 == 2`.
fn is_current_version(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Number(n)) if n.as_f64() == Some(f64::from(PROMPT_VERSION)))
}

/// `judged_map` and `judged_times` in one: each judged group with the time of its newest
/// judgment (the last of equal times wins, as in Python). Judgments asked under another prompt
/// version are not read.
pub(super) fn judged(entries: &[Value]) -> Result<BTreeMap<Key, String>, Stop> {
    let mut newest: BTreeMap<Key, String> = BTreeMap::new();
    for entry in entries {
        let attrs = attrs_of(entry)?;
        let get = |name: &str| attrs.and_then(|a| a.get(name));
        if !is_current_version(get("prompt_version")) {
            continue;
        }
        let well_formed = (|| {
            let subject = get("subject")?.as_str().filter(|s| !s.is_empty())?;
            let variants: Vec<&str> = get("variants")?
                .as_array()
                .filter(|a| !a.is_empty())?
                .iter()
                .map(Value::as_str)
                .collect::<Option<_>>()?;
            get("verdict")?.as_str().filter(|v| VERDICTS.contains(v))?;
            get("reason")?.as_str().filter(|s| !s.is_empty())?;
            let at = entry.get("observed_at")?.as_str()?;
            Some((subject, variants, at))
        })();
        let Some((subject, variants, at)) = well_formed else {
            return Err(Stop::Refused(format!(
                "malformed repair_judged row: {}",
                repr_of(attrs)
            )));
        };
        let mut sorted: Vec<String> = variants.into_iter().map(str::to_owned).collect();
        sorted.sort();
        let key = (subject.to_owned(), sorted);
        if newest.get(&key).is_none_or(|seen| at >= seen.as_str()) {
            newest.insert(key, at.to_owned());
        }
    }
    Ok(newest)
}

/// `repair_reviewed` rows by subject: the owner's holds and drops, in the order they came.
pub(super) fn reviews(
    entries: &[Value],
) -> Result<BTreeMap<String, Vec<Map<String, Value>>>, Stop> {
    let mut out: BTreeMap<String, Vec<Map<String, Value>>> = BTreeMap::new();
    for entry in entries {
        let attrs = attrs_of(entry)?;
        let subject = attrs
            .and_then(|a| a.get("subject"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(subject) = subject else {
            return Err(Stop::Refused(format!(
                "malformed repair_reviewed row: {}",
                py_repr_value(entry)
            )));
        };
        out.entry(subject.to_owned())
            .or_default()
            .push(attrs.cloned().unwrap_or_default());
    }
    Ok(out)
}

/// The rows `card_press.owner_comments` / `owner_unclear` look at: the owner's, on the repair
/// lane, about this subject.
fn owner_rows<'a>(
    entries: &'a [Value],
    subject: &'a str,
) -> impl Iterator<Item = (&'a Map<String, Value>, &'a Map<String, Value>)> {
    entries.iter().filter_map(move |entry| {
        let row = entry.as_object()?;
        let attrs = row.get("attributes")?.as_object()?;
        let is = |name: &str, want: &str| attrs.get(name).and_then(Value::as_str) == Some(want);
        (is("judge", OWNER) && is("lane", REPAIR_LANE) && is("subject", subject))
            .then_some((row, attrs))
    })
}

/// The owner's comments on `subject`, newest first. A matching row without its id, time or text
/// is a refusal.
fn owner_comments(entries: &[Value], subject: &str) -> Result<Vec<OwnerComment>, Stop> {
    let mut out = Vec::new();
    for (row, attrs) in owner_rows(entries, subject) {
        let id = row.get("id").and_then(Value::as_i64);
        let at = row.get("observed_at").and_then(Value::as_str);
        let text = attrs
            .get("text")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty());
        let (Some(id), Some(at), Some(text)) = (id, at, text) else {
            return Err(Stop::Refused(format!(
                "malformed card_comment row: {}",
                py_repr_value(&Value::Object(row.clone()))
            )));
        };
        out.push(OwnerComment {
            id,
            at: at.to_owned(),
            text: text.to_owned(),
        });
    }
    out.sort_by(|a, b| b.at.cmp(&a.at));
    Ok(out)
}

/// The subjects of today's groups, each once.
pub(super) fn subjects(groups: &[Group]) -> Result<BTreeSet<String>, Stop> {
    groups.iter().map(subject_of).collect()
}

pub(super) fn comments_by_subject(
    entries: &[Value],
    subjects: &BTreeSet<String>,
) -> Result<BTreeMap<String, Vec<OwnerComment>>, Stop> {
    subjects
        .iter()
        .map(|s| Ok((s.clone(), owner_comments(entries, s)?)))
        .collect()
}

/// Which of today's subjects the owner pressed 「모르겠음」 on.
pub(super) fn unclear_by_subject(
    entries: &[Value],
    subjects: &BTreeSet<String>,
) -> BTreeMap<String, bool> {
    subjects
        .iter()
        .map(|s| (s.clone(), owner_rows(entries, s).next().is_some()))
        .collect()
}

/// Judged groups the owner commented on after the judgment: judged again, so the comment is read
/// by a judgment newer than it.
pub(super) fn reopened(
    judged_at: &BTreeMap<Key, String>,
    comments: &BTreeMap<String, Vec<OwnerComment>>,
) -> BTreeSet<Key> {
    judged_at
        .iter()
        .filter(|((subject, _), at)| {
            comments
                .get(subject)
                .is_some_and(|list| list.iter().any(|c| c.at.as_str() > at.as_str()))
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// The day's queue: the door's order, groups already judged left out (reopened ones stay), at
/// most [`DAILY_JUDGE_CAP`] of them.
pub(super) fn pick<'a>(
    groups: &'a [Group],
    judged_at: &BTreeMap<Key, String>,
    reopened: &BTreeSet<Key>,
) -> Result<Vec<&'a Group>, Stop> {
    let mut out = Vec::new();
    for group in groups {
        if out.len() >= DAILY_JUDGE_CAP {
            break;
        }
        let mut variants = variants_of(group)?;
        variants.sort();
        let key = (subject_of(group)?, variants);
        if judged_at.contains_key(&key) && !reopened.contains(&key) {
            continue;
        }
        out.push(group);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(attrs: &Value, at: &str) -> Value {
        json!({"attributes": attrs, "observed_at": at})
    }

    fn attrs(subject: &str, variants: &[&str], version: i64) -> Value {
        json!({"subject": subject, "variants": variants, "verdict": "generic",
               "reason": "흔한 말", "prompt_version": version})
    }

    #[test]
    fn the_newest_judgment_of_a_group_names_its_time_and_other_versions_are_not_read() {
        let rows = [
            row(&attrs("a", &["b a", "a"], 2), "2026-10-01T00:00:00+00:00"),
            row(&attrs("a", &["a", "b a"], 2), "2026-10-03T00:00:00+00:00"),
            row(&attrs("a", &["a", "b a"], 1), "2026-10-09T00:00:00+00:00"),
        ];
        let got = judged(&rows).unwrap_or_default();
        let key = ("a".to_owned(), vec!["a".to_owned(), "b a".to_owned()]);
        assert_eq!(
            got.get(&key).map(String::as_str),
            Some("2026-10-03T00:00:00+00:00")
        );
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn a_malformed_current_row_is_a_refusal_and_an_old_malformed_row_is_not_read() {
        let bad = json!({"subject": "a", "variants": ["x", "y"], "verdict": "dunno",
                         "reason": "r", "prompt_version": 2});
        let refused = judged(&[row(&bad, "t")]);
        assert!(
            matches!(&refused, Err(Stop::Refused(m)) if m.starts_with("malformed repair_judged row: "))
        );
        let old = json!({"verdict": "dunno", "prompt_version": 1});
        assert!(judged(&[row(&old, "t")]).is_ok());
    }

    #[test]
    fn a_comment_after_the_judgment_reopens_the_group_and_one_before_it_does_not() {
        let key: Key = ("a".to_owned(), vec!["a".to_owned(), "b a".to_owned()]);
        let judged_at = BTreeMap::from([(key.clone(), "t5".to_owned())]);
        let comment = |at: &str| OwnerComment {
            id: 1,
            at: at.to_owned(),
            text: "x".to_owned(),
        };
        let later = BTreeMap::from([("a".to_owned(), vec![comment("t6")])]);
        let earlier = BTreeMap::from([("a".to_owned(), vec![comment("t4")])]);
        assert!(reopened(&judged_at, &later).contains(&key));
        assert!(reopened(&judged_at, &earlier).is_empty());
    }

    #[test]
    fn the_queue_keeps_the_door_order_skips_judged_groups_and_stops_at_the_cap() {
        let groups: Vec<Group> = (0..25)
            .filter_map(|i| {
                json!({"subject": format!("s{i:02}"), "variants": [format!("v{i:02}"), format!("s{i:02}")]})
                    .as_object()
                    .cloned()
            })
            .collect();
        let judged_at = BTreeMap::from([(
            ("s00".to_owned(), vec!["s00".to_owned(), "v00".to_owned()]),
            "t".to_owned(),
        )]);
        let picked = pick(&groups, &judged_at, &BTreeSet::new()).unwrap_or_default();
        assert_eq!(picked.len(), DAILY_JUDGE_CAP);
        assert_eq!(
            picked.first().and_then(|g| g.get("subject")),
            Some(&json!("s01"))
        );
    }
}
