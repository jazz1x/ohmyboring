//! `briefing/weekly_render.py` — the weekly as Block Kit and as mrkdwn: persistence and trend,
//! never a closure rate.

use super::trend::ProjectWeek;
use crate::briefing::render::cap_blocks;
use crate::briefing::text::{context, mrkdwn_text, plain_text, section};
use crate::briefing::zones::{emoji, title};
use serde_json::{Value, json};

/// The weekly's whole message when a week produced nothing worth saying.
pub const EMPTY_MESSAGE: &str = "이번 주는 새로 짚을 진행/막힘 항목이 회수되지 않았어요.";

const CAVEAT: &str = "일자별 관측치이며 마감률이 아니다";
const MAX_FIELDS: usize = 10;

pub type Intervention<'a> = (&'a ProjectWeek, &'static str, usize, usize);
pub type Board<'a> = (&'a ProjectWeek, usize);
pub type Trend = [(String, usize, usize)];

fn trend_parts(trend: &Trend) -> String {
    trend
        .iter()
        .map(|(label, first, last)| {
            format!(
                "{} {} {first}→{last}",
                emoji(label),
                title(label).unwrap_or(label)
            )
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

fn intervention_head(week: &ProjectWeek, label: &str, count: usize, span: usize) -> String {
    format!("• {} — {count}/{span}일 {}", week.name, emoji(label))
}

#[must_use]
pub fn render_weekly_blocks(
    title_text: &str,
    stamp: &str,
    intervention: &[Intervention<'_>],
    board: &[Board<'_>],
    trend: &Trend,
) -> Vec<Value> {
    let mut blocks: Vec<Value> = vec![
        json!({"type": "header",
               "text": {"type": "plain_text", "text": plain_text(title_text, 150), "emoji": true}}),
        json!({"type": "context", "elements": [{"type": "mrkdwn", "text": mrkdwn_text(stamp, 2000)}]}),
    ];

    if !intervention.is_empty() {
        let lines: Vec<String> = intervention
            .iter()
            .map(|(week, label, count, span)| {
                let head = intervention_head(week, label, *count, *span);
                if week.latest_line.is_empty() {
                    head
                } else {
                    format!("{head}\n  {}", week.latest_line)
                }
            })
            .collect();
        blocks.push(section(&format!(
            "*개입 필요 — 상태가 주 내내 지속*\n{}",
            lines.join("\n")
        )));
        blocks.push(json!({"type": "divider"}));
    }

    if !board.is_empty() {
        let fields: Vec<Value> = board
            .iter()
            .map(|(w, span)| {
                json!({"type": "mrkdwn",
                       "text": mrkdwn_text(&format!("*{}*\n{}/{span}일", w.name, w.days.len()), 2000)})
            })
            .take(MAX_FIELDS)
            .collect();
        blocks.push(json!({"type": "section", "fields": fields}));
    }

    if !trend.is_empty() {
        blocks.push(context(&format!("{} — {CAVEAT}", trend_parts(trend))));
    }

    cap_blocks(blocks)
}

#[must_use]
pub fn render_weekly_mrkdwn(
    title_text: &str,
    stamp: &str,
    intervention: &[Intervention<'_>],
    board: &[Board<'_>],
    trend: &Trend,
) -> String {
    let mut out: Vec<String> = vec![format!("*{title_text}*"), format!("`{stamp}`")];
    if !intervention.is_empty() {
        out.push(String::new());
        out.push("*개입 필요 — 상태가 주 내내 지속*".to_owned());
        for (week, label, count, span) in intervention {
            let head = intervention_head(week, label, *count, *span);
            out.push(if week.latest_line.is_empty() {
                head
            } else {
                format!("{head}\n   {}", week.latest_line)
            });
        }
    }
    if !board.is_empty() {
        out.push(String::new());
        out.push("*주간 점유*".to_owned());
        out.push(
            board
                .iter()
                .map(|(w, span)| format!("{} {}/{span}일", w.name, w.days.len()))
                .collect::<Vec<_>>()
                .join(" · "),
        );
    }
    if !trend.is_empty() {
        out.push(String::new());
        out.push(format!("_{} — {CAVEAT}_", trend_parts(trend)));
    }
    out.join("\n")
}
