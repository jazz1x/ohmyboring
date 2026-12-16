//! Python-compatible text helpers.
//!
//! The Python hooks print `json.dumps(...)` and slice/strip with `str` methods; the Rust hook has
//! to emit the same bytes, so the pieces whose Python behaviour differs from Rust's defaults live
//! here, each with the one difference it exists for.

use serde_json::Value;
use std::fmt::Write as _;

/// An ordered JSON tree. `serde_json::Map` sorts keys, but Python's `json.dumps` keeps insertion
/// order, and the hook's output is compared byte for byte — so the output side builds this.
#[derive(Debug, Clone, PartialEq)]
pub enum J {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// A number carried over from a parsed engine reply, printed as the engine wrote it.
    Num(String),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    pub fn str(s: impl Into<String>) -> Self {
        Self::Str(s.into())
    }

    pub fn obj<const N: usize>(pairs: [(&str, J); N]) -> Self {
        Self::Obj(pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    }

    #[must_use]
    pub fn from_value(v: &Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => Self::Num(n.to_string()),
            Value::String(s) => Self::Str(s.clone()),
            Value::Array(a) => Self::Arr(a.iter().map(Self::from_value).collect()),
            Value::Object(o) => Self::Obj(
                o.iter()
                    .map(|(k, v)| (k.clone(), Self::from_value(v)))
                    .collect(),
            ),
        }
    }
}

/// `json.dumps(j, ensure_ascii=…, sort_keys=…)` with Python's default `", "` / `": "` separators.
#[must_use]
pub fn dumps(j: &J, ensure_ascii: bool, sort_keys: bool) -> String {
    let mut out = String::new();
    write_j(&mut out, j, ensure_ascii, sort_keys, (", ", ": "));
    out
}

/// `json.dumps(j, separators=(",", ":"), ensure_ascii=…)`: the compact form a button value uses.
#[must_use]
pub fn dumps_compact(j: &J, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_j(&mut out, j, ensure_ascii, false, (",", ":"));
    out
}

/// (item separator, key separator).
type Seps = (&'static str, &'static str);

fn write_j(out: &mut String, j: &J, ascii: bool, sort: bool, seps: Seps) {
    match j {
        J::Null => out.push_str("null"),
        J::Bool(true) => out.push_str("true"),
        J::Bool(false) => out.push_str("false"),
        J::Int(i) => {
            let _ = write!(out, "{i}");
        }
        J::Float(f) => {
            let _ = write!(out, "{f:?}");
        }
        J::Num(n) => out.push_str(n),
        J::Str(s) => write_str(out, s, ascii),
        J::Arr(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(seps.0);
                }
                write_j(out, item, ascii, sort, seps);
            }
            out.push(']');
        }
        J::Obj(pairs) => {
            out.push('{');
            let mut ordered: Vec<&(String, J)> = pairs.iter().collect();
            if sort {
                // Python sorts keys by code point; `str` ordering in Rust is by UTF-8 bytes,
                // which is the same order.
                ordered.sort_by(|a, b| a.0.cmp(&b.0));
            }
            for (i, (k, v)) in ordered.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(seps.0);
                }
                write_str(out, k, ascii);
                out.push_str(seps.1);
                write_j(out, v, ascii, sort, seps);
            }
            out.push('}');
        }
    }
}

