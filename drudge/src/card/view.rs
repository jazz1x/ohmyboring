//! The morning card's Block Kit (`card_view.build_card` and `fit_card`): the head lines, the
//! repair lane, the advice lane, the review lane and the 확인용 표본, kept inside Slack's 50 blocks
//! and the 9,000 characters Slack's total-size limit leaves.
//!
//! A card too big gives up the cheapest thing first — shorter prose down to a floor, then the
//! second 표본, then whole rows into the lane's overflow line (counted, never dropped) — and a
//! card that still does not fit is refused. The carousel and the value look need the claim pairs
//! a posting run reads (`Card::pairs`, by note); a render-only run reads none, and every row is
//! the plain look Python draws for a row with no pairs.

mod rows;
mod text;

use super::Stop;
use super::config::NoteLink;
use super::cross_check::Confirmation;
use super::i18n::{labels, strings};
use super::types::{NO_PAIRS, Pairs, Proposal, Repair, Review, Score};
use crate::hook::pyfmt::{J, dumps};
use rows::{
    Ctx, advice_row_value, confirmation_block, lane_header, overflow_block, proposal_row,
    repair_row, repair_row_value, repairs_headline_block, review_row, review_row_value,
    sample_row_value, samples_header_block, scoreline_block, title_block, value_block_count,
    works_once,
};
use std::collections::HashMap;

/// Slack's own hard cap on blocks in one message.
pub const BLOCK_LIMIT: usize = 50;
/// Slack rejects a card past a total size it does not publish (`msg_blocks_too_long`): measured
/// 9,445 chars posted, 9,545 refused, on blocks JSON.
pub const CARD_CHARS_BUDGET: usize = 9000;
/// The longest a free-text line runs before the card gives words up.
pub const REVIEW_TEXT_MAX: usize = 200;
/// The shortest a free-text line is ever cut to. Past it the card gives up rows, not words.
pub const TEXT_FLOOR: usize = 70;
const TEXT_MAX_STEPS: [usize; 3] = [REVIEW_TEXT_MAX, 120, TEXT_FLOOR];
/// Samples the card keeps through every give-up: one.
const SAMPLES_KEPT: usize = 1;

/// How many rows each lane may show (the first n) — or, as a result, how many each left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowCaps {
    pub repairs: usize,
    pub advice: usize,
    pub reviews: usize,
}

impl RowCaps {
    pub const UNCAPPED: Self = Self {
        repairs: usize::MAX,
        advice: usize::MAX,
        reviews: usize::MAX,
    };
}

/// What one card row stands for (`card_types.CardRow`): the value its buttons used to carry.
/// `shown` is false for a row the card left out, which then carries `detail` too: the whole row,
/// so the [더보기] page can draw it later from the event alone.
#[derive(Debug, Clone, PartialEq)]
pub struct CardRow {
    pub idx: i64,
    pub lane: &'static str,
    pub value: J,
    pub shown: bool,
    pub detail: Option<J>,
}

impl CardRow {
    /// `CardRow.fields(card_ts)`: `model_dump(exclude_none=True)`, the card's ts first.
    pub fn fields(&self, card_ts: &str) -> Vec<(&'static str, J)> {
        let mut fields = vec![
            ("card_ts", J::str(card_ts)),
            ("idx", J::Int(self.idx)),
            ("lane", J::str(self.lane)),
            ("value", self.value.clone()),
            ("shown", J::Bool(self.shown)),
        ];
        if let Some(detail) = &self.detail {
            fields.push(("detail", detail.clone()));
        }
        fields
    }
}

/// `_left_out_row`: a row the card left out, kept whole. `pos` and `total` are where it sat in its
/// lane — the 「k/N」 tag.
fn left_out_row(
    idx: usize,
    lane: &'static str,
    value: J,
    item: J,
    pos: usize,
    total: usize,
) -> CardRow {
    CardRow {
        idx: slot(idx),
        lane,
        value,
        shown: false,
        detail: Some(J::obj([
            ("item", item),
            ("pos", J::Int(slot(pos))),
            ("total", J::Int(slot(total))),
        ])),
    }
}

