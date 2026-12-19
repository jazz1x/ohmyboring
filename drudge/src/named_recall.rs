//! C-PORT-S2: notes called by number. A port of the Python door's recall augmentation
//! (`entrypoints/http/mcp_recall.py` + `recall/named.py` + `adapters/vault.py`).
//!
//! Search cannot resolve a number: asking for `wiki-2226` finds the note that *mentions* 2226,
//! because a note's body never carries its own number. So when the recall query names
//! `wiki-NNNN`, the answer starts with one block per number, read straight from the vault, then
//! the search answer. A number with no file says so (`- wiki-NNNN 은 볼트에 없음`) instead of
//! going silent. The bytes must equal the Python door's, so the Python quirks that reach the text
//! are kept: universal newlines on read, Python's idea of whitespace, a tolerant frontmatter split.
//!
//! Pure except [`read_note`]; [`prefix_for`] takes the reader so the test can fake it.

use std::io;
use std::path::Path;

/// How the owner calls a note: `wiki-` then four or more ASCII digits, all lowercase. The digits
/// run to their end, so a six-digit number is looked up as written and, if absent, reported absent —
/// it is never cut to a shorter number that names another note.
fn wiki_tokens(text: &str) -> Vec<&str> {
    text.match_indices("wiki-")
        .filter_map(|(at, head)| {
            let digits = text[at + head.len()..]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            (digits >= 4).then(|| &text[at..at + head.len() + digits])
        })
        .collect()
}

/// One scalar field of a frontmatter line, `name: value` with `name` of `[a-z_]+`: the frontmatter
/// is split, not parsed as YAML.
fn frontmatter_field(line: &str) -> Option<(&str, &str)> {
    let name_len = line
        .bytes()
        .take_while(|b| b.is_ascii_lowercase() || *b == b'_')
        .count();
    let rest = line[name_len..].strip_prefix(':')?;
    (name_len > 0).then(|| (&line[..name_len], rest.trim_start_matches([' ', '\t'])))
}

const FENCE: &str = "---";
const BOM: char = '\u{feff}';
/// The default vault mount of the door's image, used when `BORING_VAULT_DIR` is unset.
pub(crate) const DEFAULT_VAULT_DIR: &str = "/vault";

/// Python's `str.isspace` (what `str.split()` / `str.strip()` cut on): Unicode whitespace plus the
/// four separators U+001C..U+001F that Rust's `char::is_whitespace` leaves out.
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python's `str.strip()`.
fn py_strip(text: &str) -> &str {
    text.trim_matches(py_space)
}

