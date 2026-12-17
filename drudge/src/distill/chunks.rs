//! A long transcript cut at turn boundaries, and the per-chunk notes joined into one session note
//! (`distill/chunks.py`). Every length here is in code points, as Python counts them.

use super::note::{Claim, Note};
use super::prompts::section_header;
use super::resolution::{body_survives_storage_normalize, rule_of};
use super::text::PyRegex;
use crate::hook::Crash;
use crate::hook::pyfmt::{splitlines, strip};
use std::sync::LazyLock;

/// A turn opens a line with one of these.
const TURN_OPENINGS: [&str; 3] = ["[user] ", "[assistant] ", "[tool] "];

static INLINE_HEADING: LazyLock<PyRegex> =
    LazyLock::new(|| PyRegex::new(r"\s*(?<![\w#])#{1,6}[ \t]+", false));

/// No chunk could be made into a note because the day's budget said stop: a deferral, not a failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetStopped(pub String);

/// `_TURN_START.split(text)`: cut before every line that opens a turn.
fn turns(text: &[char]) -> Vec<&[char]> {
    let opens_turn = |at: usize| {
        (at == 0 || text[at - 1] == '\n')
            && TURN_OPENINGS.iter().any(|open| {
                let want: Vec<char> = open.chars().collect();
                text[at..].starts_with(&want)
            })
    };
    let mut pieces = Vec::new();
    let mut from = 0;
    for at in 0..text.len() {
        if opens_turn(at) {
            pieces.push(&text[from..at]);
            from = at;
        }
    }
    pieces.push(&text[from..]);
    pieces
}

/// `_within`: a turn that alone passes the limit is cut at the last line end inside it, or by
/// characters when it has none. Nothing is dropped.
fn within(turn: &[char], limit: usize) -> Vec<&[char]> {
    let mut pieces = Vec::new();
    let mut rest = turn;
    while rest.len() > limit {
        let cut = rest[..limit]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(limit, |i| i + 1);
        pieces.push(&rest[..cut]);
        rest = &rest[cut..];
    }
    pieces.push(rest);
    pieces
}

/// `split(text, limit)`: chunks of at most `limit` characters that join back into `text`.
pub fn split(text: &str, limit: usize) -> Result<Vec<String>, Crash> {
    if limit == 0 {
        return Err(Crash(
            "ValueError: chunk size must be at least 1".to_owned(),
        ));
    }
    let chars: Vec<char> = text.chars().collect();
    let mut chunks: Vec<Vec<char>> = vec![Vec::new()];
    for turn in turns(&chars) {
        for piece in within(turn, limit) {
            let last_len = chunks.last().map_or(0, Vec::len);
            if last_len > 0 && last_len + piece.len() > limit {
                chunks.push(Vec::new());
            }
            if let Some(last) = chunks.last_mut() {
                last.extend_from_slice(piece);
            }
        }
    }
    Ok(chunks
        .into_iter()
        .map(|c| c.into_iter().collect())
        .collect())
}

/// `pick(total, cap)`: which chunks to call (from 0); past the cap, the first and last and an even
/// spread between.
#[must_use]
pub fn pick(total: usize, cap: usize) -> Vec<usize> {
    if total <= cap {
        return (0..total).collect();
    }
    if cap == 1 {
        return vec![total - 1];
    }
    (0..cap).map(|i| i * (total - 1) / (cap - 1)).collect()
}

#[must_use]
pub fn coverage_line(done: usize, total: usize, reasons: &[String]) -> String {
    format!("조각 {done}/{total} 만 증류함 — {}", reasons.join("; "))
}

/// `list(dict.fromkeys(...))[:limit]` over every note's list.
fn union<'a>(
    notes: &'a [&Note],
    pick: impl Fn(&'a Note) -> &'a [String],
    limit: usize,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in notes.iter().flat_map(|n| pick(n)) {
        if !out.contains(item) {
            out.push(item.clone());
        }
    }
    out.truncate(limit);
    out
}

/// Every section title the prompts can ask for, in every language, and the halves of the
/// "A / B" ones. Longest first, so a whole title goes before its parts.
fn section_titles() -> Vec<String> {
    let mut titles: Vec<String> = Vec::new();
    for section in rule_of("forensic").sections {
        for lang in ["ko", "ja", "en"] {
            let title = section_header(lang, section).to_lowercase();
            titles.extend(title.split(" / ").map(str::to_owned));
            titles.push(title);
        }
    }
    titles.retain(|t| !t.is_empty());
    titles.sort_by_key(|t| std::cmp::Reverse(t.chars().count()));
    titles.dedup();
    titles
}

/// What stays of a line once its heading marks, the `/` between title halves and every known
/// section title are taken off.
fn text_beyond_titles(line: &str) -> String {
    let mut rest = line.to_lowercase().replace('#', " ");
    for title in section_titles() {
        rest = rest.replace(&title, " ");
    }
    rest.replace('/', " ")
}

