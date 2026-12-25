//! The card row of a split-subjects merge — what the Python door settled after
//! `POST /repairs/split-subjects` (`agents/door/door.py` `_parse_split_post`, `_engine_outcome`,
//! `_settle_unanswered`; `agents/slack/card_view.py` `mark_progress`, `merged_outcome`,
//! `merge_unanswered_outcome`, `reread_failed_outcome`). Pure: rows in, rows out. The Slack calls
//! that carry the result live in `serve::split_settle`.
//!
//! Display languages are ko and en: `config::NoteLang` has no `ja`, so a Japanese card string
//! would be a table nothing can select.

use std::fmt::Write as _;

use serde_json::{Value, json};

use crate::claim_source::is_py_space;
use crate::split_reread::{Merge, Outcome};

/// Where one card row lives: the message and the button idx (`card_types.RowRef`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowRef {
    pub channel: String,
    pub card_ts: String,
    pub idx: i64,
}

/// The row a POST body names. `Ok(None)` when it names none (`row` absent or null).
///
/// # Errors
/// A `row` that is not `{channel: str, card_ts: str, idx: int}`; the text says which field.
pub fn parse_row(body: &Value) -> Result<Option<RowRef>, String> {
    let raw = match body.get("row") {
        None | Some(Value::Null) => return Ok(None),
        Some(raw) => raw,
    };
    let Value::Object(fields) = raw else {
        return Err("row: Input should be a valid dictionary or object".to_owned());
    };
    let text = |key: &str| match fields.get(key) {
        None => Err(format!("row.{key}: Field required")),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("row.{key}: Input should be a valid string")),
    };
    let idx = match fields.get("idx") {
        None => return Err("row.idx: Field required".to_owned()),
        Some(value) => py_int(value).ok_or("row.idx: Input should be a valid integer")?,
    };
    Ok(Some(RowRef {
        channel: text("channel")?,
        card_ts: text("card_ts")?,
        idx,
    }))
}

/// Pydantic's lax `int`: an integer, a bool, a float with no fraction, or a string that reads as
/// one of those (`" 3 "`, `"+3"`, `"3.0"`, `"1_0"`); ASCII digits only.
fn py_int(value: &Value) -> Option<i64> {
    const EXACT: f64 = 9_007_199_254_740_992.0;
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && f.abs() <= EXACT)
                .map(|f| {
                    // whole and within 2^53, so the cast is exact
                    #[allow(clippy::cast_possible_truncation)]
                    let whole = f as i64;
                    whole
                })
        }),
        Value::String(s) => {
            let s = s.trim_matches(is_py_space);
            let (negative, digits) = match s.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, s.strip_prefix('+').unwrap_or(s)),
            };
            let whole = match digits.split_once('.') {
                Some((whole, frac)) if !frac.is_empty() && frac.bytes().all(|b| b == b'0') => whole,
                Some(_) => return None,
                None => digits,
            };
            let ok = !whole.is_empty()
                && !whole.starts_with('_')
                && !whole.ends_with('_')
                && !whole.contains("__")
                && whole.bytes().all(|b| b.is_ascii_digit() || b == b'_');
            let n: i64 = ok.then(|| whole.replace('_', "").parse().ok()).flatten()?;
            Some(if negative { -n } else { n })
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Ko,
    En,
}

impl Lang {
    #[must_use]
    pub fn of(note_lang: crate::config::NoteLang) -> Self {
        match note_lang {
            crate::config::NoteLang::Ko => Self::Ko,
            crate::config::NoteLang::En | crate::config::NoteLang::Auto => Self::En,
        }
    }

    fn pending(self) -> &'static str {
        match self {
            Self::Ko => "⏳ 진행 중…",
            Self::En => "⏳ In progress…",
        }
    }

    fn failed(self, reason: &str) -> String {
        match self {
            Self::Ko => format!("✕ 실패 — {reason}"),
            Self::En => format!("✕ Failed — {reason}"),
        }
    }

    fn merged(self, deleted: u64, reread: u64) -> String {
        match self {
            Self::Ko => format!("✓ 완료 — 합침, 지운 행 {deleted} · 다시 읽은 노트 {reread}"),
            Self::En => format!("✓ Done — merged, {deleted} rows deleted · {reread} notes reread"),
        }
    }

    fn reread_failed(self, error: &str) -> String {
        match self {
            Self::Ko => format!("합침은 반영됐지만 다시 읽기가 실패함 · {error}"),
            Self::En => format!("the merge landed but the reread failed · {error}"),
        }
    }

    fn owner_held(self, held: &[String]) -> String {
        if held.is_empty() {
            return String::new();
        }
        let notes = held
            .iter()
            .map(|path| format!("`{path}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let n = held.len();
        match self {
            Self::Ko => format!(" · 그대로 둔 소유자 노트 {n}: {notes}"),
            Self::En => format!(" · owner notes left as they are {n}: {notes}"),
        }
    }

    fn unanswered(self, reason: &str) -> String {
        match self {
            Self::Ko => {
                format!("✕ 합침 응답 없음 — 행이 이미 지워졌을 수 있음, 개수 모름 · {reason}")
            }
            Self::En => format!(
                "✕ Merge unanswered — rows may already be deleted, count unknown · {reason}"
            ),
        }
    }
}

/// What a row shows (`card_types.Pending | Done | Failed`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardOutcome {
    Pending,
    /// The whole mark the row shows.
    Done(String),
    Failed(String),
}

