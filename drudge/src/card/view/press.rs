//! What a button press does to a posted card (`card_view`'s second half): the pressed row's
//! blocks swapped for their progress or judged form, the 💬 modal, the 「[더보기]」 line and the
//! next page of a lane.
//!
//! Every function takes the card as Slack holds it (blocks the way they were sent, keys in the
//! order Slack wrote them) and gives the new blocks back, or the reason it will not touch them —
//! a refusal is a value, never a panic: a card that is not the one the press names is left alone.

// `lane` and `lang` are the two words the Python this ports uses for these arguments.
#![allow(clippy::similar_names)]

use super::rows::{
    Ctx, advice_row_value, lane_header, overflow_block, proposal_row, repair_row, repair_row_value,
    review_row, review_row_value, sample_row_value, samples_header_block, works_once,
};
use super::text::mrkdwn_plain;
use super::{
    BLOCK_LIMIT, CARD_CHARS_BUDGET, CardRow, REVIEW_TEXT_MAX, TEXT_MAX_STEPS, card_chars,
    left_out_row,
};
use crate::card::Stop;
use crate::card::config::NoteLink;
use crate::card::i18n::{Strings, fill, labels, strings};
use crate::card::press::types::{
    COMMENT_ACTION_ID, COMMENT_BLOCK_ID, COMMENT_CALLBACK_ID, COMMENT_MAX_CHARS, Lane,
    MORE_ACTION_PREFIX, Outcome, Press, RepairResult,
};
use crate::card::py::Py;
use crate::card::types::{
    Evidence, Pairs, Proposal, Repair, RepairJudgment, RepairKind, Review, SealedValue, ValuePair,
};
use crate::hook::pyfmt::{J, collapse, rstrip};
use chrono::{DateTime, Duration, Utc};

/// The `Rejected` reason text a refusal carries.
pub type Refusal = String;

fn get<'a>(j: &'a J, name: &str) -> Option<&'a J> {
    match j {
        J::Obj(pairs) => pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v),
        _ => None,
    }
}

fn text(j: &J) -> Option<&str> {
    match j {
        J::Str(s) => Some(s),
        _ => None,
    }
}

fn block_type(block: &J) -> Option<&str> {
    get(block, "type").and_then(text)
}

fn block_id(block: &J) -> Option<&str> {
    get(block, "block_id").and_then(text)
}

fn elements(block: &J) -> &[J] {
    match get(block, "elements") {
        Some(J::Arr(items)) => items,
        _ => &[],
    }
}

