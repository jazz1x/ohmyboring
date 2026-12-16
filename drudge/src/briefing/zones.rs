//! `briefing/zones.py` — zones, the shortlist and the per-zone limits, shared by both renderers
//! so the text fallback and the blocks show the same items.

use super::parse::{BriefDocument, BriefItem, UNATTRIBUTED};
use super::text::{dedup_key, slack_inline};

pub const SECTION_ORDER: [&str; 8] = [
    "Blocked",
    "Next",
    "Stalled",
    "Risks",
    "Decisions",
    "Facts",
    "Done",
    "",
];
pub const ACTIONABLE: [&str; 3] = ["Blocked", "Next", "Stalled"];
const REFERENCE: [&str; 4] = ["Risks", "Decisions", "Facts", ""];
/// Index 0 is the action zone; the renderers tell it apart from the reference zone by that.
pub const ZONES: [(&str, &[&str]); 2] = [("행동", &ACTIONABLE), ("참고", &REFERENCE)];

const ITEM_LIMIT: usize = 5;
const DONE_ITEM_LIMIT: usize = 3;
const BUSY_ITEM_LIMIT: usize = 10;
const TOP_PICKS: usize = 3;
const SHORTLIST_MIN_ITEMS: usize = 6;

#[must_use]
pub fn emoji(label: &str) -> &'static str {
    match label {
        "Blocked" => "🚨",
        "Next" => "▶️",
        "Stalled" => "⏸️",
        "Risks" => "⚠️",
        "Decisions" => "💡",
        "Facts" => "📌",
        "Done" => "✅",
        _ => "•",
    }
}

#[must_use]
pub fn title(label: &str) -> Option<&'static str> {
    Some(match label {
        "Blocked" => "막힘",
        "Next" => "다음 행동",
        "Stalled" => "정체 중",
        "Risks" => "리스크",
        "Decisions" => "결정",
        "Facts" => "사실",
        "Done" => "완료",
        "" => "기타",
        _ => return None,
    })
}

type Entry = (String, String, BriefItem);

/// Items per label in [`SECTION_ORDER`] order; a repeated text keeps its first slot.
pub struct ItemsByLabel(Vec<Vec<(String, BriefItem)>>);

impl ItemsByLabel {
    #[must_use]
    pub fn get(&self, label: &str) -> &[(String, BriefItem)] {
        SECTION_ORDER
            .iter()
            .position(|l| *l == label)
            .map_or(&[], |i| self.0[i].as_slice())
    }

    #[must_use]
    pub fn any(&self) -> bool {
        self.0.iter().any(|v| !v.is_empty())
    }

    #[must_use]
    pub fn from_doc(doc: &BriefDocument) -> Self {
        let mut by: Vec<Vec<(String, BriefItem)>> = vec![Vec::new(); SECTION_ORDER.len()];
        // `seen` carries the merged project names of a repeated text, as the Python dict does;
        // the entry already placed in `by` keeps the name it had.
        let mut seen: Vec<(String, String)> = Vec::new();
        for project in &doc.projects {
            for item in &project.items {
                let at = SECTION_ORDER
                    .iter()
                    .position(|l| *l == item.label)
                    .unwrap_or(SECTION_ORDER.len() - 1);
                let key = dedup_key(&item.text);
                if let Some(slot) = seen.iter_mut().find(|(k, _)| *k == key) {
                    if !slot.1.split(" / ").any(|p| p == project.name) {
                        slot.1 = format!("{} / {}", slot.1, project.name);
                    }
                    continue;
                }
                seen.push((key, project.name.clone()));
                by[at].push((project.name.clone(), item.clone()));
            }
        }
        Self(by)
    }
}

fn group_limit(label: &str, total: usize) -> usize {
    if label == "Blocked" {
        total
    } else if label == "Done" {
        DONE_ITEM_LIMIT
    } else {
        ITEM_LIMIT
    }
}

/// `zone_limit` of a zone: the action zone takes the plan, the others the sum of their groups.
#[must_use]
pub fn zone_limit(
    zone: usize,
    labels: &[&str],
    items: &ItemsByLabel,
    action_limit: usize,
) -> usize {
    if zone == 0 {
        action_limit
    } else {
        labels
            .iter()
            .map(|l| group_limit(l, items.get(l).len()))
            .sum()
    }
}

#[must_use]
pub fn zone_entries(items: &ItemsByLabel, labels: &[&str]) -> Vec<Entry> {
    labels
        .iter()
        .flat_map(|l| {
            items
                .get(l)
                .iter()
                .map(move |(p, i)| ((*l).to_owned(), p.clone(), i.clone()))
        })
        .collect()
}

/// How many action items to show, and whether the reference zone yields to make room.
#[must_use]
pub fn zone_plan(items: &ItemsByLabel) -> (usize, bool) {
    let action = zone_entries(items, &ACTIONABLE).len();
    let plain: usize = ACTIONABLE
        .iter()
        .map(|l| group_limit(l, items.get(l).len()))
        .sum();
    if action <= plain {
        return (plain, false);
    }
    let busy = ACTIONABLE
        .iter()
        .map(|l| {
            if *l == "Blocked" {
                items.get(l).len()
            } else {
                BUSY_ITEM_LIMIT
            }
        })
        .sum();
    (busy, true)
}

