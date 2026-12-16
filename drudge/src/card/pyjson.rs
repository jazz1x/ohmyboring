//! `json.loads` as CPython reads it: the same documents, the same refusals in the same words.
//!
//! The cards put what a model or a door sent into event rows and error lines, so the text of
//! `JSONDecodeError` (`Expecting value: line 1 column 1 (char 0)`) is part of what they store.
//! `NaN`, `Infinity` and `-Infinity` read as floats, as in Python. A lone `\ud800`-style surrogate
//! escape would give Python a string Rust cannot hold; it is refused as [`JsonError::Unsupported`].

use super::py::Py;

#[derive(Debug, PartialEq)]
pub enum JsonError {
    /// `json.JSONDecodeError`: its `str()`, and where it points (`lineno`, `colno`).
    Decode {
        text: String,
        line: usize,
        column: usize,
    },
    /// A document Python reads and Rust cannot hold.
    Unsupported(String),
}

impl JsonError {
    /// `str(e)` of the exception, or what stands for it.
    pub fn text(&self) -> &str {
        match self {
            Self::Decode { text, .. } | Self::Unsupported(text) => text,
        }
    }
}

struct Reader {
    chars: Vec<char>,
}

type Step = Result<(Py, usize), JsonError>;

impl Reader {
    fn fail(&self, msg: &str, pos: usize) -> JsonError {
        let before = &self.chars[..pos.min(self.chars.len())];
        let newlines = before.iter().filter(|c| **c == '\n').count();
        let line = newlines + 1;
        let column = match before.iter().rposition(|c| *c == '\n') {
            Some(last) => pos - last,
            None => pos + 1,
        };
        JsonError::Decode {
            text: format!("{msg}: line {line} column {column} (char {pos})"),
            line,
            column,
        }
    }

    fn skip(&self, mut at: usize) -> usize {
        while matches!(self.chars.get(at), Some(' ' | '\t' | '\n' | '\r')) {
            at += 1;
        }
        at
    }

    fn at(&self, i: usize) -> Option<char> {
        self.chars.get(i).copied()
    }

    fn literal(&self, at: usize, word: &str) -> bool {
        word.chars()
            .enumerate()
            .all(|(k, c)| self.at(at + k) == Some(c))
    }

    fn value(&self, at: usize) -> Step {
        match self.at(at) {
            Some('"') => self.string(at + 1).map(|(s, end)| (Py::Str(s), end)),
            Some('{') => self.object(at + 1),
            Some('[') => self.array(at + 1),
            Some('n') if self.literal(at, "null") => Ok((Py::None, at + 4)),
            Some('t') if self.literal(at, "true") => Ok((Py::Bool(true), at + 4)),
            Some('f') if self.literal(at, "false") => Ok((Py::Bool(false), at + 5)),
            Some('N') if self.literal(at, "NaN") => Ok((Py::Float(f64::NAN), at + 3)),
            Some('I') if self.literal(at, "Infinity") => Ok((Py::Float(f64::INFINITY), at + 8)),
            Some('-') if self.literal(at, "-Infinity") => {
                Ok((Py::Float(f64::NEG_INFINITY), at + 9))
            }
            Some('-' | '0'..='9') => self.number(at),
            _ => Err(self.fail("Expecting value", at)),
        }
    }

    fn digits(&self, mut at: usize) -> usize {
        while self.at(at).is_some_and(|c| c.is_ascii_digit()) {
            at += 1;
        }
        at
    }

    fn number(&self, start: usize) -> Step {
        let mut at = start;
        if self.at(at) == Some('-') {
            at += 1;
        }
        match self.at(at) {
            Some('0') => at += 1,
            Some('1'..='9') => at = self.digits(at),
            _ => return Err(self.fail("Expecting value", start)),
        }
        let mut is_float = false;
        if self.at(at) == Some('.') && self.at(at + 1).is_some_and(|c| c.is_ascii_digit()) {
            at = self.digits(at + 1);
            is_float = true;
        }
        if matches!(self.at(at), Some('e' | 'E')) {
            let mut e = at + 1;
            if matches!(self.at(e), Some('+' | '-')) {
                e += 1;
            }
            if self.at(e).is_some_and(|c| c.is_ascii_digit()) {
                at = self.digits(e);
                is_float = true;
            }
        }
        let text: String = self.chars[start..at].iter().collect();
        if !is_float && let Ok(i) = text.parse::<i64>() {
            return Ok((Py::Int(i), at));
        }
        // an integer beyond i64 reads as the float nearest it
        let f: f64 = text
            .parse()
            .map_err(|_| JsonError::Unsupported(format!("number {text}")))?;
        Ok((Py::Float(f), at))
    }

