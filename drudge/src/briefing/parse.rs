//! `briefing/parse.py` — an engine answer into projects and labelled items.

use super::text::slack_inline;
use crate::hook::pyfmt::{splitlines, strip};
use regex::Regex;
use std::sync::LazyLock;

const EMPTY_VALUES: &[&str] = &[
    "",
    "-",
    "—",
    "~",
    "...",
    "…",
    "없음",
    "없습니다",
    "해당 없음",
    "해당없음",
    "none",
    "None",
    "N/A",
    "n/a",
    "na",
    "null",
    "nil",
    "tbd",
    "to be determined",
    "to be decided",
    "to be continued",
    "추후 진행 예정",
    "추후 예정",
    "추후 결정",
    "추후 협의",
    "추후",
    "later",
    "pending",
    "보류",
    "待定",
    "待ち",
];

const TEMPLATE_BLACKLIST: &[&str] = &[
    "다음 지시 기다림",
    "다음 지시를 기다림",
    "다음 지시를 기다리는 중",
    "추후 지시 기다림",
    "추후 지시를 기다림",
    "지시 기다림",
    "지시를 기다림",
    "waiting for instructions",
    "awaiting instructions",
    "wait for next instruction",
    "waiting for next steps",
    "to be continued",
];

pub const LABEL_ALIASES: &[(&str, &str)] = &[
    ("Done", "Done"),
    ("완료", "Done"),
    ("Next", "Next"),
    ("다음", "Next"),
    ("Blocked", "Blocked"),
    ("막힘", "Blocked"),
    ("Decisions", "Decisions"),
    ("Decision", "Decisions"),
    ("결정", "Decisions"),
    ("Risks", "Risks"),
    ("Risk", "Risks"),
    ("리스크", "Risks"),
    ("Facts", "Facts"),
    ("Fact", "Facts"),
    ("사실", "Facts"),
    ("Stalled", "Stalled"),
    ("Stall", "Stalled"),
    ("정체", "Stalled"),
    ("Block", "Blocked"),
    ("Blocker", "Blocked"),
];

const PROJECT_HEADING_MAX: usize = 28;

/// Group name for items whose heading was not a project the reader could look up.
pub const UNATTRIBUTED: &str = "Brief";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefItem {
    pub label: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefProject {
    pub name: String,
    pub items: Vec<BriefItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BriefDocument {
    pub projects: Vec<BriefProject>,
}

/// `\s` the way Python's `re` reads it: the four separator controls U+001C..U+001F count.
static NOT_A_PROJECT: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"^[\s\x{1c}-\x{1f}]*\d+[.)][\s\x{1c}-\x{1f}]|[*_]{2}|^[\s\x{1c}-\x{1f}]*[*_]\w|[.!?。][\s\x{1c}-\x{1f}]*$|\(",
    )
});

fn labels() -> impl Iterator<Item = (&'static str, &'static str)> {
    LABEL_ALIASES.iter().copied()
}

fn is_label(text: &str) -> bool {
    labels().any(|(k, _)| k == text)
}

#[must_use]
pub fn canonical_label(label: &str) -> &str {
    labels()
        .find(|(k, _)| *k == label)
        .map_or(label, |(_, canonical)| canonical)
}

fn is_empty_value(text: &str) -> bool {
    EMPTY_VALUES.contains(&text)
}

/// A heading is a project only if it is name-shaped; the engine cannot be asked here.
fn is_project_heading(heading: &str) -> bool {
    let text = strip(heading);
    if text.is_empty() {
        return false;
    }
    let lowered = text.to_lowercase();
    if labels().any(|(k, _)| k.to_lowercase() == lowered) {
        return false;
    }
    if NOT_A_PROJECT.as_ref().is_ok_and(|re| re.is_match(text)) {
        return false;
    }
    text.chars().count() <= PROJECT_HEADING_MAX
}

fn plain_label(line: &str) -> String {
    let stripped = strip(line).trim_matches('*');
    strip(stripped).trim_end_matches([':', '：']).to_owned()
}

fn strip_bullet(line: &str) -> Option<String> {
    for lead in ["- ", "* ", "• "] {
        if line.starts_with(lead) {
            return Some(strip(&line.chars().skip(2).collect::<String>()).to_owned());
        }
    }
    let (head, tail) = line.split_once(". ")?;
    (!head.is_empty() && head.chars().all(|c| c.is_ascii_digit())).then(|| strip(tail).to_owned())
}

