//! A JSON value the way Python holds it after `json.loads` — dicts keep the order they came in,
//! an int is not a float — and the exceptions Python raises when the card's code reads it wrongly.
//!
//! `serde_json::Value` sorts object keys and cannot hold `NaN`; the cards print what they read
//! in error lines and event rows, so what they read needs Python's shape.

use super::Stop;
use crate::hook::pyfmt::{J, is_py_space};
use crate::verdict_window::py_repr;

#[derive(Debug, Clone, PartialEq)]
pub enum Py {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<Py>),
    Dict(Vec<(String, Py)>),
}

/// An exception as Python would raise it: its class and `str(e)`.
#[derive(Debug, Clone)]
pub struct Exc {
    pub name: &'static str,
    pub text: String,
}

impl Exc {
    pub fn new(name: &'static str, text: impl Into<String>) -> Self {
        Self {
            name,
            text: text.into(),
        }
    }

    /// `KeyError(key)`: `str()` of it is the key's repr.
    pub fn key(key: &str) -> Self {
        Self::new("KeyError", py_repr(key))
    }

    /// `v.get(...)` on something that is not a dict.
    pub fn no_get(v: &Py) -> Self {
        Self::new(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", v.type_name()),
        )
    }

    /// What an exception nothing catches does: the run dies with the traceback's last line.
    pub fn crash(self) -> Stop {
        Stop::Crashed(format!("{}: {}", self.name, self.text))
    }

    /// `str(e)` of an exception `main` catches (`ValueError`, `OSError`).
    pub fn refuse(self) -> Stop {
        Stop::Refused(self.text)
    }
}

impl Py {
    pub fn str(s: impl Into<String>) -> Self {
        Self::Str(s.into())
    }

