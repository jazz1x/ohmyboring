//! `briefing/text.py` — Korean ending shaving and the Slack block pieces.

use crate::hook::pyfmt::{collapse, head_chars, rstrip, splitlines, strip};
use serde_json::{Value, json};

const ENDING_TRIMS: [(&str, &str); 13] = [
    ("해야 합니다.", ""),
    ("해야 한다.", ""),
    ("이 필요합니다.", " 필요"),
    ("가 필요합니다.", " 필요"),
    ("이 필요함.", " 필요"),
    ("가 필요함.", " 필요"),
    ("하였습니다.", "함"),
    ("했습니다.", "함"),
    ("합니다.", "함"),
    ("됩니다.", "됨"),
    ("입니다.", ""),
    ("되었습니다.", "됨"),
    ("있습니다.", "있음"),
];

/// A line that matches no tail comes back exactly as written (not right-stripped).
#[must_use]
pub fn shave_ending(text: &str) -> String {
    let stripped = rstrip(text);
    for (tail, replacement) in ENDING_TRIMS {
        if let Some(head) = stripped.strip_suffix(tail) {
            return rstrip(&format!("{head}{replacement}")).to_owned();
        }
    }
    text.to_owned()
}

#[must_use]
pub fn slack_inline(text: &str) -> String {
    shave_ending(strip(&text.replace("**", "*")))
}

#[must_use]
pub fn compact_text(text: &str) -> String {
    let lines: Vec<String> = splitlines(text)
        .into_iter()
        .map(strip)
        .filter(|l| !l.is_empty())
        .map(slack_inline)
        .collect();
    strip(&lines.join("\n")).to_owned()
}

#[must_use]
pub fn dedup_key(text: &str) -> String {
    collapse(&text.to_lowercase())
}

#[must_use]
pub fn section(text: &str) -> Value {
    json!({"type": "section", "text": {"type": "mrkdwn", "text": mrkdwn_text(text, 3000)}})
}

#[must_use]
pub fn context(text: &str) -> Value {
    json!({"type": "context", "elements": [{"type": "mrkdwn", "text": mrkdwn_text(text, 2000)}]})
}

#[must_use]
pub fn plain_text(text: &str, limit: usize) -> String {
    let head = head_chars(&collapse(text), limit);
    if head.is_empty() {
        "Briefing".to_owned()
    } else {
        head
    }
}

/// Escape, then fit into `limit` characters: cut at a nearby line boundary and always leave the
/// ellipsis behind.
#[must_use]
pub fn mrkdwn_text(text: &str, limit: usize) -> String {
    let escaped = escape_mrkdwn(text);
    let chars: Vec<char> = escaped.chars().collect();
    if chars.len() <= limit {
        return if escaped.is_empty() {
            " ".to_owned()
        } else {
            escaped
        };
    }
    let mut head: Vec<char> = chars[..limit - 2].to_vec();
    if let Some(cut) = head.iter().rposition(|c| *c == '\n')
        && cut > limit / 2
    {
        head.truncate(cut);
    }
    let head: String = head.into_iter().collect();
    format!("{}…", rstrip(&head))
}

fn escape_mrkdwn(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shave_keeps_the_verb_and_leaves_other_lines_untouched() {
        assert_eq!(shave_ending("근거를 보강해야 합니다."), "근거를 보강");
        assert_eq!(shave_ending("검토가 필요합니다. "), "검토 필요");
        assert_eq!(shave_ending("그냥 문장  "), "그냥 문장  ");
    }

    #[test]
    fn mrkdwn_text_cuts_at_a_line_and_says_so() {
        let long = format!("{}\n{}", "가".repeat(30), "나".repeat(30));
        assert_eq!(mrkdwn_text(&long, 40), format!("{}…", "가".repeat(30)));
        assert_eq!(mrkdwn_text("", 10), " ");
        assert_eq!(mrkdwn_text("a<b&c>", 100), "a&lt;b&amp;c&gt;");
    }

    #[test]
    fn plain_text_falls_back_to_briefing() {
        assert_eq!(plain_text(" \n ", 10), "Briefing");
        assert_eq!(plain_text("a   b", 10), "a b");
    }
}
