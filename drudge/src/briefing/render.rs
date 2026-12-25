//! `briefing/mrkdwn.py` and `briefing/blocks.py` — the answer as Slack mrkdwn and as Block Kit.

use super::parse::parse_brief;
use super::text::{compact_text, context, plain_text, section};
use super::zones::{
    ItemsByLabel, SECTION_ORDER, ZONES, emoji, pick_line, reference_counts, render_zone_lines,
    shortlist_earns_its_place, title, top_picks, zone_entries, zone_followup, zone_limit,
    zone_plan,
};
use crate::hook::pyfmt::strip;
use serde_json::{Value, json};

/// Slack takes at most 50 blocks in a message.
pub const MAX_BLOCKS: usize = 50;

#[must_use]
pub fn cap_blocks(mut blocks: Vec<Value>) -> Vec<Value> {
    blocks.truncate(MAX_BLOCKS);
    blocks
}

fn counts_line(items: &ItemsByLabel) -> Vec<String> {
    SECTION_ORDER
        .iter()
        .filter(|l| !items.get(l).is_empty())
        .map(|l| {
            format!(
                "{} {} {}",
                emoji(l),
                title(l).unwrap_or_default(),
                items.get(l).len()
            )
        })
        .collect()
}

#[must_use]
pub fn render_message_mrkdwn(title_text: &str, stamp: &str, answer: &str, empty: &str) -> String {
    let mut body = render_body_mrkdwn(answer);
    if body.is_empty() {
        empty.clone_into(&mut body);
    }
    format!("{title_text}\n`{stamp}`\n\n{body}")
}

#[must_use]
pub fn render_body_mrkdwn(answer: &str) -> String {
    let doc = parse_brief(answer);
    if doc.projects.is_empty() {
        return compact_text(answer);
    }
    let items = ItemsByLabel::from_doc(&doc);
    if !items.any() {
        return compact_text(answer);
    }

    let mut lines: Vec<String> = Vec::new();
    let picks = top_picks(&items);
    if !picks.is_empty() && shortlist_earns_its_place(&items) {
        lines.push("*오늘의 1순위*".to_owned());
        lines.extend(
            picks
                .iter()
                .enumerate()
                .map(|(n, (label, project, item))| pick_line(n + 1, label, project, item)),
        );
        lines.push(String::new());
    }

    let (action_limit, reference_yields) = zone_plan(&items);
    for (zone, (zone_title, labels)) in ZONES.iter().enumerate() {
        let entries = zone_entries(&items, labels);
        if entries.is_empty() {
            continue;
        }
        if zone != 0 && reference_yields {
            lines.push(format!(
                "*{zone_title}* ({}) — {}",
                entries.len(),
                reference_counts(&entries)
            ));
            lines.push(String::new());
            continue;
        }
        let limit = zone_limit(zone, labels, &items, action_limit);
        lines.push(format!("*{zone_title}* ({})", entries.len()));
        lines.extend(render_zone_lines(&entries, limit));
        let followup = zone_followup(zone_title, &entries);
        if !followup.is_empty() {
            lines.push(format!("_→ {followup}_"));
        }
        lines.push(String::new());
    }
    format!(
        "{}\n\n{}",
        counts_line(&items).join(" · "),
        strip(&lines.join("\n"))
    )
}

/// Block Kit version of the priority-first briefing: single-column sections, each status group
/// one visual chunk on a phone. `text` is the mrkdwn rendering Slack falls back to.
#[must_use]
pub fn render_blocks_payload(title_text: &str, stamp: &str, answer: &str, empty: &str) -> Value {
    let doc = parse_brief(answer);
    let fallback = render_message_mrkdwn(title_text, stamp, answer, empty);
    let mut blocks: Vec<Value> = vec![
        json!({"type": "header",
               "text": {"type": "plain_text", "text": plain_text(title_text, 150), "emoji": true}}),
        context(&format!("`{stamp}`")),
    ];

    let items = ItemsByLabel::from_doc(&doc);
    if items.any() {
        let picks = top_picks(&items);
        if !picks.is_empty() && shortlist_earns_its_place(&items) {
            let pick_lines: Vec<String> = picks
                .iter()
                .enumerate()
                .map(|(n, (label, project, item))| pick_line(n + 1, label, project, item))
                .collect();
            blocks.push(section(&format!(
                "*오늘의 1순위*\n{}",
                pick_lines.join("\n")
            )));
            blocks.push(json!({"type": "divider"}));
        }

        let (action_limit, reference_yields) = zone_plan(&items);
        for (zone, (zone_title, labels)) in ZONES.iter().enumerate() {
            let entries = zone_entries(&items, labels);
            if entries.is_empty() {
                continue;
            }
            if zone != 0 && reference_yields {
                blocks.push(context(&format!(
                    "*{zone_title}* ({}) — {}",
                    entries.len(),
                    reference_counts(&entries)
                )));
                continue;
            }
            let limit = zone_limit(zone, labels, &items, action_limit);
            let item_lines = render_zone_lines(&entries, limit);
            blocks.push(section(&format!(
                "*{zone_title}* ({})\n{}",
                entries.len(),
                item_lines.join("\n")
            )));
            let followup = zone_followup(zone_title, &entries);
            if !followup.is_empty() {
                blocks.push(context(&format!("→ {followup}")));
            }
        }
        blocks.insert(2, context(&counts_line(&items).join(" · ")));
    } else {
        blocks.push(section(empty));
    }

    json!({
        "text": fallback,
        "blocks": cap_blocks(blocks),
        "unfurl_links": false,
        "unfurl_media": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_block_cap_is_fifty() {
        let blocks = cap_blocks(vec![json!({"type": "divider"}); 60]);
        assert_eq!(blocks.len(), 50);
        assert_eq!(cap_blocks(vec![json!({}); 3]).len(), 3);
    }

    #[test]
    fn an_answer_without_items_is_its_own_compact_text() {
        assert_eq!(
            render_body_mrkdwn("  # 제목만  \n\n# 또 제목\n"),
            "# 제목만\n# 또 제목"
        );
        let payload = render_blocks_payload("T", "S", "  \n", "비었음");
        assert_eq!(payload["blocks"].as_array().map(Vec::len), Some(3));
        assert_eq!(payload["text"], "T\n`S`\n\n비었음");
    }

    #[test]
    fn counts_and_zones_read_in_priority_order() {
        let answer = "# p\n- Blocked: a\n- Next: b\n- Decision: c\n- Done: d\n";
        let body = render_body_mrkdwn(answer);
        assert!(
            body.starts_with("🚨 막힘 1 · ▶️ 다음 행동 1 · 💡 결정 1 · ✅ 완료 1\n\n*행동* (2)")
        );
    }
}
