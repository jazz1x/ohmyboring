//! `weekly/trend.py` — what a week of daily briefs can honestly say: persistence and trend,
//! never closure. No I/O: the caller supplies the parsed days.

use crate::briefing::parse::BriefDocument;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};

const PERSISTENT_LABELS: [&str; 2] = ["Blocked", "Stalled"];
const MIN_PERSIST_DAYS: usize = 3;
const MAX_SCOREBOARD: usize = 8;

#[derive(Debug, Clone, Default)]
pub struct ProjectWeek {
    pub name: String,
    pub days: BTreeSet<String>,
    label_days: HashMap<String, BTreeSet<String>>,
    pub latest_line: String,
}

impl ProjectWeek {
    /// (label, days) for the states held on enough days, worst first.
    fn persistent_labels(&self) -> Vec<(&'static str, usize)> {
        let mut held: Vec<(&'static str, usize)> = PERSISTENT_LABELS
            .iter()
            .map(|l| (*l, self.label_days.get(*l).map_or(0, BTreeSet::len)))
            .filter(|(_, n)| *n >= MIN_PERSIST_DAYS)
            .collect();
        held.sort_by_key(|(l, n)| (Reverse(*n), PERSISTENT_LABELS.iter().position(|p| p == l)));
        held
    }
}

/// Fold the days (chronological) into per-project weeks, in first-seen order. The last day's
/// document supplies the line each persistent project is quoted by.
#[must_use]
pub fn collect_week(days: &[(String, BriefDocument)]) -> Vec<ProjectWeek> {
    let mut projects: Vec<ProjectWeek> = Vec::new();
    for (date, doc) in days {
        for project in &doc.projects {
            let name = crate::hook::pyfmt::strip(&project.name);
            if name.is_empty() {
                continue;
            }
            let at = projects
                .iter()
                .position(|w| w.name == name)
                .unwrap_or_else(|| {
                    projects.push(ProjectWeek {
                        name: name.to_owned(),
                        ..ProjectWeek::default()
                    });
                    projects.len() - 1
                });
            projects[at].days.insert(date.clone());
            for item in &project.items {
                if !item.label.is_empty() {
                    projects[at]
                        .label_days
                        .entry(item.label.clone())
                        .or_default()
                        .insert(date.clone());
                }
            }
        }
    }
    if let Some((_, last)) = days.last() {
        for project in &last.projects {
            let Some(week) = projects
                .iter_mut()
                .find(|w| w.name == crate::hook::pyfmt::strip(&project.name))
            else {
                continue;
            };
            for label in PERSISTENT_LABELS {
                if let Some(pick) = project.items.iter().find(|i| i.label == label) {
                    week.latest_line.clone_from(&pick.text);
                    break;
                }
            }
        }
    }
    projects
}

/// Projects that held a blocked or stalled state across the window, worst first.
#[must_use]
pub fn needs_intervention(projects: &[ProjectWeek]) -> Vec<(&ProjectWeek, &'static str, usize)> {
    let mut out: Vec<(&ProjectWeek, &'static str, usize)> = projects
        .iter()
        .filter_map(|w| w.persistent_labels().first().map(|(l, n)| (w, *l, *n)))
        .collect();
    out.sort_by(|a, b| {
        let key = |row: &(&ProjectWeek, &str, usize)| {
            (
                Reverse(row.2),
                PERSISTENT_LABELS.iter().position(|p| *p == row.1),
                row.0.name.clone(),
            )
        };
        key(a).cmp(&key(b))
    });
    out
}

/// Projects by how much of the week they occupied, the widest first.
#[must_use]
pub fn scoreboard(projects: &[ProjectWeek]) -> Vec<&ProjectWeek> {
    let mut ranked: Vec<&ProjectWeek> = projects.iter().collect();
    ranked.sort_by(|a, b| (Reverse(a.days.len()), &a.name).cmp(&(Reverse(b.days.len()), &b.name)));
    ranked.truncate(MAX_SCOREBOARD);
    ranked
}

fn label_counts(doc: &BriefDocument) -> Vec<(String, usize)> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for item in doc.projects.iter().flat_map(|p| &p.items) {
        if item.label.is_empty() {
            continue;
        }
        match counts.iter_mut().find(|(l, _)| *l == item.label) {
            Some(slot) => slot.1 += 1,
            None => counts.push((item.label.clone(), 1)),
        }
    }
    counts
}

/// (label, first-day count, last-day count): two observations, not a rate. Only the endpoints —
/// a sum would count the same finished work once per day it was re-synthesised.
#[must_use]
pub fn label_trend(days: &[(String, BriefDocument)]) -> Vec<(String, usize, usize)> {
    let (Some((_, first)), Some((_, last))) = (days.first(), days.last()) else {
        return Vec::new();
    };
    let (first, last) = (label_counts(first), label_counts(last));
    let count = |side: &[(String, usize)], label: &str| {
        side.iter().find(|(l, _)| l == label).map_or(0, |(_, n)| *n)
    };
    // `Counter | Counter` lists the first side's labels, then the last side's new ones.
    let labels = first.iter().map(|(l, _)| l).chain(
        last.iter()
            .map(|(l, _)| l)
            .filter(|l| !first.iter().any(|(f, _)| f == *l)),
    );
    labels
        .map(|l| (l.clone(), count(&first, l), count(&last, l)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::briefing::parse::parse_brief;

    fn day(date: &str, answer: &str) -> (String, BriefDocument) {
        (date.to_owned(), parse_brief(answer))
    }

    #[test]
    fn a_state_held_three_days_needs_intervention_and_two_do_not() {
        let days = vec![
            day("d1", "# a\n- Blocked: x1\n# b\n- Blocked: y1\n"),
            day("d2", "# a\n- Blocked: x2\n# b\n- Blocked: y2\n"),
            day("d3", "# a\n- Blocked: x3\n"),
        ];
        let weeks = collect_week(&days);
        let rows = needs_intervention(&weeks);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].0.name.as_str(), rows[0].1, rows[0].2),
            ("a", "Blocked", 3)
        );
        assert_eq!(rows[0].0.latest_line, "x3");
    }

    #[test]
    fn the_scoreboard_ranks_by_days_then_name() {
        let days = vec![
            day("d1", "# b\n- Next: 1\n# a\n- Next: 1\n"),
            day("d2", "# b\n- Next: 2\n"),
        ];
        let weeks = collect_week(&days);
        let names: Vec<&str> = scoreboard(&weeks).iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["b", "a"]);
    }

    #[test]
    fn the_trend_lists_first_day_labels_then_new_ones() {
        let days = vec![
            day("d1", "# a\n- Next: 1\n- Done: 1\n"),
            day("d2", "# a\n- Risk: 1\n- Done: 2\n- Done: 3\n"),
        ];
        assert_eq!(
            label_trend(&days),
            vec![
                ("Next".to_owned(), 1, 0),
                ("Done".to_owned(), 1, 2),
                ("Risks".to_owned(), 0, 1)
            ]
        );
    }
}