/// Everything the card draws from.
pub struct Card<'a> {
    pub proposals: &'a [Proposal],
    pub confirmation: Option<&'a Confirmation>,
    pub repairs: &'a [Repair],
    pub repairs_total_groups: i64,
    pub merged_yesterday_rows: Option<i64>,
    pub reviews: &'a [Review],
    pub lang: &'a str,
    pub note_links: &'a [NoteLink],
    pub score: Option<Score>,
    pub samples: &'a [Review],
    /// What `/claim-priors` said of each note a proposal or a review stands on; a note missing
    /// here was never looked up and draws the plain row.
    pub pairs: &'a HashMap<String, Pairs>,
}

impl Card<'_> {
    fn pairs_of(&self, note: &str) -> &Pairs {
        self.pairs.get(note).unwrap_or(&NO_PAIRS)
    }
}

#[derive(Debug)]
pub struct Built {
    pub blocks: Vec<J>,
    pub left_out: RowCaps,
    pub advice_shown: Vec<usize>,
    pub rows: Vec<CardRow>,
    pub samples_shown: usize,
}

/// What the card did to fit.
#[derive(Debug)]
pub struct FitReport {
    pub chars: usize,
    pub text_max: usize,
    pub left_out: RowCaps,
    pub advice_shown: Vec<usize>,
    pub rows: Vec<CardRow>,
}

#[derive(Debug)]
pub struct Fitted {
    pub blocks: Vec<J>,
    pub samples: Vec<Review>,
    pub report: FitReport,
}

/// `_project_groups`: proposals' indices grouped by project, in first-seen order.
fn project_groups(proposals: &[Proposal]) -> Vec<Vec<usize>> {
    let mut order: Vec<&str> = Vec::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (idx, p) in proposals.iter().enumerate() {
        if let Some(at) = order.iter().position(|seen| *seen == p.project) {
            groups[at].push(idx);
        } else {
            order.push(&p.project);
            groups.push(vec![idx]);
        }
    }
    groups
}