    /// `type(v).__name__`.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::None => "NoneType",
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "str",
            Self::List(_) => "list",
            Self::Dict(_) => "dict",
        }
    }

    pub fn truthy(&self) -> bool {
        match self {
            Self::None => false,
            Self::Bool(b) => *b,
            Self::Int(i) => *i != 0,
            Self::Float(f) => *f != 0.0,
            Self::Str(s) => !s.is_empty(),
            Self::List(l) => !l.is_empty(),
            Self::Dict(d) => !d.is_empty(),
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    /// `repr(v)`.
    pub fn repr(&self) -> String {
        match self {
            Self::None => "None".to_owned(),
            Self::Bool(true) => "True".to_owned(),
            Self::Bool(false) => "False".to_owned(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => float_repr(*f),
            Self::Str(s) => py_repr(s),
            Self::List(l) => format!(
                "[{}]",
                l.iter().map(Self::repr).collect::<Vec<_>>().join(", ")
            ),
            Self::Dict(d) => format!(
                "{{{}}}",
                d.iter()
                    .map(|(k, v)| format!("{}: {}", py_repr(k), v.repr()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// `str(v)` — an f-string's `{v}`.
    pub fn text(&self) -> String {
        match self {
            Self::Str(s) => s.clone(),
            other => other.repr(),
        }
    }

    /// `d.get(key)` on a dict, `None` for a missing key; the `AttributeError` of anything else.
    pub fn get(&self, key: &str) -> Result<Option<&Self>, Exc> {
        match self {
            Self::Dict(d) => Ok(d.iter().find(|(k, _)| k == key).map(|(_, v)| v)),
            other => Err(Exc::no_get(other)),
        }
    }

    /// `d.get(key) or default` for the falsy-means-absent reads: `None` when missing or falsy.
    pub fn get_truthy(&self, key: &str) -> Result<Option<&Self>, Exc> {
        Ok(self.get(key)?.filter(|v| v.truthy()))
    }

    /// `member in v` for a text member: a dict's keys, a list's items, a string's substrings.
    pub fn has_member(&self, member: &str) -> Result<bool, Exc> {
        match self {
            Self::Dict(d) => Ok(d.iter().any(|(k, _)| k == member)),
            Self::List(l) => Ok(l.iter().any(|v| v.as_str() == Some(member))),
            Self::Str(s) => Ok(s.contains(member)),
            other => Err(Exc::new(
                "TypeError",
                format!("argument of type '{}' is not iterable", other.type_name()),
            )),
        }
    }

    /// What `x in a_set` and `{x: …}` ask of `x`: a list or a dict cannot be hashed.
    pub fn hashable(&self) -> Result<(), Exc> {
        match self {
            Self::List(_) | Self::Dict(_) => Err(Exc::new(
                "TypeError",
                format!("unhashable type: '{}'", self.type_name()),
            )),
            _ => Ok(()),
        }
    }

    /// `v[key]` with a string key.
    pub fn item(&self, key: &str) -> Result<&Self, Exc> {
        match self {
            Self::Dict(d) => d
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v)
                .ok_or_else(|| Exc::key(key)),
            Self::List(_) => Err(Exc::new(
                "TypeError",
                "list indices must be integers or slices, not str",
            )),
            Self::Str(_) => Err(Exc::new(
                "TypeError",
                "string indices must be integers, not 'str'",
            )),
            other => Err(Exc::new(
                "TypeError",
                format!("'{}' object is not subscriptable", other.type_name()),
            )),
        }
    }

    /// `v[0]`.
    pub fn first(&self) -> Result<Self, Exc> {
        match self {
            Self::List(l) => l
                .first()
                .cloned()
                .ok_or_else(|| Exc::new("IndexError", "list index out of range")),
            Self::Str(s) => s.chars().next().map_or_else(
                || Err(Exc::new("IndexError", "string index out of range")),
                |c| Ok(Self::Str(c.to_string())),
            ),
            Self::Dict(_) => Err(Exc::new("KeyError", "0")),
            other => Err(Exc::new(
                "TypeError",
                format!("'{}' object is not subscriptable", other.type_name()),
            )),
        }
    }

    /// `for item in v`: a list's items, a string's characters, a dict's keys.
    pub fn iterate(&self) -> Result<Vec<Self>, Exc> {
        match self {
            Self::List(l) => Ok(l.clone()),
            Self::Str(s) => Ok(s.chars().map(|c| Self::Str(c.to_string())).collect()),
            Self::Dict(d) => Ok(d.iter().map(|(k, _)| Self::Str(k.clone())).collect()),
            other => Err(Exc::new(
                "TypeError",
                format!("'{}' object is not iterable", other.type_name()),
            )),
        }
    }

    /// The value as a JSON tree for an event row.
    pub fn to_j(&self) -> J {
        match self {
            Self::None => J::Null,
            Self::Bool(b) => J::Bool(*b),
            Self::Int(i) => J::Int(*i),
            Self::Float(f) => J::Float(*f),
            Self::Str(s) => J::Str(s.clone()),
            Self::List(l) => J::Arr(l.iter().map(Self::to_j).collect()),
            Self::Dict(d) => J::Obj(d.iter().map(|(k, v)| (k.clone(), v.to_j())).collect()),
        }
    }
}

/// `sorted(d)` of a dict's keys, as `{sorted(d)!r}` prints the list.
pub fn sorted_keys_repr(v: &Py) -> String {
    let mut keys: Vec<&str> = match v {
        Py::Dict(d) => d.iter().map(|(k, _)| k.as_str()).collect(),
        _ => Vec::new(),
    };
    keys.sort_unstable();
    format!(
        "[{}]",
        keys.iter()
            .map(|k| py_repr(k))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// `repr(float)`: the shortest digits that read back, in Python's layout.
pub fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "nan".to_owned();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    let sign = if f.is_sign_negative() { "-" } else { "" };
    let sci = format!("{:e}", f.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let point = exp + 1;
    let body = if f == 0.0 {
        "0.0".to_owned()
    } else if !(-3..=16).contains(&point) {
        let (head, tail) = digits.split_at(1);
        let mantissa = if tail.is_empty() {
            head.to_owned()
        } else {
            format!("{head}.{tail}")
        };
        let exp = point - 1;
        format!(
            "{mantissa}e{}{:02}",
            if exp < 0 { '-' } else { '+' },
            exp.abs()
        )
    } else if point <= 0 {
        format!(
            "0.{}{digits}",
            "0".repeat(usize::try_from(-point).unwrap_or(0))
        )
    } else {
        let point = usize::try_from(point).unwrap_or(0);
        if point >= digits.len() {
            format!("{digits}{}.0", "0".repeat(point - digits.len()))
        } else {
            format!("{}.{}", &digits[..point], &digits[point..])
        }
    };
    format!("{sign}{body}")
}

/// `" ".join(s.split())`.
pub fn collapse(s: &str) -> String {
    s.split(is_py_space)
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_print_the_way_python_prints_them() {
        let table = [
            (5.0, "5.0"),
            (6.5, "6.5"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1.5e300, "1.5e+300"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (123.456, "123.456"),
            (-2.5, "-2.5"),
            (0.0, "0.0"),
        ];
        for (f, want) in table {
            assert_eq!(float_repr(f), want, "{f}");
        }
        assert_eq!(float_repr(f64::NAN), "nan");
        assert_eq!(float_repr(f64::NEG_INFINITY), "-inf");
    }

    #[test]
    fn a_dict_prints_in_the_order_it_was_written() {
        let d = Py::Dict(vec![
            ("kind".to_owned(), Py::str("proposal")),
            ("a".to_owned(), Py::Int(1)),
        ]);
        assert_eq!(d.repr(), "{'kind': 'proposal', 'a': 1}");
        assert_eq!(sorted_keys_repr(&d), "['a', 'kind']");
    }
}