fn with_field(block: &J, name: &str, value: &J) -> J {
    match block {
        J::Obj(pairs) => J::Obj(
            pairs
                .iter()
                .map(|(k, v)| {
                    if k == name {
                        (k.clone(), value.clone())
                    } else {
                        (k.clone(), v.clone())
                    }
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn action_id_starts(el: &J, prefix: &str) -> bool {
    get(el, "action_id")
        .and_then(text)
        .is_some_and(|id| id.starts_with(prefix))
}

fn is_row_actions(block: &J, idx: i64) -> bool {
    let prefix = format!("card:{idx}:");
    block_type(block) == Some("actions")
        && elements(block)
            .iter()
            .any(|el| matches!(el, J::Obj(_)) && action_id_starts(el, &prefix))
}

fn carousel_buttons(block: &J) -> Vec<&J> {
    if block_type(block) != Some("carousel") {
        return Vec::new();
    }
    elements(block)
        .iter()
        .flat_map(|card| match get(card, "actions") {
            Some(J::Arr(buttons)) => buttons.iter().collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect()
}

fn is_row_carousel(block: &J, idx: i64) -> bool {
    let prefix = format!("card:{idx}:");
    carousel_buttons(block)
        .into_iter()
        .any(|el| action_id_starts(el, &prefix))
}

fn without_card_buttons(block: &J) -> J {
    let cards = elements(block)
        .iter()
        .map(|card| match card {
            J::Obj(pairs) => J::Obj(
                pairs
                    .iter()
                    .filter(|(k, _)| k != "actions")
                    .cloned()
                    .collect(),
            ),
            other => other.clone(),
        })
        .collect();
    with_field(block, "elements", &J::Arr(cards))
}

fn status_id(idx: i64) -> String {
    format!("card:{idx}:status")
}

fn is_row_block(block: &J, idx: i64) -> bool {
    block_id(block) == Some(status_id(idx).as_str())
        || is_row_actions(block, idx)
        || is_row_carousel(block, idx)
}

fn context_block(block_id: Option<&str>, line: &str) -> J {
    let mut fields = vec![("type".to_owned(), J::str("context"))];
    if let Some(id) = block_id {
        fields.push(("block_id".to_owned(), J::str(id)));
    }
    fields.push((
        "elements".to_owned(),
        J::Arr(vec![J::obj([
            ("type", J::str("mrkdwn")),
            ("text", J::str(line)),
        ])]),
    ));
    J::Obj(fields)
}

fn owner_held_suffix(held: &[String], s: &Strings) -> String {
    if held.is_empty() {
        return String::new();
    }
    let notes = held
        .iter()
        .map(|path| format!("`{path}`"))
        .collect::<Vec<_>>()
        .join(", ");
    fill(
        s.repair_owner_held,
        &[("n", &held.len().to_string()), ("notes", &notes)],
    )
}

/// `status_text`: the one line a row's outcome reads as.
pub fn status_text(outcome: &Outcome, s: &Strings) -> String {
    match outcome {
        Outcome::Pending => s.progress_pending.to_owned(),
        Outcome::Done(line) => line.clone(),
        Outcome::Failed(reason) => fill(
            s.progress_failed,
            &[("reason", &mrkdwn_plain(reason, REVIEW_TEXT_MAX))],
        ),
        Outcome::Received(head) => fill(s.comment_received, &[("head", head)]),
        Outcome::Unfinished(reason) => fill(
            s.progress_unfinished,
            &[("reason", &mrkdwn_plain(reason, REVIEW_TEXT_MAX))],
        ),
    }
}

fn status_block(idx: i64, outcome: &Outcome, s: &Strings) -> J {
    context_block(Some(&status_id(idx)), &status_text(outcome, s))
}

fn verdict_word(s: &Strings, choice: &str) -> Result<&'static str, Refusal> {
    match choice {
        "do" => Ok(s.verdict_do),
        "defer" => Ok(s.verdict_defer),
        "drop" => Ok(s.verdict_drop),
        other => Err(format!("no verdict word for {other}")),
    }
}

fn repair_verdict_block(
    choice: &str,
    user: &str,
    result: Option<&RepairResult>,
    s: &Strings,
) -> Result<J, Refusal> {
    let _ = user;
    let line = match (choice, result) {
        (
            "do",
            Some(RepairResult::Done {
                kind: RepairKind::Concept,
                rewritten_notes,
                reread_notes,
                owner_held,
                ..
            }),
        ) => {
            fill(
                s.repair_verdict_done_concept,
                &[
                    ("rewritten", &rewritten_notes.unwrap_or(0).to_string()),
                    ("reread", &reread_notes.to_string()),
                ],
            ) + &owner_held_suffix(owner_held, s)
        }
        (
            "do",
            Some(RepairResult::Done {
                deleted_rows,
                reread_notes,
                owner_held,
                ..
            }),
        ) => {
            fill(
                s.repair_verdict_done,
                &[
                    ("deleted", &deleted_rows.to_string()),
                    ("reread", &reread_notes.to_string()),
                ],
            ) + &owner_held_suffix(owner_held, s)
        }
        (
            "do",
            Some(RepairResult::Failed {
                deleted_rows,
                reread_notes,
                reason,
                owner_held,
            }),
        ) => {
            fill(
                s.repair_verdict_failed,
                &[
                    ("deleted", &deleted_rows.to_string()),
                    ("reread", &reread_notes.to_string()),
                    ("reason", reason),
                ],
            ) + &owner_held_suffix(owner_held, s)
        }
        ("do", Some(RepairResult::Unanswered { reason })) => {
            fill(s.repair_verdict_unanswered, &[("reason", reason)])
        }
        _ => verdict_word(s, choice)?.to_owned(),
    };
    Ok(context_block(None, &line))
}

fn review_verdict_block(choice: &str, kind: &str, s: &Strings) -> J {
    let line = match choice {
        "do" => s.review_verdict_agree.to_owned(),
        "delegate" => s.review_verdict_delegate.to_owned(),
        "defer" => s.review_verdict_defer.to_owned(),
        _ => {
            let flipped = if kind == "used" {
                s.review_kind_contested
            } else {
                s.review_kind_used
            };
            fill(s.review_verdict_flip, &[("kind", flipped)])
        }
    };
    context_block(None, &line)
}

/// `mark_pressed`: the posted card's blocks with the pressed row drawn as its judged block.
pub fn mark_pressed(
    blocks: &[J],
    press: &Press,
    lang: &str,
    repair_result: Option<&RepairResult>,
) -> Result<Vec<J>, Refusal> {
    let s = strings(lang);
    let idx = press.key.idx;
    let choice = press.key.choice.as_str();
    let mut out: Vec<J> = blocks.to_vec();
    let prefix = format!("card:{idx}:");
    for i in 0..out.len() {
        if block_type(&out[i]) != Some("actions") {
            continue;
        }
        if !elements(&out[i])
            .iter()
            .any(|el| matches!(el, J::Obj(_)) && action_id_starts(el, &prefix))
        {
            continue;
        }
        out[i] = match &press.lane {
            Lane::Repair { .. } => repair_verdict_block(choice, &press.key.user, repair_result, s)?,
            Lane::Review { kind, .. } => review_verdict_block(choice, kind, s),
            Lane::Advice { .. } => context_block(
                None,
                &format!("{} — <@{}>", verdict_word(s, choice)?, press.key.user),
            ),
        };
        return Ok(out
            .iter()
            .map(|b| {
                if is_row_carousel(b, idx) {
                    without_card_buttons(b)
                } else {
                    b.clone()
                }
            })
            .collect());
    }
    Err(format!("row {idx} is not pressable"))
}

/// A status line without its leading emoji, however Slack spells it (the character, glued to the
/// words or not, or `:name:` on a re-read), with its white space collapsed and its ellipsis (`…`
/// or three dots) written one way.
fn without_leading_emoji(line: &str) -> String {
    let mut rest = line.trim_start();
    loop {
        let colon_name = rest.strip_prefix(':').and_then(|r| {
            let end = r.find(':')?;
            let name = &r[..end];
            (!name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_+-".contains(c)))
            .then(|| &r[end + 1..])
        });
        if let Some(after) = colon_name {
            rest = after.trim_start();
        } else if let Some(c) = rest
            .chars()
            .next()
            .filter(|c| !c.is_alphanumeric() && !c.is_whitespace() && *c != '…')
        {
            rest = rest[c.len_utf8()..].trim_start();
        } else {
            break;
        }
    }
    rest.replace('…', "...")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Does the card show row `idx` as 「진행 중」, the line a press draws first and a dead press leaves?
/// The line is told by its words, in any of the languages, not by the emoji's spelling.
#[must_use]
pub fn row_is_pending(blocks: &[J], idx: i64) -> bool {
    let wanted: Vec<String> = ["ko", "en", "ja"]
        .iter()
        .map(|l| without_leading_emoji(strings(l).progress_pending))
        .collect();
    let id = status_id(idx);
    blocks.iter().any(|b| {
        block_id(b) == Some(id.as_str())
            && elements(b).iter().any(|el| {
                get(el, "text")
                    .and_then(text)
                    .is_some_and(|t| wanted.contains(&without_leading_emoji(t)))
            })
    })
}

/// `row_progress`: row `idx`'s own blocks once `outcome` shows — the status line alone, or, for a
/// failure or a received comment, above the buttons so the owner can press again.
pub fn row_progress(
    blocks: &[J],
    idx: i64,
    outcome: &Outcome,
    lang: &str,
) -> Result<Vec<J>, Refusal> {
    let actions = blocks.iter().find(|b| is_row_actions(b, idx));
    let carousel = blocks.iter().find(|b| is_row_carousel(b, idx));
    if actions.is_none() && carousel.is_none() && !blocks.iter().any(|b| is_row_block(b, idx)) {
        return Err(format!("row {idx} has no buttons or status to replace"));
    }
    let status = status_block(idx, outcome, strings(lang));
    if let (Outcome::Failed(_) | Outcome::Received(_) | Outcome::Unfinished(_), Some(actions)) =
        (outcome, actions)
    {
        let mut out: Vec<J> = carousel.into_iter().cloned().collect();
        out.push(status);
        out.push(actions.clone());
        return Ok(out);
    }
    let mut out: Vec<J> = carousel.map(without_card_buttons).into_iter().collect();
    out.push(status);
    Ok(out)
}

fn pressed_label(blocks: &[J], idx: i64, choice: &str) -> Result<String, Refusal> {
    let action_id = format!("card:{idx}:{choice}");
    let found = blocks.iter().find_map(|block| {
        let buttons: Vec<&J> = if block_type(block) == Some("actions") {
            elements(block).iter().collect()
        } else {
            carousel_buttons(block)
        };
        buttons
            .into_iter()
            .filter(|el| matches!(el, J::Obj(_)))
            .find(|el| get(el, "action_id").and_then(text) == Some(action_id.as_str()))
    });
    found
        .and_then(|b| get(b, "text"))
        .and_then(|t| get(t, "text"))
        .and_then(text)
        .map(str::to_owned)
        .ok_or_else(|| format!("row {idx} is not pressable"))
}

/// `row_pressed`: the pressed row's block alone, in place of its buttons.
pub fn row_pressed(
    blocks: &[J],
    press: &Press,
    lang: &str,
    repair_result: Option<&RepairResult>,
    at: DateTime<Utc>,
) -> Result<Vec<J>, Refusal> {
    let marked = mark_pressed(blocks, press, lang, repair_result)?;
    let idx = press.key.idx;
    let Some(carousel) = blocks.iter().find(|b| is_row_carousel(b, idx)) else {
        let at_row = blocks
            .iter()
            .position(|b| is_row_actions(b, idx))
            .ok_or_else(|| format!("row {idx} is not pressable"))?;
        return Ok(vec![marked[at_row].clone()]);
    };
    let label = pressed_label(blocks, idx, &press.key.choice)?;
    let kst = (at + Duration::hours(9)).format("%H:%M").to_string();
    let line = fill(
        strings(lang).pressed_line,
        &[
            ("name", &format!("<@{}>", press.key.user)),
            ("label", &label),
            ("time", &kst),
        ],
    );
    Ok(vec![
        without_card_buttons(carousel),
        status_block(idx, &Outcome::Done(line), strings(lang)),
    ])
}

/// `replace_row`: `current` with row `idx`'s blocks swapped for `segment`; every other row stays
/// as Slack holds it now.
pub fn replace_row(current: &[J], idx: i64, segment: &[J]) -> Result<Vec<J>, Refusal> {
    let positions: Vec<usize> = current
        .iter()
        .enumerate()
        .filter(|(_, b)| is_row_block(b, idx))
        .map(|(i, _)| i)
        .collect();
    let Some(&at) = positions.first() else {
        return Err(format!("row {idx} is not on the card any more"));
    };
    let kept: Vec<&J> = current
        .iter()
        .enumerate()
        .filter(|(i, _)| !positions.contains(i))
        .map(|(_, b)| b)
        .collect();
    let mut out: Vec<J> = kept[..at].iter().map(|b| (*b).clone()).collect();
    out.extend(segment.iter().cloned());
    out.extend(kept[at..].iter().map(|b| (*b).clone()));
    Ok(out)
}

/// How much of a comment the 받았어요 line quotes.
const COMMENT_HEAD_CHARS: usize = 30;

/// `received_outcome`: a comment's first characters on one line, mrkdwn-escaped.
pub fn received_outcome(comment: &str) -> Outcome {
    let one_line = collapse(comment);
    let cut: String = one_line.chars().take(COMMENT_HEAD_CHARS).collect();
    let head = rstrip(&cut)
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let more = if one_line.chars().count() > COMMENT_HEAD_CHARS {
        "…"
    } else {
        ""
    };
    Outcome::Received(format!("{head}{more}"))
}

/// `comment_modal`: one multi-line input, the row's key as `private_metadata`.
pub fn comment_modal(metadata: &str, lang: &str) -> J {
    let s = strings(lang);
    let plain = |t: &str| J::obj([("type", J::str("plain_text")), ("text", J::str(t))]);
    J::obj([
        ("type", J::str("modal")),
        ("callback_id", J::str(COMMENT_CALLBACK_ID)),
        ("private_metadata", J::str(metadata)),
        ("title", plain(s.comment_modal_title)),
        ("submit", plain(s.comment_modal_submit)),
        ("close", plain(s.comment_modal_close)),
        (
            "blocks",
            J::Arr(vec![J::obj([
                ("type", J::str("input")),
                ("block_id", J::str(COMMENT_BLOCK_ID)),
                ("label", plain(s.comment_modal_label)),
                (
                    "element",
                    J::obj([
                        ("type", J::str("plain_text_input")),
                        ("action_id", J::str(COMMENT_ACTION_ID)),
                        ("multiline", J::Bool(true)),
                        (
                            "max_length",
                            J::Int(i64::try_from(COMMENT_MAX_CHARS).unwrap_or(i64::MAX)),
                        ),
                    ]),
                ),
            ])]),
        ),
    ])
}

fn more_id(lane: &str) -> String {
    format!("{MORE_ACTION_PREFIX}{lane}")
}

/// What a lane's 「[더보기]」 line is settled to.
pub enum MoreOutcome {
    Sent(i64),
    Failed(String),
}

/// `more_progress`: the lane's [더보기] line settled — sent turns it into 「↓ 이어서 보냈어요」, a
/// failure puts its reason above the line and keeps the button.
pub fn more_progress(
    blocks: &[J],
    lane: &str,
    outcome: &MoreOutcome,
    lang: &str,
) -> Result<Vec<J>, Refusal> {
    let s = strings(lang);
    let status_of = format!("{}:status", more_id(lane));
    let kept: Vec<&J> = blocks
        .iter()
        .filter(|b| block_id(b) != Some(status_of.as_str()))
        .collect();
    let want = more_id(lane);
    let Some(at) = kept.iter().position(|b| block_id(b) == Some(want.as_str())) else {
        return Err(format!("lane {lane} has no more line"));
    };
    let before = kept[..at].iter().map(|b| (*b).clone());
    match outcome {
        MoreOutcome::Sent(n) => Ok(before
            .chain([context_block(
                Some(&want),
                &fill(s.more_sent, &[("n", &n.to_string())]),
            )])
            .chain(kept[at + 1..].iter().map(|b| (*b).clone()))
            .collect()),
        MoreOutcome::Failed(reason) => {
            if block_type(kept[at]) != Some("section") {
                return Err(format!("lane {lane} was already continued"));
            }
            let status = context_block(
                Some(&status_of),
                &fill(
                    s.progress_failed,
                    &[("reason", &mrkdwn_plain(reason, REVIEW_TEXT_MAX))],
                ),
            );
            Ok(before
                .chain([status])
                .chain(kept[at..].iter().map(|b| (*b).clone()))
                .collect())
        }
    }
}

// ───────────────────────── the next page of a lane ─────────────────────────

/// One left-out row as a page draws it.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Repair(Repair),
    Advice(Proposal, Pairs),
    /// A review row, or a 확인용 표본 row on the `sample` lane.
    Review(Review, Pairs),
}

#[derive(Debug, Clone, PartialEq)]
pub struct PageRow {
    pub idx: i64,
    pub pos: i64,
    pub total: i64,
    pub item: Item,
}

#[derive(Debug)]
pub struct Page {
    pub blocks: Vec<J>,
    pub shown: Vec<PageRow>,
    pub rows: Vec<CardRow>,
}

fn int_of(py: &Py, key: &str) -> Result<i64, Refusal> {
    match py.get(key).map_err(|e| e.text)? {
        Some(Py::Int(i)) => Ok(*i),
        #[allow(clippy::cast_possible_truncation)]
        Some(Py::Float(f)) if f.fract() == 0.0 => Ok(*f as i64),
        Some(Py::Str(s)) => s
            .trim()
            .parse()
            .map_err(|_| format!("{key} is not a number")),
        _ => Err(format!("{key} is not a number")),
    }
}

fn opt_int(py: &Py, key: &str) -> Result<Option<i64>, Refusal> {
    match py.get(key).map_err(|e| e.text)? {
        None | Some(Py::None) => Ok(None),
        Some(_) => int_of(py, key).map(Some),
    }
}

fn string_of(py: &Py, key: &str) -> Result<String, Refusal> {
    match py.get(key).map_err(|e| e.text)? {
        Some(Py::Str(s)) => Ok(s.clone()),
        _ => Err(format!("{key} is not a string")),
    }
}

fn string_or(py: &Py, key: &str, default: &str) -> Result<String, Refusal> {
    match py.get(key).map_err(|e| e.text)? {
        None => Ok(default.to_owned()),
        Some(Py::Str(s)) => Ok(s.clone()),
        Some(_) => Err(format!("{key} is not a string")),
    }
}

fn strings_of(py: &Py, key: &str) -> Result<Vec<String>, Refusal> {
    match py.get(key).map_err(|e| e.text)? {
        None => Ok(Vec::new()),
        Some(Py::List(items)) => items
            .iter()
            .map(|v| match v {
                Py::Str(s) => Ok(s.clone()),
                _ => Err(format!("{key} holds a non-string")),
            })
            .collect(),
        Some(_) => Err(format!("{key} is not a list")),
    }
}

fn pairs_of(py: &Py) -> Result<Pairs, Refusal> {
    if matches!(
        py.get("pairs_unread").map_err(|e| e.text)?,
        Some(Py::Bool(true))
    ) {
        return Ok(Pairs::Unread);
    }
    let Some(Py::List(items)) = py.get("pairs").map_err(|e| e.text)? else {
        return Ok(Pairs::Found(Vec::new()));
    };
    let mut found = Vec::new();
    for item in items {
        let prior = match item.get("prior").map_err(|e| e.text)? {
            None | Some(Py::None) => None,
            Some(sealed) => Some(SealedValue {
                value: string_of(sealed, "value")?,
                note: string_of(sealed, "note")?,
                superseded_at: string_of(sealed, "superseded_at")?,
            }),
        };
        found.push(ValuePair {
            subject: string_of(item, "subject")?,
            predicate: string_of(item, "predicate")?,
            value: string_of(item, "value")?,
            prior,
        });
    }
    Ok(Pairs::Found(found))
}

fn proposal_of(py: &Py) -> Result<(Proposal, Pairs), Refusal> {
    let mut evidence = Vec::new();
    if let Some(Py::List(items)) = py.get("evidence").map_err(|e| e.text)? {
        for e in items {
            evidence.push(Evidence {
                note: string_of(e, "note")?,
                quote: string_of(e, "quote")?,
                line: int_of(e, "line")?,
                superseded_by: strings_of(e, "superseded_by")?,
            });
        }
    }
    Ok((
        Proposal {
            subject: string_of(py, "subject")?,
            note: string_of(py, "note")?,
            project: string_or(py, "project", "")?,
            register: string_of(py, "register")?,
            bottleneck: string_of(py, "bottleneck")?,
            advice: string_of(py, "advice")?,
            evidence,
        },
        pairs_of(py)?,
    ))
}

fn review_of(py: &Py) -> Result<(Review, Pairs), Refusal> {
    let kind = string_of(py, "kind")?;
    if kind != "used" && kind != "contested" {
        return Err(format!("kind {kind:?} is not used or contested"));
    }
    Ok((
        Review {
            session_id: string_of(py, "session_id")?,
            note: string_of(py, "note")?,
            kind,
            at: string_of(py, "at")?,
            note_title: string_or(py, "note_title", "")?,
            work: string_or(py, "work", "")?,
            sessions: strings_of(py, "sessions")?,
            works: strings_of(py, "works")?,
            reason: string_or(py, "reason", "")?,
        },
        pairs_of(py)?,
    ))
}

fn repair_of(py: &Py) -> Result<Repair, Refusal> {
    let judgment = match py.get("judgment").map_err(|e| e.text)? {
        None | Some(Py::None) => None,
        Some(j) => Some(RepairJudgment {
            verdict: string_of(j, "verdict")?,
            reason: string_of(j, "reason")?,
            variants: strings_of(j, "variants")?,
        }),
    };
    let kind = match string_or(py, "kind", "subject")?.as_str() {
        "subject" => RepairKind::Subject,
        "concept" => RepairKind::Concept,
        "concept-plural" => RepairKind::ConceptPlural,
        other => {
            return Err(format!(
                "kind {other:?} is not subject, concept or concept-plural"
            ));
        }
    };
    // only the batch row's dump carries `examples`
    let examples = if kind == RepairKind::ConceptPlural {
        strings_of(py, "examples")?
    } else {
        Vec::new()
    };
    let variants = strings_of(py, "variants")?;
    if variants.len() < 2 {
        return Err("variants has fewer than 2 items".to_owned());
    }
    Ok(Repair {
        subject: string_of(py, "subject")?,
        variants,
        rows: int_of(py, "rows")?,
        notes: int_of(py, "notes")?,
        change_rows: opt_int(py, "change_rows")?,
        change_notes: opt_int(py, "change_notes")?,
        judgment,
        kind,
        examples,
    })
}

/// `page_rows`: the left-out rows' `detail` values (with their idx) back as page rows. A detail
/// that does not rebuild is refused, never skipped — a page missing a row would hide it again.
pub fn page_rows(lane: &str, details: &[(i64, Py)]) -> Result<Vec<PageRow>, Refusal> {
    let mut out = Vec::new();
    for (idx, detail) in details {
        let rebuilt = (|| -> Result<PageRow, Refusal> {
            let item = detail.item("item").map_err(|e| e.text)?;
            Ok(PageRow {
                idx: *idx,
                pos: int_of(detail, "pos")?,
                total: int_of(detail, "total")?,
                item: match lane {
                    "repair" => Item::Repair(repair_of(item)?),
                    "advice" => {
                        let (p, pairs) = proposal_of(item)?;
                        Item::Advice(p, pairs)
                    }
                    "review" | "sample" => {
                        let (r, pairs) = review_of(item)?;
                        Item::Review(r, pairs)
                    }
                    other => return Err(format!("no such lane {other:?}")),
                },
            })
        })();
        out.push(rebuilt.map_err(|e| format!("{lane} row {idx} does not rebuild: {e}"))?);
    }
    Ok(out)
}

/// `page_title`: the lane's own title, a page's header block and the text its message notifies with.
pub fn page_title(lane: &str, lang: &str) -> Result<&'static str, Refusal> {
    let s = strings(lang);
    match lane {
        "repair" => Ok(s.todo_header),
        "advice" => Ok(s.advice_header),
        "review" => Ok(s.review_header),
        "sample" => Ok(s.sample_header),
        other => Err(format!("no such lane {other:?}")),
    }
}

fn stop_text(stop: Stop) -> String {
    match stop {
        Stop::Refused(why) | Stop::Crashed(why) => why,
    }
}

fn lane_static(lane: &str) -> &'static str {
    match lane {
        "repair" => "repair",
        "advice" => "advice",
        "review" => "review",
        _ => "sample",
    }
}

fn reviews_of(rows: &[PageRow]) -> Vec<Review> {
    rows.iter()
        .filter_map(|r| match &r.item {
            Item::Review(review, _) => Some(review.clone()),
            _ => None,
        })
        .collect()
}

fn page_row_blocks(
    lane: &str,
    row: &PageRow,
    ctx: &Ctx,
    text_max: usize,
    show_work: bool,
) -> Result<Vec<J>, Refusal> {
    let slot = |n: i64| usize::try_from(n).unwrap_or(0);
    match (lane, &row.item) {
        ("repair", Item::Repair(r)) => {
            Ok(repair_row(slot(row.idx), slot(row.total), r, ctx.strings))
        }
        ("advice", Item::Advice(p, pairs)) => {
            proposal_row(ctx, slot(row.pos), slot(row.total), p, row.idx, pairs).map_err(stop_text)
        }
        ("review", Item::Review(r, pairs)) => {
            review_row(ctx, row.idx, r, text_max, false, show_work, pairs).map_err(stop_text)
        }
        ("sample", Item::Review(r, pairs)) => {
            review_row(ctx, row.idx, r, text_max, true, show_work, pairs).map_err(stop_text)
        }
        (other, _) => Err(format!("no such lane {other:?}")),
    }
}

fn page_card_rows(
    lane: &str,
    shown: &[PageRow],
    left: &[PageRow],
) -> Result<Vec<CardRow>, Refusal> {
    let value = |row: &PageRow| -> Result<J, Refusal> {
        match &row.item {
            Item::Repair(r) => repair_row_value(r),
            Item::Advice(p, _) => advice_row_value(p),
            Item::Review(r, _) if lane == "sample" => sample_row_value(r),
            Item::Review(r, _) => review_row_value(r),
        }
        .map_err(stop_text)
    };
    let mut out = Vec::new();
    if lane == "repair" || lane == "review" {
        for row in shown {
            out.push(CardRow {
                idx: row.idx,
                lane: lane_static(lane),
                value: value(row)?,
                shown: true,
                detail: None,
            });
        }
    }
    for row in left {
        let item = match &row.item {
            Item::Repair(r) => r.dump(),
            Item::Advice(p, pairs) => p.dump(pairs),
            Item::Review(r, pairs) => r.dump(pairs),
        };
        out.push(left_out_row(
            usize::try_from(row.idx).unwrap_or(0),
            lane_static(lane),
            value(row)?,
            item,
            usize::try_from(row.pos).unwrap_or(0),
            usize::try_from(row.total).unwrap_or(0),
        ));
    }
    Ok(out)
}

/// `build_page`: the lane's next message — its header, then the rows drawn by the very functions
/// that drew them on the card, buttons and all.
fn build_page(
    lane: &str,
    rows: &[PageRow],
    lang: &str,
    note_links: &[NoteLink],
    text_max: usize,
    cap: usize,
) -> Result<(Page, Vec<PageRow>), Refusal> {
    let s = strings(lang);
    let ctx = Ctx {
        strings: s,
        labels: labels(lang),
        links: note_links,
    };
    let mut blocks = vec![if lane == "sample" {
        samples_header_block(s)
    } else {
        lane_header(page_title(lane, lang)?)
    }];
    let say_work = if lane == "review" || lane == "sample" {
        works_once(&reviews_of(rows))
    } else {
        vec![true; rows.len()]
    };
    let mut shown: Vec<PageRow> = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if i >= cap {
            break;
        }
        let segment = page_row_blocks(lane, row, &ctx, text_max, say_work[i])?;
        let more_after = usize::from(i + 1 < rows.len());
        if i > 0 && blocks.len() + segment.len() + more_after > BLOCK_LIMIT {
            break;
        }
        blocks.extend(segment);
        shown.push(row.clone());
    }
    let left: Vec<PageRow> = rows[shown.len()..].to_vec();
    if !left.is_empty() {
        blocks.push(overflow_block(left.len(), s, lane));
    }
    let card_rows = page_card_rows(lane, &shown, &left)?;
    Ok((
        Page {
            blocks,
            shown,
            rows: card_rows,
        },
        left,
    ))
}

/// `fit_page`: `build_page` under the card's size budget, giving up rows from the bottom, never
/// the first. A page that still does not fit is refused with the reason.
pub fn fit_page(
    lane: &str,
    rows: &[PageRow],
    lang: &str,
    note_links: &[NoteLink],
) -> Result<Page, Refusal> {
    let mut attempts: Vec<(usize, usize)> =
        TEXT_MAX_STEPS.iter().map(|&t| (t, usize::MAX)).collect();
    let floor = TEXT_MAX_STEPS[TEXT_MAX_STEPS.len() - 1];
    attempts.extend((1..rows.len()).rev().map(|k| (floor, k)));
    let mut last = 0;
    for (text_max, cap) in attempts {
        let (page, _) = build_page(lane, rows, lang, note_links, text_max, cap)?;
        last = card_chars(&page.blocks);
        if last <= CARD_CHARS_BUDGET {
            return Ok(page);
        }
    }
    Err(format!(
        "{lane} page is {last} chars with one row, over {CARD_CHARS_BUDGET}"
    ))
}