/// The one boundary for heading text: it counts as the note's content only when the body is a single
/// line that storage would empty and something is left of it after the heading marks and the known
/// section titles (`## 결과 모두 통과` keeps 「모두 통과」, where the model put its sentence after the
/// marks). A bare title, or a line of titles, or several headings with nothing under them are a note
/// with no content, not a sentence.
#[must_use]
pub fn heading_text_is_content(body: &str) -> bool {
    if body_survives_storage_normalize(body) {
        return false;
    }
    let lines: Vec<_> = splitlines(body)
        .into_iter()
        .filter(|l| !strip(l).is_empty())
        .collect();
    matches!(lines.as_slice(), [line] if !strip(&text_beyond_titles(line)).is_empty())
}

/// A body storage keeps, or one whose single heading line is the content.
#[must_use]
pub fn body_has_content(body: &str) -> bool {
    body_survives_storage_normalize(body) || heading_text_is_content(body)
}

/// A one-line body is a heading with nothing under it once it ends a note, and storage deletes it.
/// Such a body only gets its heading marks turned into paragraph breaks.
pub fn as_prose(body: &str) -> Result<String, Crash> {
    if body_survives_storage_normalize(body) {
        return Ok(body.to_owned());
    }
    Ok(strip(&INLINE_HEADING.replace_all(body, "\n\n")?).to_owned())
}

/// `merge(parts, total)`: bodies in chunk order, the later claim of a subject/predicate wins.
pub fn merge(parts: &[(usize, Note)], total: usize) -> Result<Note, Crash> {
    let Some((_, first)) = parts.first() else {
        return Err(Crash("IndexError: list index out of range".to_owned()));
    };
    let notes: Vec<&Note> = parts.iter().map(|(_, n)| n).collect();
    let mut claims: Vec<Claim> = Vec::new();
    for claim in notes.iter().flat_map(|n| &n.claims) {
        match claims
            .iter_mut()
            .find(|c| c.subject == claim.subject && c.predicate == claim.predicate)
        {
            Some(slot) => *slot = claim.clone(),
            None => claims.push(claim.clone()),
        }
    }
    let mut bodies = Vec::new();
    for (i, note) in parts {
        bodies.push(format!(
            "**[조각 {}/{total}] {}**\n\n{}",
            i + 1,
            note.title,
            as_prose(&note.body)?
        ));
    }
    Ok(Note {
        title: first.title.clone(),
        body: bodies.join("\n\n"),
        tags: union(&notes, |n| &n.tags, 6),
        tools: union(&notes, |n| &n.tools, 8),
        concepts: union(&notes, |n| &n.concepts, 6),
        claims,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn heading_text_is_content_only_for_one_line() {
        // the declared correction: one line, a sentence after the marks
        assert!(heading_text_is_content("## 결과 모두 통과"));
        assert!(heading_text_is_content("\n## 결과 모두 통과\n\n"));
        // titles alone are no content, in any language, on one line or several
        assert!(!heading_text_is_content("## 결과"));
        assert!(!heading_text_is_content("## 배경 / 문제 ## 결정 ## 결과"));
        assert!(!heading_text_is_content("## 結果"));
        assert!(!heading_text_is_content("## Background / Problem"));
        assert!(!heading_text_is_content("## RESULT"));
        assert!(heading_text_is_content("## 結果 全部通った"));
        assert!(!body_has_content("## 결과"));
        // several headings, nothing under them: no content
        assert!(!heading_text_is_content("## 배경\n## 결정\n## 결과"));
        assert!(!heading_text_is_content("## 결과\n\n## 남은 일"));
        // a body storage keeps needs no correction
        assert!(!heading_text_is_content(
            "## 배경\n실제 내용이 있다\n## 남은 일"
        ));
        assert!(!heading_text_is_content("plain"));
        // what a chunk may carry
        assert!(body_has_content("## 결과 모두 통과"));
        assert!(body_has_content("## 배경\n실제 내용이 있다"));
        assert!(!body_has_content("## 배경\n## 결정"));
    }

    #[test]
    fn the_inline_heading_pattern_compiles() {
        assert!(INLINE_HEADING.compiles());
    }

    #[test]
    fn chunks_join_back_into_the_text() {
        let text = "[user] one\n[assistant] two\nmore\n[tool] three three three\n";
        for limit in 1..text.chars().count() + 2 {
            let chunks = split(text, limit).unwrap();
            assert_eq!(chunks.concat(), text, "limit {limit}");
            assert!(
                chunks.iter().all(|c| c.chars().count() <= limit),
                "limit {limit}"
            );
        }
    }

    #[test]
    fn an_even_spread_keeps_the_first_and_the_last() {
        assert_eq!(pick(10, 4), [0, 3, 6, 9]);
        assert_eq!(pick(3, 5), [0, 1, 2]);
        assert_eq!(pick(9, 1), [8]);
    }
}
