//! What pydantic says when a value does not fit a model — the `str()` of its `ValidationError`.
//!
//! The cards keep that text: a model answer that does not fit `AdvisedInput` is stored word for
//! word as the reason the candidate was dropped, and a malformed event row is refused with it.
//! Only the shapes the card models use are here: a required string (with a minimum length), a
//! list (with a minimum length), a closed set of strings, an integer, a nested model and a union
//! tagged by a field.

use super::py::Py;
use std::fmt::Write as _;

/// The release line pydantic's error pages are filed under (`pydantic.VERSION` 2.14.x).
pub const PYDANTIC_DOCS: &str = "2.14";

/// One entry of a `ValidationError`'s `errors()`.
#[derive(Debug, Clone)]
pub struct FieldError {
    pub loc: Vec<String>,
    pub msg: String,
    pub kind: &'static str,
    pub input: Py,
    /// The input's repr when it is not a JSON value (a keyword-argument dict that holds a model).
    pub shown: Option<String>,
}

impl FieldError {
    pub fn new(loc: &[String], kind: &'static str, msg: impl Into<String>, input: &Py) -> Self {
        Self {
            loc: loc.to_vec(),
            msg: msg.into(),
            kind,
            input: input.clone(),
            shown: None,
        }
    }

    /// The same error, its `input_value=` read from `repr` instead of from the value.
    #[must_use]
    pub fn shown_as(mut self, repr: String) -> Self {
        self.shown = Some(repr);
        self
    }
}

/// `loc` extended by one more step.
pub fn at(loc: &[String], step: impl Into<String>) -> Vec<String> {
    let mut out = loc.to_vec();
    out.push(step.into());
    out
}

/// `pydantic_core`'s `input_value=`: the repr, cut in the middle when it is over 50 bytes.
pub fn truncated_repr(v: &Py) -> String {
    truncated(v.repr())
}

fn truncated(repr: String) -> String {
    if repr.len() <= 50 {
        return repr;
    }
    let mut head = 25;
    while !repr.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = repr.len() - 24;
    while !repr.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}...{}", &repr[..head], &repr[tail..])
}

/// `str(ValidationError)`.
pub fn render(model: &str, errors: &[FieldError]) -> String {
    let count = errors.len();
    let mut text = format!(
        "{count} validation error{} for {model}",
        if count == 1 { "" } else { "s" }
    );
    for e in errors {
        text.push('\n');
        if !e.loc.is_empty() {
            text.push_str(&e.loc.join("."));
            text.push('\n');
        }
        let _ = write!(
            text,
            "  {} [type={}, input_value={}, input_type={}]\n    For further information visit https://errors.pydantic.dev/{PYDANTIC_DOCS}/v/{}",
            e.msg,
            e.kind,
            e.shown
                .clone()
                .map_or_else(|| truncated_repr(&e.input), truncated),
            e.input.type_name(),
            e.kind
        );
    }
    text
}

fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

/// A `str` field with `min_length`.
pub fn string(loc: &[String], v: &Py, min: usize) -> Result<String, FieldError> {
    let Py::Str(s) = v else {
        return Err(FieldError::new(
            loc,
            "string_type",
            "Input should be a valid string",
            v,
        ));
    };
    if s.chars().count() < min {
        return Err(FieldError::new(
            loc,
            "string_too_short",
            format!(
                "String should have at least {min} {}",
                plural(min, "character", "characters")
            ),
            v,
        ));
    }
    Ok(s.clone())
}

/// `Field required` for a key the dict lacks.
pub fn missing(loc: &[String], whole: &Py) -> FieldError {
    FieldError::new(loc, "missing", "Field required", whole)
}

/// An `int` field fed a value already known to be an int.
pub fn int(loc: &[String], v: &Py) -> Result<i64, FieldError> {
    match v {
        Py::Int(i) => Ok(*i),
        other => Err(FieldError::new(
            loc,
            "int_type",
            "Input should be a valid integer",
            other,
        )),
    }
}