    /// The string whose opening quote sits before `at`; returns it and the index after the closing quote.
    fn string(&self, at: usize) -> Result<(String, usize), JsonError> {
        let begin = at - 1;
        let mut out = String::new();
        let mut i = at;
        loop {
            let Some(c) = self.at(i) else {
                return Err(self.fail("Unterminated string starting at", begin));
            };
            match c {
                '"' => return Ok((out, i + 1)),
                '\\' => {
                    let Some(esc) = self.at(i + 1) else {
                        return Err(self.fail("Unterminated string starting at", begin));
                    };
                    match esc {
                        '"' | '\\' | '/' => out.push(esc),
                        'b' => out.push('\u{8}'),
                        'f' => out.push('\u{c}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let code = self
                                .hex4(i + 2)
                                .ok_or_else(|| self.fail("Invalid \\uXXXX escape", i + 1))?;
                            let mut next = i + 6;
                            let ch = if (0xd800..0xdc00).contains(&code)
                                && self.at(next) == Some('\\')
                                && self.at(next + 1) == Some('u')
                            {
                                let low = self
                                    .hex4(next + 2)
                                    .ok_or_else(|| self.fail("Invalid \\uXXXX escape", next + 1))?;
                                if (0xdc00..0xe000).contains(&low) {
                                    next += 6;
                                    char::from_u32(
                                        0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00),
                                    )
                                } else {
                                    None
                                }
                            } else {
                                char::from_u32(code)
                            };
                            let Some(ch) = ch else {
                                return Err(JsonError::Unsupported(
                                    "a lone surrogate escape in a JSON string".to_owned(),
                                ));
                            };
                            out.push(ch);
                            i = next;
                            continue;
                        }
                        _ => return Err(self.fail("Invalid \\escape", i)),
                    }
                    i += 2;
                }
                c if (c as u32) < 0x20 => {
                    return Err(self.fail("Invalid control character at", i));
                }
                c => {
                    out.push(c);
                    i += 1;
                }
            }
        }
    }

    fn hex4(&self, at: usize) -> Option<u32> {
        let mut code = 0;
        for k in 0..4 {
            code = code * 16 + self.at(at + k)?.to_digit(16)?;
        }
        Some(code)
    }

    fn array(&self, open: usize) -> Step {
        let mut items = Vec::new();
        let mut i = self.skip(open);
        if self.at(i) == Some(']') {
            return Ok((Py::List(items), i + 1));
        }
        loop {
            let (item, end) = self.value(i)?;
            items.push(item);
            i = self.skip(end);
            if self.at(i) == Some(']') {
                return Ok((Py::List(items), i + 1));
            }
            if self.at(i) != Some(',') {
                return Err(self.fail("Expecting ',' delimiter", i));
            }
            let comma = i;
            i = self.skip(i + 1);
            if self.at(i) == Some(']') {
                return Err(self.fail("Illegal trailing comma before end of array", comma));
            }
        }
    }

    fn object(&self, open: usize) -> Step {
        let mut pairs: Vec<(String, Py)> = Vec::new();
        let mut i = self.skip(open);
        if self.at(i) == Some('}') {
            return Ok((Py::Dict(pairs), i + 1));
        }
        loop {
            if self.at(i) != Some('"') {
                return Err(self.fail("Expecting property name enclosed in double quotes", i));
            }
            let (key, end) = self.string(i + 1)?;
            i = self.skip(end);
            if self.at(i) != Some(':') {
                return Err(self.fail("Expecting ':' delimiter", i));
            }
            i = self.skip(i + 1);
            let (value, end) = self.value(i)?;
            match pairs.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = value,
                None => pairs.push((key, value)),
            }
            i = self.skip(end);
            if self.at(i) == Some('}') {
                return Ok((Py::Dict(pairs), i + 1));
            }
            if self.at(i) != Some(',') {
                return Err(self.fail("Expecting ',' delimiter", i));
            }
            let comma = i;
            i = self.skip(i + 1);
            if self.at(i) == Some('}') {
                return Err(self.fail("Illegal trailing comma before end of object", comma));
            }
        }
    }
}

