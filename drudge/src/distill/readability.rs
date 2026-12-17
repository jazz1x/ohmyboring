//! Does a note body read? The owner's 「가독성」 complaint (2026-09-30) made countable
//! (`distill/readability.py`); the polish step checks a rewrite against it.

use crate::hook::pyfmt::splitlines;

const WALL_LINE: usize = 300;
const HEADING_MIN_BODY: usize = 400;

/// Non-empty body lines outside ``` fences: a code block's long lines are code, not prose.
fn prose_lines(body: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut fenced = false;
    for line in splitlines(body) {
        if line
            .trim_start_matches(crate::hook::pyfmt::is_py_space)
            .starts_with("```")
        {
            fenced = !fenced;
            continue;
        }
        if !fenced && !crate::hook::pyfmt::strip(line).is_empty() {
            lines.push(line);
        }
    }
    lines
}

/// `body_signals`: which of `wall-line` and `no-heading` the body trips, in that order.
#[must_use]
pub fn body_signals(body: &str) -> Vec<&'static str> {
    let prose = prose_lines(body);
    let mut tripped = Vec::new();
    if prose.iter().any(|l| l.chars().count() > WALL_LINE) {
        tripped.push("wall-line");
    }
    if body.chars().count() > HEADING_MIN_BODY && !prose.iter().any(|l| l.starts_with('#')) {
        tripped.push("no-heading");
    }
    tripped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_line_and_a_headless_body_are_the_two_signals() {
        assert_eq!(body_signals(&"x".repeat(301)), ["wall-line"]);
        let headless = (0..20)
            .map(|_| "word ".repeat(10))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(body_signals(&headless), ["no-heading"]);
        assert_eq!(body_signals("# t\nshort"), Vec::<&str>::new());
    }

    #[test]
    fn a_fenced_long_line_is_code_not_prose() {
        let body = format!("# t\n```\n{}\n```\nok", "y".repeat(500));
        assert_eq!(body_signals(&body), Vec::<&str>::new());
    }
}