/// The row mark when nobody told the merge's counts (`merge_unanswered_outcome`): the rows may
/// already be gone, so no count is shown.
#[must_use]
pub fn unanswered(reason: &str, lang: Lang) -> CardOutcome {
    CardOutcome::Done(lang.unanswered(reason))
}

/// What the reread's outcome makes of the merge's row (`door._engine_outcome`).
#[must_use]
pub fn from_reread(merge: &Merge, outcome: &Outcome, lang: Lang) -> CardOutcome {
    match outcome {
        Outcome::Done { .. } => CardOutcome::Done(
            lang.merged(
                merge.deleted_rows.unwrap_or_default(),
                merge.reread_notes.unwrap_or_default(),
            ) + &lang.owner_held(&merge.owner_held),
        ),
        Outcome::Pending => CardOutcome::Pending,
        Outcome::Failed { error } => CardOutcome::Failed(lang.reread_failed(&py_str(error))),
    }
}

/// Python's `str()` of a JSON value as `str.format` writes it: text as is, the rest as its repr.
#[must_use]
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_quote(s),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(k, v)| format!("{}: {}", py_quote(k), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// `repr(str)`: single quotes unless the text holds a `'` and no `"`.
fn py_quote(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() && u32::from(c) < 0x100 => {
                let _ = write!(out, "\\x{:02x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `card_view._mrkdwn_plain`: the text cut to 200 chars on a word boundary, then escaped.
fn mrkdwn_plain(text: &str) -> String {
    const LIMIT: usize = 200;
    let chars: Vec<char> = text.chars().collect();
    let cut = if chars.len() <= LIMIT {
        text.to_owned()
    } else {
        let head = &chars[..LIMIT - 1];
        let on_boundary =
            is_py_space(chars[LIMIT - 1]) || head.last().is_some_and(|c| is_py_space(*c));
        let head: String = head.iter().collect();
        let head = match head.rsplit_once(' ') {
            Some((before, _)) if !on_boundary => before.to_owned(),
            _ => head,
        };
        format!("{}…", head.trim_end_matches(is_py_space))
    };
    cut.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn status_text(outcome: &CardOutcome, lang: Lang) -> String {
    match outcome {
        CardOutcome::Pending => lang.pending().to_owned(),
        CardOutcome::Done(text) => text.clone(),
        CardOutcome::Failed(reason) => lang.failed(&mrkdwn_plain(reason)),
    }
}

fn status_id(idx: i64) -> String {
    format!("card:{idx}:status")
}

fn status_block(idx: i64, outcome: &CardOutcome, lang: Lang) -> Value {
    json!({
        "type": "context",
        "block_id": status_id(idx),
        "elements": [{"type": "mrkdwn", "text": status_text(outcome, lang)}],
    })
}

fn is_row_actions(block: &Value, idx: i64) -> bool {
    let prefix = format!("card:{idx}:");
    block.get("type").and_then(Value::as_str) == Some("actions")
        && block
            .get("elements")
            .and_then(Value::as_array)
            .is_some_and(|elements| {
                elements.iter().any(|el| {
                    el.get("action_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.starts_with(&prefix))
                })
            })
}

fn has_block_id(block: &Value, id: &str) -> bool {
    block.get("block_id").and_then(Value::as_str) == Some(id)
}

/// `card_view._status_instead`: the row's buttons become the status line; an earlier status line
/// of the row goes.
fn status_instead(blocks: &[Value], idx: i64, status: Value) -> Result<Vec<Value>, String> {
    let id = status_id(idx);
    let kept: Vec<&Value> = blocks.iter().filter(|b| !has_block_id(b, &id)).collect();
    if let Some(at) = kept.iter().position(|b| is_row_actions(b, idx)) {
        let mut out: Vec<Value> = kept[..at].iter().map(|b| (*b).clone()).collect();
        out.push(status);
        out.extend(kept[at + 1..].iter().map(|b| (*b).clone()));
        return Ok(out);
    }
    let at = blocks
        .iter()
        .position(|b| has_block_id(b, &id) || is_row_actions(b, idx))
        .ok_or_else(|| format!("row {idx} has no buttons or status to replace"))?;
    let mut out = blocks[..at].to_vec();
    out.push(status);
    out.extend_from_slice(&blocks[at + 1..]);
    Ok(out)
}

/// `card_view._status_above_buttons`: a failure keeps the buttons so the owner can press again.
fn status_above_buttons(blocks: &[Value], idx: i64, status: Value) -> Result<Vec<Value>, String> {
    let id = status_id(idx);
    let kept: Vec<&Value> = blocks.iter().filter(|b| !has_block_id(b, &id)).collect();
    let Some(at) = kept.iter().position(|b| is_row_actions(b, idx)) else {
        return status_instead(blocks, idx, status);
    };
    let mut out: Vec<Value> = kept[..at].iter().map(|b| (*b).clone()).collect();
    out.push(status);
    out.extend(kept[at..].iter().map(|b| (*b).clone()));
    Ok(out)
}

/// The card message's blocks with only row `idx` changed (`card_view.mark_progress`).
///
/// # Errors
/// The row has neither buttons nor a status line left on the card.
pub fn mark_progress(
    blocks: &[Value],
    idx: i64,
    outcome: &CardOutcome,
    lang: Lang,
) -> Result<Vec<Value>, String> {
    let status = status_block(idx, outcome, lang);
    match outcome {
        CardOutcome::Failed(_) => status_above_buttons(blocks, idx, status),
        CardOutcome::Pending | CardOutcome::Done(_) => status_instead(blocks, idx, status),
    }
}

/// The card message's blocks after `outcome` shows on `row`, from the message as Slack holds it
/// now (`door._row_after`).
///
/// # Errors
/// `card_ts` is not in `messages`, or the row is gone from the card.
pub fn row_after(
    messages: &[Value],
    row: &RowRef,
    outcome: &CardOutcome,
    lang: Lang,
) -> Result<Vec<Value>, String> {
    let message = messages
        .iter()
        .find(|m| m.get("ts").and_then(Value::as_str) == Some(row.card_ts.as_str()))
        .ok_or_else(|| format!("message {} not in the history read", row.card_ts))?;
    let blocks = message
        .get("blocks")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    mark_progress(blocks, row.idx, outcome, lang)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const GOLDEN: &str = include_str!("../tests/fixtures/split_settle_python.json");

    fn golden() -> Value {
        serde_json::from_str(GOLDEN).unwrap()
    }

    fn lang(case: &Value) -> Lang {
        match case["lang"].as_str().unwrap() {
            "ko" => Lang::Ko,
            _ => Lang::En,
        }
    }

    /// Every outcome the door's `_engine_outcome` / `merge_unanswered_outcome` made of a row, on
    /// each card state and in both languages, is the same blocks here.
    #[test]
    fn the_row_blocks_are_the_python_blocks_for_every_outcome() {
        let golden = golden();
        let cases = golden["outcomes"].as_array().unwrap();
        let mut wrong = Vec::new();
        for case in cases {
            let card = golden["cards"][case["card"].as_str().unwrap()]
                .as_array()
                .unwrap();
            let lang = lang(case);
            let outcome = if let Some(reason) = case["unanswered"].as_str() {
                unanswered(reason, lang)
            } else {
                let merge = &case["merge"];
                let merge = Merge {
                    subject: merge["subject"].as_str().unwrap().to_owned(),
                    deleted_rows: merge["deleted_rows"].as_u64(),
                    reread_notes: merge["reread_notes"].as_u64(),
                    owner_held: merge["owner_held"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| p.as_str().unwrap().to_owned())
                        .collect(),
                };
                let answer = &case["answer"];
                let outcome = match answer["outcome"].as_str().unwrap() {
                    "done" => Outcome::Done {
                        remaining_variants: 1,
                    },
                    "pending" => Outcome::Pending,
                    _ => Outcome::Failed {
                        error: answer["error"].clone(),
                    },
                };
                from_reread(&merge, &outcome, lang)
            };
            let got = match mark_progress(card, 0, &outcome, lang) {
                Ok(blocks) => Value::Array(blocks),
                Err(reason) => json!({"rejected": reason}),
            };
            if got != case["blocks"] {
                wrong.push(format!(
                    "{} {lang:?}: {got}\n  want {}",
                    case["answer"], case["blocks"]
                ));
            }
        }
        assert!(
            wrong.is_empty(),
            "{} of {} differ:\n{}",
            wrong.len(),
            cases.len(),
            wrong.join("\n")
        );
        eprintln!("PASS split_card outcomes {} cases", cases.len());
    }

    /// The row check accepts and refuses what pydantic's `RowRef` did.
    #[test]
    fn the_row_check_is_the_pydantic_row_check() {
        let golden = golden();
        let probes = golden["rows"].as_array().unwrap();
        let mut wrong = Vec::new();
        for probe in probes {
            let got = parse_row(&json!({"row": probe["row"]})).ok().flatten();
            let want = probe["ok"].as_object().map(|ok| RowRef {
                channel: ok["channel"].as_str().unwrap().to_owned(),
                card_ts: ok["card_ts"].as_str().unwrap().to_owned(),
                idx: ok["idx"].as_i64().unwrap(),
            });
            if got != want {
                wrong.push(format!("{}: got {got:?} want {want:?}", probe["row"]));
            }
        }
        assert!(
            wrong.is_empty(),
            "{} of {} differ:\n{}",
            wrong.len(),
            probes.len(),
            wrong.join("\n")
        );
        eprintln!("PASS split_card rows {} probes", probes.len());
    }
}