/// `json.loads(text)`.
pub fn loads(text: &str) -> Result<Py, JsonError> {
    let reader = Reader {
        chars: text.chars().collect(),
    };
    if reader.at(0) == Some('\u{feff}') {
        return Err(reader.fail("Unexpected UTF-8 BOM (decode using utf-8-sig)", 0));
    }
    let start = reader.skip(0);
    let (value, end) = reader.value(start)?;
    let end = reader.skip(end);
    if end != reader.chars.len() {
        return Err(reader.fail("Extra data", end));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (document, what CPython 3.14 says) — the table is `json.loads` run over each document.
    const REFUSED: &[(&str, &str)] = &[
        ("", "Expecting value: line 1 column 1 (char 0)"),
        (" ", "Expecting value: line 1 column 2 (char 1)"),
        ("nul", "Expecting value: line 1 column 1 (char 0)"),
        ("nulll", "Extra data: line 1 column 5 (char 4)"),
        ("True", "Expecting value: line 1 column 1 (char 0)"),
        (
            "{",
            "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)",
        ),
        (
            "{\"a\"",
            "Expecting ':' delimiter: line 1 column 5 (char 4)",
        ),
        ("{\"a\":", "Expecting value: line 1 column 6 (char 5)"),
        (
            "{\"a\":1",
            "Expecting ',' delimiter: line 1 column 7 (char 6)",
        ),
        (
            "{\"a\":1,}",
            "Illegal trailing comma before end of object: line 1 column 7 (char 6)",
        ),
        (
            "{\"a\":1,,}",
            "Expecting property name enclosed in double quotes: line 1 column 8 (char 7)",
        ),
        (
            "[1,]",
            "Illegal trailing comma before end of array: line 1 column 3 (char 2)",
        ),
        ("[1 2]", "Expecting ',' delimiter: line 1 column 4 (char 3)"),
        ("[,1]", "Expecting value: line 1 column 2 (char 1)"),
        (
            "\"abc",
            "Unterminated string starting at: line 1 column 1 (char 0)",
        ),
        (
            "\"a\nb\"",
            "Invalid control character at: line 1 column 3 (char 2)",
        ),
        ("\"a\\qb\"", "Invalid \\escape: line 1 column 3 (char 2)"),
        (
            "\"a\\u12\"",
            "Invalid \\uXXXX escape: line 1 column 4 (char 3)",
        ),
        (
            "\"abc\\",
            "Unterminated string starting at: line 1 column 1 (char 0)",
        ),
        (
            "\u{feff}{}",
            "Unexpected UTF-8 BOM (decode using utf-8-sig): line 1 column 1 (char 0)",
        ),
        ("01", "Extra data: line 1 column 2 (char 1)"),
        ("1.", "Extra data: line 1 column 2 (char 1)"),
        ("-", "Expecting value: line 1 column 1 (char 0)"),
        (
            "{\"a\":\"b\"\n,\n\"c\"}",
            "Expecting ':' delimiter: line 3 column 4 (char 14)",
        ),
        (
            "{\n  \"a\": tru\n}",
            "Expecting value: line 2 column 8 (char 9)",
        ),
        ("\u{3000}{}", "Expecting value: line 1 column 1 (char 0)"),
        ("{\"a\":1}\n\n x", "Extra data: line 3 column 2 (char 10)"),
        ("nan", "Expecting value: line 1 column 1 (char 0)"),
    ];

    #[test]
    fn refusals_read_like_json_decode_error() {
        for (doc, want) in REFUSED {
            let said = match loads(doc) {
                Err(JsonError::Decode { text, .. }) => text,
                other => format!("not refused: {other:?}"),
            };
            assert_eq!(&said, want, "{doc:?}");
        }
    }

    #[test]
    fn what_python_reads_is_read() {
        let parsed = loads(
            "{\"a\": NaN, \"b\": [1, 2.5, -Infinity], \"a\": 7, \"c\": \"\\u00e9\\ud83d\\ude00\"}",
        );
        let want = Py::Dict(vec![
            ("a".to_owned(), Py::Int(7)),
            (
                "b".to_owned(),
                Py::List(vec![
                    Py::Int(1),
                    Py::Float(2.5),
                    Py::Float(f64::NEG_INFINITY),
                ]),
            ),
            ("c".to_owned(), Py::str("é😀")),
        ]);
        // a repeated key keeps its place and takes the last value
        assert!(matches!(parsed, Ok(ref got) if *got == want), "{parsed:?}");
    }

    /// Known divergence from CPython, pinned so that a change is a decision: Python keeps
    /// `9223372036854775808` an int, here it reads as the float nearest it.
    #[test]
    fn an_integer_beyond_i64_reads_as_a_float_where_python_keeps_an_int() {
        let parsed = loads("[9223372036854775807, 9223372036854775808, -9223372036854775809]");
        let want = Py::List(vec![
            Py::Int(i64::MAX),
            Py::Float(9_223_372_036_854_775_808.0),
            Py::Float(-9_223_372_036_854_775_808.0),
        ]);
        assert!(matches!(parsed, Ok(ref got) if *got == want), "{parsed:?}");
    }

    /// Known divergence from CPython, pinned so that a change is a decision: `json.loads` keeps a
    /// lone surrogate in a `str` and goes on; here the document is refused (the caller exits 1).
    #[test]
    fn a_lone_surrogate_is_refused_not_mangled() {
        assert!(matches!(
            loads("\"a\\ud800b\""),
            Err(JsonError::Unsupported(_))
        ));
    }
}
