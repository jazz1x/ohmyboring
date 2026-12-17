//! Python's `re` and `str` where Rust's differ, for the distillation patterns.
//!
//! The Rust `regex` crate reads `\w` and `\b` through Unicode's Word property (letters, marks,
//! connector punctuation, joiners); Python reads them as "alphanumeric or `_`", which leaves marks and
//! joiners out. A pattern written in Python's terms goes through [`PyRegex`], which spells `\b`, `\B`,
//! `\w` and `\s` out the way Python means them and runs on `fancy-regex` (lookarounds, no backtrack
//! ceiling — Python has none either). Offsets are bytes; [`char_index`] turns one into the code-point
//! index Python's `m.start()` gives.

use crate::hook::Crash;
use fancy_regex::{Regex, RegexBuilder};

/// Python's `\w`: letters, numbers (`isalnum`) and `_`.
const WORD: &str = r"[\p{L}\p{N}_]";
/// Python's `\s`: Unicode white space plus U+001C..U+001F.
const SPACE: &str = r"[\s\x1c-\x1f]";

fn spell_out(pattern: &str) -> String {
    let boundary = format!("(?:(?<={WORD})(?!{WORD})|(?<!{WORD})(?={WORD}))");
    let not_boundary = format!("(?:(?<={WORD})(?={WORD})|(?<!{WORD})(?!{WORD}))");
    pattern
        .replace(r"\b", &boundary)
        .replace(r"\B", &not_boundary)
        .replace(r"\w", WORD)
        .replace(r"\s", SPACE)
}

/// A compiled pattern; a pattern that does not compile fails at its first use, loudly.
pub struct PyRegex {
    re: Result<Regex, String>,
}

impl PyRegex {
    /// `pattern` is written as Python reads it (no `\b`-inside-class, no verbose mode).
    #[must_use]
    pub fn new(pattern: &str, ignore_case: bool) -> Self {
        let flagged = if ignore_case {
            format!("(?i){}", spell_out(pattern))
        } else {
            spell_out(pattern)
        };
        let re = RegexBuilder::new(&flagged)
            .backtrack_limit(usize::MAX)
            .build()
            .map_err(|e| format!("re.error: {e}"));
        Self { re }
    }

    fn compiled(&self) -> Result<&Regex, Crash> {
        self.re.as_ref().map_err(|e| Crash(e.clone()))
    }

    /// `finditer` as byte ranges.
    pub fn find_all(&self, text: &str) -> Result<Vec<(usize, usize)>, Crash> {
        let mut spans = Vec::new();
        for found in self.compiled()?.find_iter(text) {
            let m = found.map_err(|e| Crash(format!("re.error: {e}")))?;
            spans.push((m.start(), m.end()));
        }
        Ok(spans)
    }

    /// `search` as a byte range.
    pub fn first(&self, text: &str) -> Result<Option<(usize, usize)>, Crash> {
        let found = self
            .compiled()?
            .find(text)
            .map_err(|e| Crash(format!("re.error: {e}")))?;
        Ok(found.map(|m| (m.start(), m.end())))
    }

    /// `sub(replacement, text)` with a literal replacement.
    pub fn replace_all(&self, text: &str, replacement: &str) -> Result<String, Crash> {
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for (start, end) in self.find_all(text)? {
            out.push_str(&text[last..start]);
            out.push_str(replacement);
            last = end;
        }
        out.push_str(&text[last..]);
        Ok(out)
    }

    /// Whether the pattern compiled; the unit tests hold every static pattern to this.
    #[must_use]
    pub fn compiles(&self) -> bool {
        self.re.is_ok()
    }
}

/// The code-point index of byte offset `at` (`str` indexes by code point).
#[must_use]
pub fn char_index(text: &str, at: usize) -> usize {
    text[..at].chars().count()
}

/// `s[start:end]` by code points, clamped like a Python slice.
#[must_use]
pub fn slice_chars(s: &str, start: usize, end: usize) -> String {
    s.chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}

/// `int(raw)` as Python reads a decimal: surrounding white space, one sign, digit groups joined by
/// single underscores.
#[must_use]
pub fn py_int(raw: &str) -> Option<i64> {
    let text = crate::hook::pyfmt::strip(raw);
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let well_formed = !digits.is_empty()
        && !digits.starts_with('_')
        && !digits.ends_with('_')
        && !digits.contains("__")
        && digits.chars().all(|c| c.is_ascii_digit() || c == '_');
    if !well_formed {
        return None;
    }
    let sign = if text.starts_with('-') { "-" } else { "" };
    format!("{sign}{}", digits.replace('_', "")).parse().ok()
}

/// `float(raw)` as Python reads a number: white space around, digit groups with underscores,
/// `inf`/`nan` spellings.
#[must_use]
pub fn py_float(raw: &str) -> Option<f64> {
    let text = crate::hook::pyfmt::strip(raw);
    if text.is_empty() || text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        return None;
    }
    let between_digits = text.char_indices().all(|(i, c)| {
        c != '_'
            || (text[..i].ends_with(|p: char| p.is_ascii_digit())
                && text[i + 1..].starts_with(|n: char| n.is_ascii_digit()))
    });
    if !between_digits {
        return None;
    }
    text.replace('_', "").parse().ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn python_word_boundaries_leave_marks_and_joiners_out() {
        let re = PyRegex::new(r"\bab\b", false);
        // U+0301 (a mark) and U+200D (a joiner) are `\w` to Rust's regex crate, not to Python.
        assert_eq!(re.find_all("ab\u{301}").unwrap().len(), 1);
        assert_eq!(re.find_all("ab\u{200d}x").unwrap().len(), 1);
        // a Korean letter and a digit are word characters in both
        assert_eq!(re.find_all("ab한").unwrap().len(), 0);
        assert_eq!(re.find_all("ab2").unwrap().len(), 0);
    }

    #[test]
    fn python_whitespace_includes_the_file_separators() {
        let re = PyRegex::new(r"a\s+b", false);
        assert_eq!(re.find_all("a\u{1f}\u{1c}b").unwrap().len(), 1);
    }

    #[test]
    fn lookbehind_sees_one_code_point_not_one_byte() {
        let re = PyRegex::new(r"(?<![\w#])#{1,6}[ \t]+", false);
        assert_eq!(re.find_all("한 ## x").unwrap().len(), 1);
        assert_eq!(re.find_all("한## x").unwrap().len(), 0);
    }

    #[test]
    fn integers_read_as_python_reads_them() {
        assert_eq!(py_int(" 1_000 "), Some(1000));
        assert_eq!(py_int("-3"), Some(-3));
        assert_eq!(py_int("1__0"), None);
        assert_eq!(py_int("12a"), None);
        assert_eq!(py_float("1_0.5"), Some(10.5));
        assert_eq!(py_float("_1"), None);
    }
}