#[must_use]
pub fn top_picks(items: &ItemsByLabel) -> Vec<Entry> {
    let mut picks = Vec::new();
    for label in ACTIONABLE {
        for (project, item) in items.get(label) {
            picks.push((label.to_owned(), project.clone(), item.clone()));
            if picks.len() >= TOP_PICKS {
                return picks;
            }
        }
    }
    picks
}

#[must_use]
pub fn shortlist_earns_its_place(items: &ItemsByLabel) -> bool {
    ACTIONABLE.iter().map(|l| items.get(l).len()).sum::<usize>() >= SHORTLIST_MIN_ITEMS
}

#[must_use]
pub fn pick_line(number: usize, label: &str, project: &str, item: &BriefItem) -> String {
    let mut head = format!("{number}. {}", emoji(label));
    if !project.is_empty() && project != UNATTRIBUTED {
        head = format!("{head} {} —", slack_inline(project));
    }
    format!("{head} {}", slack_inline(&item.text))
}

#[must_use]
pub fn zone_followup(zone_title: &str, entries: &[Entry]) -> String {
    let template = match zone_title {
        "행동" => ("`recall(\"…\", \"", "\")` · `next_actions(\"", "\")`"),
        "참고" => ("`claims(\"", "\")` · `decisions(\"", "\")`"),
        _ => return String::new(),
    };
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for (_, project, _) in entries {
        if project.is_empty() || project == UNATTRIBUTED {
            continue;
        }
        match counts.iter_mut().find(|(n, _)| n == project) {
            Some(slot) => slot.1 += 1,
            None => counts.push((project, 1)),
        }
    }
    let Some((busiest, _)) = counts.iter().max_by(|a, b| (a.1, a.0).cmp(&(b.1, b.0))) else {
        return String::new();
    };
    let p = slack_inline(busiest);
    format!("{}{p}{}{p}{}", template.0, template.1, template.2)
}

#[must_use]
pub fn render_zone_lines(entries: &[Entry], limit: usize) -> Vec<String> {
    const SUB: &str = "   ◦";
    let mut grouped: Vec<(&str, Vec<(&str, &BriefItem)>)> = Vec::new();
    for (label, project, item) in entries {
        match grouped.iter_mut().find(|(p, _)| p == project) {
            Some(slot) => slot.1.push((label, item)),
            None => grouped.push((project, vec![(label, item)])),
        }
    }
    let mut lines = Vec::new();
    let mut shown = 0usize;
    for (project, rows) in &grouped {
        if shown >= limit {
            break;
        }
        let take = &rows[..rows.len().min(limit - shown)];
        shown += take.len();
        if *project == UNATTRIBUTED {
            lines.extend(
                take.iter()
                    .map(|(l, i)| format!("{} {}", emoji(l), slack_inline(&i.text))),
            );
            continue;
        }
        let name = slack_inline(project);
        if let [(label, item)] = take {
            lines.push(format!(
                "{} {name} — {}",
                emoji(label),
                slack_inline(&item.text)
            ));
        } else {
            lines.push(format!("• {name}"));
            lines.extend(
                take.iter()
                    .map(|(l, i)| format!("{SUB} {} {}", emoji(l), slack_inline(&i.text))),
            );
        }
    }
    let omitted = entries.len() - shown;
    if omitted > 0 {
        lines.push(format!("• _외 {omitted}개 항목_"));
    }
    lines
}

/// The reference zone as one line, for the mornings it has to stand aside.
#[must_use]
pub fn reference_counts(entries: &[Entry]) -> String {
    let mut tally: Vec<(&str, usize)> = Vec::new();
    for (label, _, _) in entries {
        match tally.iter_mut().find(|(l, _)| l == label) {
            Some(slot) => slot.1 += 1,
            None => tally.push((label, 1)),
        }
    }
    tally
        .iter()
        .map(|(l, n)| format!("{} {} {n}", emoji(l), title(l).unwrap_or("기타")))
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::briefing::parse::parse_brief;

    #[test]
    fn a_repeated_text_keeps_its_first_slot() {
        let doc = parse_brief("# a\n- Next: same text\n# b\n- Next: Same  Text\n- Done: x\n");
        let items = ItemsByLabel::from_doc(&doc);
        assert_eq!(items.get("Next").len(), 1);
        assert_eq!(items.get("Next")[0].0, "a");
        assert_eq!(items.get("Done").len(), 1);
    }

    #[test]
    fn the_plan_widens_only_when_the_action_zone_overflows() {
        let lines: Vec<String> = (0..12).map(|n| format!("- Next: n{n}")).collect();
        let doc = parse_brief(&format!("# p\n{}\n", lines.join("\n")));
        let items = ItemsByLabel::from_doc(&doc);
        assert_eq!(zone_plan(&items), (20, true));
        assert_eq!(
            zone_plan(&ItemsByLabel::from_doc(&parse_brief("# p\n- Next: a\n"))),
            (5 + 5, false)
        );
    }
}