/// An `int` field in lax mode: an int, a bool, a float or a text that reads as a whole number.
pub fn int_lax(loc: &[String], v: &Py) -> Result<i64, FieldError> {
    let whole = |f: f64| {
        #[allow(clippy::cast_possible_truncation)]
        (f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e18).then_some(f as i64)
    };
    match v {
        Py::Int(i) => Ok(*i),
        Py::Bool(b) => Ok(i64::from(*b)),
        Py::Float(f) if !f.is_finite() => Err(FieldError::new(
            loc,
            "finite_number",
            "Input should be a finite number",
            v,
        )),
        Py::Float(f) => whole(*f).ok_or_else(|| {
            FieldError::new(
                loc,
                "int_from_float",
                "Input should be a valid integer, got a number with a fractional part",
                v,
            )
        }),
        Py::Str(s) => {
            let text = crate::hook::pyfmt::strip(s);
            text.parse::<i64>()
                .ok()
                .or_else(|| {
                    text.parse::<f64>()
                        .ok()
                        .filter(|_| {
                            text.bytes()
                                .all(|b| b.is_ascii_digit() || b"+-.".contains(&b))
                        })
                        .and_then(whole)
                })
                .ok_or_else(|| {
                    FieldError::new(
                        loc,
                        "int_parsing",
                        "Input should be a valid integer, unable to parse string as an integer",
                        v,
                    )
                })
        }
        other => Err(FieldError::new(
            loc,
            "int_type",
            "Input should be a valid integer",
            other,
        )),
    }
}

/// A `list[str]` field with `min_length`: every item is read, each failure keeps its place.
pub fn string_list(loc: &[String], v: &Py, min: usize) -> Result<Vec<String>, Vec<FieldError>> {
    let Py::List(items) = v else {
        return Err(vec![FieldError::new(
            loc,
            "list_type",
            "Input should be a valid list",
            v,
        )]);
    };
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for (i, item) in items.iter().enumerate() {
        match string(&at(loc, i.to_string()), item, 0) {
            Ok(s) => out.push(s),
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() && out.len() < min {
        errors.push(list_too_short(loc, v, min, out.len()));
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

/// A `Literal["a", "b", "c"]` field.
pub fn literal(loc: &[String], v: &Py, allowed: &[&str]) -> Result<String, FieldError> {
    if let Py::Str(s) = v
        && allowed.contains(&s.as_str())
    {
        return Ok(s.clone());
    }
    let quoted: Vec<String> = allowed.iter().map(|a| format!("'{a}'")).collect();
    let (last, rest) = quoted
        .split_last()
        .map_or(("", &[][..]), |(l, r)| (l.as_str(), r));
    let shown = if rest.is_empty() {
        last.to_owned()
    } else {
        format!("{} or {last}", rest.join(", "))
    };
    Err(FieldError::new(
        loc,
        "literal_error",
        format!("Input should be {shown}"),
        v,
    ))
}

/// `Field(min_length=n)` on a list that has already been read item by item.
pub fn list_too_short(loc: &[String], v: &Py, min: usize, len: usize) -> FieldError {
    FieldError::new(
        loc,
        "too_short",
        format!(
            "List should have at least {min} {} after validation, not {len}",
            plural(min, "item", "items")
        ),
        v,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_inputs_are_cut_in_the_middle_by_bytes() {
        let long = Py::Dict(vec![
            ("kind".to_owned(), Py::str("proposal")),
            ("bottleneck".to_owned(), Py::str("y".repeat(20))),
        ]);
        assert_eq!(
            truncated_repr(&long),
            "{'kind': 'proposal', 'bot... 'yyyyyyyyyyyyyyyyyyyy'}"
        );
        let korean = Py::List(vec![Py::str("가".repeat(16))]);
        assert_eq!(
            truncated_repr(&korean),
            "['가가가가가가가...가가가가가가가']"
        );
        assert_eq!(
            truncated_repr(&Py::List(vec![Py::str("a".repeat(46))])).len(),
            50
        );
    }

    #[test]
    fn one_error_reads_like_pydantic() {
        let errors: Vec<FieldError> = string(&["result".to_owned()], &Py::Int(5), 1)
            .err()
            .into_iter()
            .collect();
        assert_eq!(
            render("AdvisedInput", &errors),
            "1 validation error for AdvisedInput\nresult\n  Input should be a valid string [type=string_type, input_value=5, input_type=int]\n    For further information visit https://errors.pydantic.dev/2.14/v/string_type"
        );
    }
}