fn write_str(out: &mut String, s: &str, ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            // Python's ASCII escaper treats everything outside ' '..='~' as non-ASCII, DEL included.
            c if ascii && !(' '..='~').contains(&c) => {
                let mut units = [0u16; 2];
                for u in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{u:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `str.isspace()` for one character — Rust's `char::is_whitespace` leaves out U+001C..U+001F,
/// which Python counts, so `trim()` is not `strip()`.
#[must_use]
pub fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `str.strip()`.
#[must_use]
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// `str.rstrip()`.
#[must_use]
pub fn rstrip(s: &str) -> &str {
    s.trim_end_matches(is_py_space)
}

/// `" ".join(s.split())` — whitespace runs collapse to one space, ends dropped.
#[must_use]
pub fn collapse(s: &str) -> String {
    s.split(is_py_space)
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `s[:n]` by characters (Python counts code points, Rust counts bytes).
#[must_use]
pub fn head_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `s[:n]` by characters, `n` as Python takes it: a negative `n` drops that many from the end.
#[must_use]
pub fn py_prefix(s: &str, n: i64) -> String {
    if n >= 0 {
        return s
            .chars()
            .take(usize::try_from(n).unwrap_or(usize::MAX))
            .collect();
    }
    let total = s.chars().count();
    let keep = total.saturating_sub(usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX));
    s.chars().take(keep).collect()
}

/// `repr(v)` of a JSON-decoded value.
#[must_use]
pub fn py_repr_value(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => crate::verdict_window::py_repr(s),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(py_repr_value).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, x)| format!(
                    "{}: {}",
                    crate::verdict_window::py_repr(k),
                    py_repr_value(x)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Python truthiness of a JSON value.
#[must_use]
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str(v)` as an f-string would print a JSON-decoded value.
#[must_use]
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `type(v).__name__` of a JSON-decoded value.
#[must_use]
pub fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `str(UnicodeDecodeError)` of `bytes.decode("utf-8")` failing at `err`.
#[must_use]
pub fn utf8_error_text(bytes: &[u8], err: &std::str::Utf8Error) -> String {
    let at = err.valid_up_to();
    let lead = bytes[at];
    let (reason, span) = match err.error_len() {
        None => ("unexpected end of data", bytes.len() - at),
        Some(_) if matches!(lead, 0x80..=0xC1 | 0xF5..=0xFF) => ("invalid start byte", 1),
        Some(_) => ("invalid continuation byte", 1),
    };
    if span == 1 {
        format!("'utf-8' codec can't decode byte 0x{lead:02x} in position {at}: {reason}")
    } else {
        format!(
            "'utf-8' codec can't decode bytes in position {at}-{}: {reason}",
            at + span - 1
        )
    }
}

/// `str.splitlines()`: the line ends Python knows, `\r\n` as one.
#[must_use]
pub fn splitlines(s: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if !matches!(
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
        ) {
            continue;
        }
        lines.push(&s[start..i]);
        start = i + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|(_, n)| *n == '\n') {
            chars.next();
            start += 1;
        }
    }
    if start < s.len() {
        lines.push(&s[start..]);
    }
    lines
}

/// `str(pathlib.Path(raw))`: doubled and trailing slashes and `.` parts are gone, empty is `.`.
#[must_use]
pub fn path_str(raw: &str) -> String {
    let rooted = raw.starts_with('/');
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    match (rooted, parts.is_empty()) {
        (true, true) => "/".to_owned(),
        (false, true) => ".".to_owned(),
        (true, false) => format!("/{}", parts.join("/")),
        (false, false) => parts.join("/"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dumps_compact_drops_the_spaces_and_keeps_the_key_order() {
        let j = J::obj([
            ("lane", J::str("advice")),
            ("note", J::str("가 나")),
            ("n", J::Arr(vec![J::Int(1), J::Null])),
        ]);
        assert_eq!(
            dumps_compact(&j, false),
            r#"{"lane":"advice","note":"가 나","n":[1,null]}"#
        );
        assert_eq!(
            dumps_compact(&j, true),
            "{\"lane\":\"advice\",\"note\":\"\\uac00 \\ub098\",\"n\":[1,null]}"
        );
        assert_eq!(
            dumps(&j, false, false),
            r#"{"lane": "advice", "note": "가 나", "n": [1, null]}"#
        );
    }

    #[test]
    fn splitlines_and_path_str_follow_python() {
        assert_eq!(splitlines("a\r\nb\rc\n\nd"), vec!["a", "b", "c", "", "d"]);
        assert_eq!(splitlines("x\n"), vec!["x"]);
        assert_eq!(splitlines("").len(), 0);
        assert_eq!(path_str("/tmp//x/./y/"), "/tmp/x/y");
        assert_eq!(path_str("./a"), "a");
        assert_eq!(path_str(""), ".");
    }

    #[test]
    fn ascii_dumps_escapes_like_python() {
        let j = J::obj([("k", J::str("한\u{7f}\"\n😀"))]);
        assert_eq!(
            dumps(&j, true, false),
            r#"{"k": "\ud55c\u007f\"\n\ud83d\ude00"}"#
        );
        assert_eq!(dumps(&j, false, false), "{\"k\": \"한\u{7f}\\\"\\n😀\"}");
    }

    #[test]
    fn insertion_order_kept_and_sort_keys_sorts() {
        let j = J::obj([("b", J::Int(1)), ("a", J::Null)]);
        assert_eq!(dumps(&j, true, false), r#"{"b": 1, "a": null}"#);
        assert_eq!(dumps(&j, true, true), r#"{"a": null, "b": 1}"#);
    }

    #[test]
    fn strip_counts_the_separator_controls_python_counts() {
        assert_eq!(strip("\u{1c} x \u{1f}"), "x");
        assert_eq!(collapse("a \u{1d}\n b"), "a b");
    }
}