fn slot(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// `build_card`: the blocks and what was left out of them.
#[allow(clippy::too_many_lines)]
fn build_card(
    card: &Card,
    kept: &[Review],
    hidden: &[Review],
    text_max: usize,
    caps: RowCaps,
) -> Result<Built, Stop> {
    let ctx = Ctx {
        strings: strings(card.lang),
        labels: labels(card.lang),
        links: card.note_links,
    };
    let s = ctx.strings;
    let (proposals, repairs, reviews) = (card.proposals, card.repairs, card.reviews);
    let total = proposals.len();
    let n_repairs = repairs.len();
    let show_lanes =
        card.repairs_total_groups > 0 || n_repairs > 0 || card.merged_yesterday_rows.is_some();
    let mut blocks: Vec<J> = vec![title_block(s, total)];
    if show_lanes {
        blocks.push(repairs_headline_block(
            card.repairs_total_groups,
            card.merged_yesterday_rows,
            s,
        ));
    }
    if let Some(c) = card.confirmation.filter(|c| c.total > 0) {
        blocks.push(confirmation_block(c, s));
    }
    if let Some(score) = card.score {
        blocks.push(scoreline_block(score, s));
    }
    let sample_more = usize::from(!hidden.is_empty() || kept.len() > SAMPLES_KEPT);
    let sample_tail = if kept.is_empty() {
        0
    } else {
        1 + 3 * kept.len().min(SAMPLES_KEPT) + sample_more
    };
    let mut repairs_shown = 0;
    let mut card_rows: Vec<CardRow> = Vec::new();
    if show_lanes {
        if !repairs.is_empty() {
            blocks.push(lane_header(s.todo_header));
            for (ridx, repair) in repairs.iter().enumerate().take(caps.repairs) {
                let row = repair_row(ridx, n_repairs, repair, s);
                if blocks.len() + row.len() + 2 + sample_tail > BLOCK_LIMIT {
                    break;
                }
                blocks.extend(row);
                card_rows.push(CardRow {
                    idx: slot(ridx),
                    lane: "repair",
                    value: repair_row_value(repair)?,
                    shown: true,
                    detail: None,
                });
                repairs_shown += 1;
            }
            if repairs_shown < n_repairs {
                blocks.push(overflow_block(n_repairs - repairs_shown, s, "repair"));
                for (ridx, repair) in repairs.iter().enumerate().skip(repairs_shown) {
                    card_rows.push(left_out_row(
                        ridx,
                        "repair",
                        repair_row_value(repair)?,
                        repair.dump(),
                        ridx,
                        n_repairs,
                    ));
                }
            }
        }
        blocks.push(lane_header(s.advice_header));
    }

    // the review lane below shares the 50-block cap: the advice loop reserves its whole tail,
    // and the 표본's first row is reserved the same way (it never gives way). A review row is
    // three blocks and the value look the row's pairs draw.
    let mut review_rows = 0;
    for r in reviews.iter().take(caps.reviews) {
        review_rows += 3 + value_block_count(&r.note, card.pairs_of(&r.note), s)?;
    }
    let review_capped = usize::from(reviews.len() > caps.reviews);
    let review_tail = if reviews.is_empty() {
        0
    } else {
        1 + review_rows + review_capped
    } + sample_tail;
    let mut shown = 0;
    let mut advice_shown: Vec<usize> = Vec::new();
    let mut overflowed = false;
    for indices in project_groups(proposals) {
        for idx in indices {
            if shown >= caps.advice {
                overflowed = true;
                break;
            }
            let proposal = &proposals[idx];
            let row = proposal_row(
                &ctx,
                idx,
                total,
                proposal,
                slot(n_repairs + idx),
                card.pairs_of(&proposal.note),
            )?;
            let remaining_after = total - shown - 1;
            let reserve = usize::from(remaining_after > 0) + review_tail;
            if blocks.len() + row.len() + reserve > BLOCK_LIMIT {
                overflowed = true;
                break;
            }
            blocks.extend(row);
            advice_shown.push(idx);
            shown += 1;
        }
        if overflowed {
            break;
        }
    }
    if overflowed {
        blocks.push(overflow_block(total - shown, s, "advice"));
        for (idx, p) in proposals.iter().enumerate() {
            if !advice_shown.contains(&idx) {
                card_rows.push(left_out_row(
                    n_repairs + idx,
                    "advice",
                    advice_row_value(p)?,
                    p.dump(card.pairs_of(&p.note)),
                    idx,
                    total,
                ));
            }
        }
    }

    let mut r_shown = 0;
    if !reviews.is_empty() {
        blocks.push(lane_header(s.review_header));
        let n_slots = n_repairs + total;
        let mut r_overflowed = false;
        let say_work = works_once(reviews);
        for (ridx, review) in reviews.iter().enumerate() {
            if r_shown >= caps.reviews {
                r_overflowed = true;
                break;
            }
            let addition = review_row(
                &ctx,
                slot(n_slots + ridx),
                review,
                text_max,
                false,
                say_work[ridx],
                card.pairs_of(&review.note),
            )?;
            let remaining_after = reviews.len() - ridx - 1;
            let reserve = usize::from(remaining_after > 0) + sample_tail;
            if blocks.len() + addition.len() + reserve > BLOCK_LIMIT {
                r_overflowed = true;
                break;
            }
            blocks.extend(addition);
            card_rows.push(CardRow {
                idx: slot(n_slots + ridx),
                lane: "review",
                value: review_row_value(review)?,
                shown: true,
                detail: None,
            });
            r_shown += 1;
        }
        if r_overflowed {
            blocks.push(overflow_block(reviews.len() - r_shown, s, "review"));
            for (ridx, review) in reviews.iter().enumerate().skip(r_shown) {
                card_rows.push(left_out_row(
                    n_slots + ridx,
                    "review",
                    review_row_value(review)?,
                    review.dump(card.pairs_of(&review.note)),
                    ridx,
                    reviews.len(),
                ));
            }
        }
    }

    let mut s_shown = 0;
    let first_slot = n_repairs + total + reviews.len();
    if !kept.is_empty() && blocks.len() + sample_tail <= BLOCK_LIMIT {
        blocks.push(samples_header_block(s));
        let say_work = works_once(kept);
        for (sidx, sample) in kept.iter().enumerate() {
            let row = review_row(
                &ctx,
                slot(first_slot + sidx),
                sample,
                text_max,
                true,
                say_work[sidx],
                &NO_PAIRS,
            )?;
            let more_after = usize::from(sidx + 1 < kept.len() || !hidden.is_empty());
            if sidx >= SAMPLES_KEPT && blocks.len() + row.len() + more_after > BLOCK_LIMIT {
                break;
            }
            blocks.extend(row);
            s_shown += 1;
        }
    }
    let s_left: Vec<&Review> = kept[s_shown..].iter().chain(hidden).collect();
    if !s_left.is_empty() {
        if s_shown > 0 {
            blocks.push(overflow_block(s_left.len(), s, "sample"));
        }
        for (k, sample) in s_left.iter().enumerate() {
            card_rows.push(left_out_row(
                first_slot + s_shown + k,
                "sample",
                sample_row_value(sample)?,
                sample.dump(&NO_PAIRS),
                s_shown + k,
                s_left.len() + s_shown,
            ));
        }
    }
    Ok(Built {
        blocks,
        left_out: RowCaps {
            repairs: n_repairs - repairs_shown,
            advice: total - shown,
            reviews: reviews.len() - r_shown,
        },
        advice_shown,
        rows: card_rows,
        samples_shown: s_shown,
    })
}

/// `card_chars`: the blocks as Slack's size limit reads them, in characters.
pub fn card_chars(blocks: &[J]) -> usize {
    dumps(&J::Arr(blocks.to_vec()), false, false)
        .chars()
        .count()
}

/// `_fit_attempts`: cheapest give-up first — shorter prose down to the floor, then the samples
/// past the first, then rows: the advice lane's bottom rows, the repair lane's, the review lane's
/// (in the order the card builds them).
fn fit_attempts(n: RowCaps, n_samples: usize) -> Vec<(usize, RowCaps, usize)> {
    let mut out: Vec<(usize, RowCaps, usize)> = TEXT_MAX_STEPS
        .iter()
        .map(|&text_max| (text_max, RowCaps::UNCAPPED, n_samples))
        .collect();
    let floor = TEXT_FLOOR;
    let kept = n_samples.min(SAMPLES_KEPT);
    if kept < n_samples {
        out.push((floor, RowCaps::UNCAPPED, kept));
    }
    for k in (0..n.reviews).rev() {
        out.push((
            floor,
            RowCaps {
                reviews: k,
                ..RowCaps::UNCAPPED
            },
            kept,
        ));
    }
    for k in (0..n.repairs).rev() {
        out.push((
            floor,
            RowCaps {
                reviews: 0,
                repairs: k,
                ..RowCaps::UNCAPPED
            },
            kept,
        ));
    }
    for k in (0..n.advice).rev() {
        out.push((
            floor,
            RowCaps {
                reviews: 0,
                repairs: 0,
                advice: k,
            },
            kept,
        ));
    }
    out
}

/// `fit_card`: `build_card` under [`CARD_CHARS_BUDGET`]. The 채점 줄 and the first 표본 stay. A
/// card that still does not fit is refused — a refused post must say why.
pub fn fit_card(card: &Card) -> Result<Fitted, Stop> {
    let n = RowCaps {
        repairs: card.repairs.len(),
        advice: card.proposals.len(),
        reviews: card.reviews.len(),
    };
    let mut last = 0;
    for (text_max, caps, n_samples) in fit_attempts(n, card.samples.len()) {
        let kept = &card.samples[..n_samples];
        let hidden = &card.samples[n_samples..];
        let built = build_card(card, kept, hidden, text_max, caps)?;
        last = card_chars(&built.blocks);
        if last <= CARD_CHARS_BUDGET {
            return Ok(Fitted {
                samples: kept[..built.samples_shown].to_vec(),
                blocks: built.blocks,
                report: FitReport {
                    chars: last,
                    text_max,
                    left_out: built.left_out,
                    advice_shown: built.advice_shown,
                    rows: built.rows,
                },
            });
        }
    }
    Err(Stop::Refused(format!(
        "card is {last} chars with every row left out, over {CARD_CHARS_BUDGET}"
    )))
}