fn is_template_noise(text: &str) -> bool {
    let lowered = text.to_lowercase();
    let trimmed = lowered.trim_matches([' ', '.', '·']);
    TEMPLATE_BLACKLIST
        .iter()
        .any(|noise| trimmed.contains(&noise.to_lowercase()))
}

fn vacuous(text: &str) -> bool {
    is_empty_value(text) || is_template_noise(text)
}

#[must_use]
pub fn parse_item(text: &str, pending_label: &str) -> Option<BriefItem> {
    let normalized = slack_inline(text);
    for (label, _) in labels() {
        for sep in [":", "：", " - ", " — "] {
            let prefix = format!("{label}{sep}");
            if let Some(rest) = normalized.strip_prefix(&prefix) {
                let rest = strip(rest);
                if vacuous(rest) {
                    return None;
                }
                return Some(BriefItem {
                    label: canonical_label(label).to_owned(),
                    text: rest.to_owned(),
                });
            }
        }
    }
    if vacuous(&normalized) {
        return None;
    }
    Some(BriefItem {
        label: pending_label.to_owned(),
        text: normalized,
    })
}

#[must_use]
pub fn parse_brief(answer: &str) -> BriefDocument {
    let mut projects: Vec<BriefProject> = Vec::new();
    let mut current: Option<usize> = None;
    let mut previous_heading = String::new();
    let mut pending_label = String::new();

    for raw in splitlines(answer) {
        let stripped = strip(raw);
        if stripped.is_empty() {
            continue;
        }
        if stripped.starts_with('#') {
            let heading = strip(stripped.trim_start_matches('#'));
            let plain_heading = plain_label(heading);
            if is_label(&plain_heading) {
                canonical_label(&plain_heading).clone_into(&mut pending_label);
            } else if is_project_heading(heading) {
                if heading != previous_heading {
                    projects.push(BriefProject {
                        name: heading.to_owned(),
                        items: Vec::new(),
                    });
                    current = Some(projects.len() - 1);
                    heading.clone_into(&mut previous_heading);
                }
                pending_label.clear();
            } else {
                current = None;
                previous_heading.clear();
                pending_label.clear();
            }
            continue;
        }

        let plain = plain_label(stripped);
        if is_label(&plain) {
            canonical_label(&plain).clone_into(&mut pending_label);
            continue;
        }

        let bullet = strip_bullet(stripped);
        let item = parse_item(bullet.as_deref().unwrap_or(stripped), &pending_label);
        // A plain line consumes the pending label; a bullet keeps it for its siblings.
        if bullet.is_none() {
            pending_label.clear();
        }
        let Some(item) = item else { continue };
        // One unattributed group, not one per stretch of orphans.
        let at = current.unwrap_or_else(|| {
            projects
                .iter()
                .position(|p| p.name == UNATTRIBUTED)
                .unwrap_or_else(|| {
                    projects.push(BriefProject {
                        name: UNATTRIBUTED.to_owned(),
                        items: Vec::new(),
                    });
                    projects.len() - 1
                })
        });
        current = Some(at);
        projects[at].items.push(item);
    }

    projects.retain(|p| !p.items.is_empty());
    BriefDocument { projects }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_not_a_project_pattern_compiles() {
        assert!(NOT_A_PROJECT.as_ref().is_ok());
    }

    #[test]
    fn project_headings_are_name_shaped() {
        assert!(is_project_heading("kb-rag-bot"));
        assert!(is_project_heading("1.95.3-stage-검증"));
        assert!(!is_project_heading("1. **문제 개요**"));
        assert!(!is_project_heading("Risk"));
        assert!(!is_project_heading("이건 문장처럼 끝납니다."));
        assert!(!is_project_heading("name (S11)"));
        assert!(!is_project_heading(&"가".repeat(29)));
    }

    #[test]
    fn items_take_their_label_from_the_prefix_or_the_pending_heading() {
        let doc =
            parse_brief("# p\n- Blocked: 막힘 1\n### Done\n- 끝 1\n- 끝 2\n- 없음\nNext - 다음\n");
        assert_eq!(doc.projects.len(), 1);
        let got: Vec<(&str, &str)> = doc.projects[0]
            .items
            .iter()
            .map(|i| (i.label.as_str(), i.text.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("Blocked", "막힘 1"),
                ("Done", "끝 1"),
                ("Done", "끝 2"),
                ("Next", "다음")
            ]
        );
    }
}