/// Python's `str.splitlines()` (no line ends kept): it cuts on more than `\n`.
fn py_splitlines(text: &str) -> Vec<&str> {
    let is_break = |c: char| {
        matches!(
            c,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    };
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if !is_break(c) {
            continue;
        }
        lines.push(&text[start..i]);
        start = i + c.len_utf8();
        if c == '\r'
            && let Some(&(_, '\n')) = chars.peek()
        {
            chars.next();
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// The numbers in `text`, in the order they first appear, as written. The same number in two
/// spellings (`wiki-9572`, `wiki-00000009572`) counts once — the first spelling stays.
pub(crate) fn named_ids(text: &str) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut ids = Vec::new();
    for token in wiki_tokens(text) {
        let digits = &token["wiki-".len()..];
        let number = digits.trim_start_matches('0');
        let number = if number.is_empty() { "0" } else { number };
        if seen.iter().all(|s| s != number) {
            seen.push(number.to_owned());
            ids.push(token.to_owned());
        }
    }
    ids
}

/// The names one note may sit under: the name asked for, then the same number at four and at
/// eleven digits.
pub(crate) fn spellings(note_id: &str) -> Vec<String> {
    let mut out = vec![note_id.to_owned()];
    let Some(digits) = note_id.strip_prefix("wiki-") else {
        return out;
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return out;
    }
    let number = digits.trim_start_matches('0');
    let number = if number.is_empty() { "0" } else { number };
    for width in [4_usize, 11] {
        let candidate = format!("wiki-{number:0>width$}");
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

/// The note's text, or `None` when no spelling has a file. Reading is Python's text mode: `\r\n`
/// and a bare `\r` both become `\n`. Only "not found" is `None`; any other failure (permission,
/// a directory, bytes that are not UTF-8) is an error for the caller to decide.
pub(crate) fn read_note(vault_dir: &Path, note_id: &str) -> io::Result<Option<String>> {
    for name in spellings(note_id) {
        let path = vault_dir.join("wiki").join(format!("{name}.md"));
        match std::fs::read(&path) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                return Ok(Some(text.replace("\r\n", "\n").replace('\r', "\n")));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// `---\nyaml\n---\nbody` as (frontmatter, body), or `None` without one. Tolerates a BOM, CRLF and
/// trailing blanks on a fence line — the Python door's `vault_note.split_frontmatter`.
fn split_frontmatter(text: &str) -> Option<(String, String)> {
    let text = text.strip_prefix(BOM).unwrap_or(text);
    if text.is_empty() {
        return None;
    }
    let normalised = text.replace("\r\n", "\n");
    let (first, rest) = normalised.split_once('\n')?;
    if py_strip(first) != FENCE {
        return None;
    }
    let lines: Vec<&str> = rest.split('\n').collect();
    let close = lines.iter().position(|line| py_strip(line) == FENCE)?;
    Some((lines[..close].join("\n"), lines[close + 1..].join("\n")))
}

/// One scalar of the frontmatter, quotes around it removed; empty when absent.
fn frontmatter_value(frontmatter: &str, name: &str) -> String {
    for line in py_splitlines(frontmatter) {
        let Some((key, raw)) = frontmatter_field(py_strip(line)) else {
            continue;
        };
        if key != name {
            continue;
        }
        let value = py_strip(raw);
        let chars: Vec<char> = value.chars().collect();
        if let (Some(&first), Some(&last)) = (chars.first(), chars.last())
            && chars.len() >= 2
            && first == last
            && (first == '\'' || first == '"')
        {
            return chars[1..chars.len() - 1].iter().collect();
        }
        return value.to_owned();
    }
    String::new()
}

/// One note's block: title, date and the body folded to one line — all of it for `None`, else the
/// first `body_chars` characters (the door promises the whole note; one Slack turn takes 800).
/// `text` `None` is a note the vault does not have — said aloud, because "that note is not known"
/// is the point.
pub(crate) fn note_block(note_id: &str, text: Option<&str>, body_chars: Option<usize>) -> String {
    let Some(text) = text else {
        return format!("- {note_id} 은 볼트에 없음");
    };
    let (frontmatter, body) =
        split_frontmatter(text).unwrap_or_else(|| (String::new(), text.to_owned()));
    let title = frontmatter_value(&frontmatter, "title");
    let title = if title.is_empty() {
        "(제목 없음)".to_owned()
    } else {
        title
    };
    let date = frontmatter_value(&frontmatter, "date");
    let mut lines = vec![format!("- 노트 {note_id} — {title}")];
    if !date.is_empty() {
        lines.push(format!("  날짜: {date}"));
    }
    let folded = body
        .split(py_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let excerpt: String = match body_chars {
        Some(n) => folded.chars().take(n).collect(),
        None => folded,
    };
    if !excerpt.is_empty() {
        lines.push(format!("  {excerpt}"));
    }
    lines.join("\n")
}

/// One block per number in `query`, in order. `read` fetches one note (see [`read_note`]); its
/// error stops the whole list.
pub(crate) fn blocks_for(
    query: &str,
    body_chars: Option<usize>,
    read: impl Fn(&str) -> io::Result<Option<String>>,
) -> io::Result<Vec<String>> {
    named_ids(query)
        .iter()
        .map(|id| Ok(note_block(id, read(id)?.as_deref(), body_chars)))
        .collect()
}

/// What goes before the search answer: the blocks joined by a blank line, or `None` when the query
/// names no number. A read error stops the whole prefix — the caller then returns the plain answer.
pub(crate) fn prefix_for(
    query: &str,
    read: impl Fn(&str) -> io::Result<Option<String>>,
) -> io::Result<Option<String>> {
    let blocks = blocks_for(query, None, read)?;
    Ok((!blocks.is_empty()).then(|| blocks.join("\n\n")))
}

/// The recall answer the door returns: the numbered blocks, a blank line, the search answer.
/// A vault that cannot be read does not kill the recall — one log line, the plain answer.
pub(crate) fn augment(query: &str, vault_dir: Option<&Path>, answer: String) -> String {
    let dir = vault_dir.unwrap_or_else(|| Path::new(DEFAULT_VAULT_DIR));
    match prefix_for(query, |id| read_note(dir, id)) {
        Ok(Some(prefix)) => format!("{prefix}\n\n{answer}"),
        Ok(None) => answer,
        Err(e) => {
            eprintln!("[mcp] recall note block skipped: vault unreadable: {e}");
            answer
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_keep_order_and_first_spelling() {
        assert_eq!(
            named_ids("wiki-9572 then wiki-0001 and wiki-00000009572 wiki-10001"),
            ["wiki-9572", "wiki-0001", "wiki-10001"]
        );
        assert_eq!(named_ids("wiki-123 Wiki-1234").len(), 0);
    }

    #[test]
    fn spellings_add_four_and_eleven_digits() {
        assert_eq!(
            spellings("wiki-00123"),
            ["wiki-00123", "wiki-0123", "wiki-00000000123"]
        );
    }

    #[test]
    fn absent_note_is_said() {
        assert_eq!(
            note_block("wiki-1234", None, None),
            "- wiki-1234 은 볼트에 없음"
        );
    }

    #[test]
    fn the_door_prefix_keeps_the_whole_body() {
        // The door promises the full note (`FULL_BODY_HINT`); only the Slack hook cuts at 800.
        let body = format!("{} 끝", "가나다 ".repeat(500));
        let text = format!("---\ntitle: t\n---\n{body}");
        let prefix = prefix_for("wiki-1234", |_| Ok(Some(text.clone())))
            .ok()
            .flatten()
            .unwrap_or_default();
        assert!(prefix.ends_with("가나다 끝"), "{prefix}");
        assert!(prefix.chars().count() > 1500);
    }

    #[test]
    fn body_cap_counts_characters_after_folding() {
        let text = format!(
            "---\ntitle: t\n---\n{}\n\n{}",
            "가".repeat(5),
            "나".repeat(5)
        );
        assert_eq!(
            note_block("wiki-1234", Some(&text), Some(8)),
            "- 노트 wiki-1234 — t\n  가가가가가 나나"
        );
        assert!(note_block("wiki-1234", Some(&text), None).ends_with("나나나나나"));
    }
}
