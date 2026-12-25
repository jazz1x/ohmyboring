//! The card's blocks (`card_view`'s block builders): every key in the order Python writes it,
//! because the card is compared byte for byte.
//!
//! A row is built whole before the card decides whether it fits, so a row the card then leaves
//! out can still refuse it: a note that is not a flat `/vault/wiki/<name>.md` or a button value
//! over Slack's cap is a refusal, never a button the owner cannot answer.

use super::text::{
    escape_mrkdwn, evidence_excerpt, flat_note, head, is_korean, is_whole_sentence, mrkdwn_plain,
    note_label, plain_reason, quote_shown, thousands,
};
use crate::card::Stop;
use crate::card::config::NoteLink;
use crate::card::cross_check::Confirmation;
use crate::card::door::quote_but;
use crate::card::i18n::{Labels, Strings, fill};
use crate::card::pytime::kst_minute;
use crate::card::score::{AGREEMENT_FLOOR, MIN_COMPARED};
use crate::card::types::{Evidence, Pairs, Proposal, Repair, RepairKind, Review, Score};
use crate::hook::pyfmt::{J, dumps_compact};

/// Slack's own hard cap on a button `value`'s length.
pub const VALUE_CHAR_LIMIT: usize = 2000;
/// Longest a value shows in its card — the same field cap the kb conflict card keeps.
const VALUE_CARD_CHARS: usize = 200;
/// How much of a cited quote shows on the card.
const EVIDENCE_QUOTE_CHARS: usize = 90;
/// Evidence lines shown per proposal.
const EVIDENCE_LINES_SHOWN: usize = 2;
const REPAIR_ICON: &str = "\u{1F9E9}";
/// The `sample` value a 확인용 무작위 표본 row's buttons carry.
const SAMPLE_CONFIRM: &str = "confirm";
const SAMPLES_BLOCK_ID: &str = "card:samples";
pub const MORE_ACTION_PREFIX: &str = "card:more:";

/// What a row is built from: the language's words and the card's links.
pub struct Ctx<'a> {
    pub strings: &'static Strings,
    pub labels: &'static Labels,
    pub links: &'a [NoteLink],
}

fn icon(register: &str) -> &'static str {
    match register {
        "recurrences" => "\u{1F501}",
        "risks" => "\u{26A0}\u{FE0F}",
        "stalled" => "\u{1F9CA}",
        _ => "\u{27A1}\u{FE0F}",
    }
}

fn label_of(labels: &Labels, register: &str) -> &'static str {
    match register {
        "recurrences" => labels.recurrences,
        "risks" => labels.risks,
        "stalled" => labels.stalled,
        _ => labels.next_actions,
    }
}

fn mrkdwn(text: &str) -> J {
    J::obj([("type", J::str("mrkdwn")), ("text", J::str(text))])
}

fn plain(text: &str) -> J {
    J::obj([
        ("type", J::str("plain_text")),
        ("text", J::str(text)),
        ("emoji", J::Bool(true)),
    ])
}

pub fn context(text: &str) -> J {
    J::obj([
        ("type", J::str("context")),
        ("elements", J::Arr(vec![mrkdwn(text)])),
    ])
}

fn section(text: &str) -> J {
    J::obj([("type", J::str("section")), ("text", mrkdwn(text))])
}

pub fn divider() -> J {
    J::obj([("type", J::str("divider"))])
}

/// A lane title — Slack's `header` block.
pub fn lane_header(label: &str) -> J {
    J::obj([("type", J::str("header")), ("text", plain(label))])
}

/// The value a row stands for: the lane first, then the lane's own data, a note by its label.
pub fn lane_data(lane: &str, data: Vec<(&str, J)>, note: Option<&str>) -> Result<J, Stop> {
    let mut fields: Vec<(String, J)> = vec![("lane".to_owned(), J::str(lane))];
    fields.extend(data.into_iter().map(|(k, v)| (k.to_owned(), v)));
    if let Some(note) = note {
        flat_note(note).map_err(Stop::Refused)?;
        fields.push(("note".to_owned(), J::str(note_label(note))));
    }
    Ok(J::Obj(fields))
}

/// One button value: compact JSON. Slack refuses an over-long one, so an over-limit card must
/// not ship.
fn button_value(data: &J) -> Result<String, Stop> {
    let value = dumps_compact(data, false);
    if value.chars().count() > VALUE_CHAR_LIMIT {
        return Err(Stop::Refused(format!(
            "button value over {VALUE_CHAR_LIMIT} chars"
        )));
    }
    Ok(value)
}

fn button_fields(idx: i64, choice: &str, label: &str) -> Vec<(String, J)> {
    vec![
        ("type".to_owned(), J::str("button")),
        ("text".to_owned(), plain(label)),
        (
            "action_id".to_owned(),
            J::str(format!("card:{idx}:{choice}")),
        ),
    ]
}

fn style_of(choice: &str) -> Option<&'static str> {
    match choice {
        "do" => Some("primary"),
        "drop" => Some("danger"),
        _ => None,
    }
}

/// A button that carries nothing but its action_id — the row's values live in `card_row`.
fn bare_button(idx: i64, choice: &str, label: &str) -> J {
    let mut fields = button_fields(idx, choice, label);
    if let Some(style) = style_of(choice) {
        fields.push(("style".to_owned(), J::str(style)));
    }
    J::Obj(fields)
}

fn actions(elements: Vec<J>) -> J {
    J::obj([("type", J::str("actions")), ("elements", J::Arr(elements))])
}

fn button_label(strings: &Strings, choice: &str) -> &'static str {
    match choice {
        "do" => strings.button_do,
        "defer" => strings.button_defer,
        _ => strings.button_drop,
    }
}

/// Each button with the choice it stands for.
type Tagged = Vec<(&'static str, J)>;

fn advice_buttons(idx: i64, p: &Proposal, strings: &Strings) -> Result<Tagged, Stop> {
    let mut out = Vec::new();
    for choice in ["do", "defer", "drop"] {
        let value = button_value(&lane_data("advice", Vec::new(), Some(&p.note))?)?;
        let mut fields = button_fields(idx, choice, button_label(strings, choice));
        fields.push(("value".to_owned(), J::str(value)));
        if let Some(style) = style_of(choice) {
            fields.push(("style".to_owned(), J::str(style)));
        }
        out.push((choice, J::Obj(fields)));
    }
    Ok(out)
}

/// The buttons the two sides of a value carousel carry.
#[derive(Default)]
pub struct Cards {
    new: Option<J>,
    prior: Option<J>,
}

/// `button` with its label replaced, every other key where it was.
fn relabel(button: J, label: &str) -> J {
    let J::Obj(fields) = button else {
        return button;
    };
    J::Obj(
        fields
            .into_iter()
            .map(|(key, value)| match (key.as_str(), value) {
                ("text", J::Obj(text)) => (
                    key,
                    J::Obj(
                        text.into_iter()
                            .map(|(k, v)| {
                                if k == "text" {
                                    (k, J::str(label))
                                } else {
                                    (k, v)
                                }
                            })
                            .collect(),
                    ),
                ),
                (_, value) => (key, value),
            })
            .collect(),
    )
}

fn carousel_label(strings: &Strings, lane: &str, choice: &str) -> &'static str {
    match (lane, choice) {
        ("review", "do") => strings.carousel_review_do,
        ("review", _) => strings.carousel_review_drop,
        (_, "do") => strings.carousel_advice_do,
        (_, _) => strings.carousel_advice_drop,
    }
}

/// `_row_buttons`: a row that draws no carousel keeps every button in its actions block. On a
/// carousel 채택/맞아요 rides the new value's card and 거절/아니에요 the prior's, relabeled; when the
/// prior could not be read its card has no button and that choice is offered nowhere on the row.
fn row_buttons(lane: &str, tagged: Tagged, pairs: &Pairs, strings: &Strings) -> (Cards, Vec<J>) {
    if !pairs.draws_carousel() {
        return (
            Cards::default(),
            tagged.into_iter().map(|(_, b)| b).collect(),
        );
    }
    let mut cards = Cards::default();
    let mut rest = Vec::new();
    for (choice, button) in tagged {
        if pairs.unread() && choice == "drop" {
            continue;
        }
        let label = carousel_label(strings, lane, choice);
        match choice {
            "do" => cards.new = Some(relabel(button, label)),
            "drop" => cards.prior = Some(relabel(button, label)),
            _ => rest.push(button),
        }
    }
    (cards, rest)
}

fn value_card(head: &str, value: &str, reference: &str, button: Option<J>) -> J {
    let mut fields = vec![
        ("type".to_owned(), J::str("card")),
        ("title".to_owned(), mrkdwn(head)),
        (
            "body".to_owned(),
            mrkdwn(&mrkdwn_plain(value, VALUE_CARD_CHARS)),
        ),
        ("subtext".to_owned(), mrkdwn(reference)),
    ];
    if let Some(button) = button {
        fields.push(("actions".to_owned(), J::Arr(vec![button])));
    }
    J::Obj(fields)
}

/// `_value_blocks`: new | prior side by side when a pair has a sealed prior (the first such pair —
/// the engine lists newest first), else the first pair's new value alone, else nothing. A prior
/// that could not be read is its own card, never drawn as absent; the new value is unknown then,
/// so the new card names the note being judged.
fn value_blocks(
    note: &str,
    pairs: &Pairs,
    strings: &Strings,
    buttons: Cards,
) -> Result<Vec<J>, Stop> {
    let label = note_label(note);
    let new_ref = fill(strings.value_new_ref, &[("note", &label)]);
    let carousel =
        |elements: Vec<J>| J::obj([("type", J::str("carousel")), ("elements", J::Arr(elements))]);
    let found = match pairs {
        Pairs::Unread => {
            return Ok(vec![carousel(vec![
                value_card(strings.value_new_head, &label, &new_ref, buttons.new),
                value_card(strings.value_prior_head, strings.value_unread, "-", None),
            ])]);
        }
        Pairs::Found(found) => found,
    };
    if let Some((pair, prior)) = found
        .iter()
        .find_map(|p| p.prior.as_ref().map(|prior| (p, prior)))
    {
        let sealed = kst_minute(&prior.superseded_at).map_err(Stop::Refused)?;
        let prior_ref = fill(
            strings.value_prior_ref,
            &[("note", &note_label(&prior.note)), ("at", &sealed)],
        );
        return Ok(vec![carousel(vec![
            value_card(strings.value_new_head, &pair.value, &new_ref, buttons.new),
            value_card(
                strings.value_prior_head,
                &prior.value,
                &prior_ref,
                buttons.prior,
            ),
        ])]);
    }
    Ok(match found.first() {
        Some(first) => {
            let text = [
                strings.value_new_head,
                &mrkdwn_plain(&first.value, VALUE_CARD_CHARS),
                &new_ref,
            ]
            .join("\n");
            vec![section(&text)]
        }
        None => Vec::new(),
    })
}

/// How many blocks a row's value look takes.
pub fn value_block_count(note: &str, pairs: &Pairs, strings: &Strings) -> Result<usize, Stop> {
    Ok(value_blocks(note, pairs, strings, Cards::default())?.len())
}

fn note_link_url(label: &str, link: &NoteLink) -> String {
    match link {
        NoteLink::Obsidian { vault, folder } => {
            let target = if folder.is_empty() {
                label.to_owned()
            } else {
                format!("{folder}/{label}")
            };
            format!(
                "obsidian://open?vault={}&file={}",
                quote_but(vault, ""),
                quote_but(&target, "")
            )
        }
        NoteLink::File { folder, editor } => format!(
            "{}://file{}",
            quote_but(editor, ""),
            quote_but(&format!("{folder}/{label}.md"), "/")
        ),
    }
}

/// ` · <obsidian://…|Obsidian 으로 열기> · <…|파일로 열기>` for the configured links, or "".
pub fn note_links_text(label: &str, links: &[NoteLink], strings: &Strings) -> String {
    let mut text = String::new();
    for link in links {
        let word = match link {
            NoteLink::Obsidian { .. } => strings.note_link_obsidian,
            NoteLink::File { .. } => strings.note_link_file,
        };
        text.push_str(" · <");
        text.push_str(&note_link_url(label, link));
        text.push('|');
        text.push_str(word);
        text.push('>');
    }
    text
}

/// The note's number is not on the card: a short 「근거」 link opens it (the first link the config
/// names), and with no link configured the tag has no note part.
fn tag_block(idx: usize, total: usize, p: &Proposal, ctx: &Ctx) -> J {
    let mut parts = vec![format!(
        "{} *{}*",
        icon(&p.register),
        label_of(ctx.labels, &p.register)
    )];
    if !p.project.is_empty() {
        parts.push(p.project.clone());
    }
    if let Some(link) = ctx.links.first() {
        parts.push(format!(
            "<{}|{}>",
            note_link_url(&note_label(&p.note), link),
            ctx.strings.evidence_link
        ));
    }
    parts.push(format!("{}/{total}", idx + 1));
    context(&parts.join(" · "))
}

/// `근거 · 3번째 줄` under a quote — 「근거」 is a link to the note when the config names one, and
/// the note's number is never spelled.
fn evidence_label(e: &Evidence, ctx: &Ctx) -> Vec<J> {
    let strings = ctx.strings;
    let superseded = if e.superseded_by.is_empty() {
        String::new()
    } else {
        format!(" · {}", strings.superseded_label)
    };
    let line = fill(strings.evidence_line, &[("line", &e.line.to_string())]);
    let tail = format!(" · {line}{superseded}");
    let text = |t: String| J::obj([("type", J::str("text")), ("text", J::str(t))]);
    match ctx.links.first() {
        None => vec![text(format!("\n{}{tail}", strings.evidence_link))],
        Some(first) => vec![
            text("\n".to_owned()),
            J::obj([
                ("type", J::str("link")),
                ("url", J::str(note_link_url(&note_label(&e.note), first))),
                ("text", J::str(strings.evidence_link)),
            ]),
            text(tail),
        ],
    }
}

fn quote_block(p: &Proposal, ctx: &Ctx) -> J {
    let mut elements: Vec<J> = Vec::new();
    for (i, e) in p.evidence.iter().take(EVIDENCE_LINES_SHOWN).enumerate() {
        if i > 0 {
            elements.push(J::obj([("type", J::str("text")), ("text", J::str("\n\n"))]));
        }
        elements.push(J::obj([
            ("type", J::str("text")),
            ("text", J::str(quote_shown(&e.quote, EVIDENCE_QUOTE_CHARS))),
        ]));
        elements.extend(evidence_label(e, ctx));
    }
    J::obj([
        ("type", J::str("rich_text")),
        (
            "elements",
            J::Arr(vec![J::obj([
                ("type", J::str("rich_text_quote")),
                ("elements", J::Arr(elements)),
            ])]),
        ),
    ])
}

/// An advice row: divider, tag, advice and bottleneck, the evidence quote, the buttons.
pub fn proposal_row(
    ctx: &Ctx,
    idx: usize,
    total: usize,
    p: &Proposal,
    action_idx: i64,
    pairs: &Pairs,
) -> Result<Vec<J>, Stop> {
    let (cards, rest) = row_buttons(
        "advice",
        advice_buttons(action_idx, p, ctx.strings)?,
        pairs,
        ctx.strings,
    );
    let mut row = vec![
        divider(),
        tag_block(idx, total, p, ctx),
        section(&format!("*{}*\n{}", p.advice, p.bottleneck)),
    ];
    row.extend(value_blocks(&p.note, pairs, ctx.strings, cards)?);
    row.push(quote_block(p, ctx));
    row.push(actions(rest));
    Ok(row)
}

pub fn confirmation_block(c: &Confirmation, strings: &Strings) -> J {
    let total = c.total.to_string();
    let done = c.done.len().to_string();
    let pending = c.pending.len().to_string();
    let mut text = fill(
        strings.confirmation_line,
        &[("total", &total), ("done", &done), ("pending", &pending)],
    );
    if !c.unknown.is_empty() {
        text.push_str(&fill(
            strings.confirmation_unknown,
            &[("unknown", &c.unknown.len().to_string())],
        ));
    }
    context(&text)
}

pub fn repairs_headline_block(total: i64, merged: Option<i64>, strings: &Strings) -> J {
    let remaining = total.to_string();
    let text = match merged {
        Some(m) => fill(
            strings.repairs_headline_with_merged,
            &[("remaining", &remaining), ("merged", &m.to_string())],
        ),
        None => fill(strings.repairs_headline, &[("remaining", &remaining)]),
    };
    context(&text)
}

/// The value a repair row stands for.
pub fn repair_row_value(r: &Repair) -> Result<J, Stop> {
    let mut data = vec![
        ("subject", J::str(&r.subject)),
        ("variants", J::Arr(r.variants.iter().map(J::str).collect())),
    ];
    if r.kind != RepairKind::Subject {
        data.push(("kind", J::str(r.kind.name())));
    }
    lane_data("repair", data, None)
}

fn repair_actions_block(idx: i64, strings: &Strings) -> J {
    let mut elements: Vec<J> = ["do", "defer", "drop"]
        .into_iter()
        .map(|choice| {
            let label = match choice {
                "do" => strings.repair_button_do,
                "defer" => strings.repair_button_defer,
                _ => strings.repair_button_drop,
            };
            bare_button(idx, choice, label)
        })
        .collect();
    elements.push(bare_button(idx, "comment", strings.repair_button_comment));
    elements.push(bare_button(idx, "unclear", strings.button_unclear));
    actions(elements)
}

fn repair_judgment_block(r: &Repair, strings: &Strings) -> Option<J> {
    let judgment = r.judgment.as_ref()?;
    let label = if judgment.verdict == "unsure" {
        strings.repair_judgment_unsure
    } else {
        strings.repair_judgment_same_name
    };
    let variants = judgment
        .variants
        .iter()
        .map(|v| format!("`{v}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let reason = plain_reason(&judgment.reason);
    let head = if reason.is_empty() {
        fill(strings.repair_judgment_line_bare, &[("verdict", label)])
    } else {
        fill(
            strings.repair_judgment_line,
            &[("verdict", label), ("reason", &escape_mrkdwn(&reason))],
        )
    };
    let text = [
        head,
        fill(strings.repair_variants_line, &[("variants", &variants)]),
    ]
    .join("\n");
    Some(context(&text))
}

fn repair_section_block(r: &Repair, strings: &Strings) -> J {
    if r.kind == RepairKind::ConceptPlural {
        let examples = r
            .examples
            .iter()
            .map(|e| format!("`{e}`"))
            .collect::<Vec<_>>()
            .join(", ");
        return section(&fill(
            strings.repair_body_concept_plural,
            &[
                ("bundles", &r.rows.to_string()),
                ("notes", &r.notes.to_string()),
                ("examples", &examples),
            ],
        ));
    }
    if r.kind == RepairKind::Concept {
        let variant = r.variants.get(1..).unwrap_or_default().join("`, `");
        return section(&fill(
            strings.repair_body_concept,
            &[
                ("variant", &variant),
                ("notes", &r.notes.to_string()),
                ("subject", &r.subject),
            ],
        ));
    }
    // the spelling the group is merged INTO is never listed as one that changes
    let mut changing: Vec<&str> = r
        .variants
        .iter()
        .filter(|v| **v != r.subject)
        .map(String::as_str)
        .collect();
    if changing.is_empty() {
        changing.extend(r.variants.first().map(String::as_str));
    }
    let variant = changing.join("`, `");
    let (Some(change_rows), Some(change_notes)) = (r.change_rows, r.change_notes) else {
        // an older engine never sent what changes, and the total would count rows that stay
        return section(&fill(
            strings.repair_body_nocount,
            &[("variant", &variant), ("subject", &r.subject)],
        ));
    };
    section(&fill(
        strings.repair_body,
        &[
            ("variant", &variant),
            ("rows", &thousands(change_rows)),
            ("notes", &change_notes.to_string()),
            ("subject", &r.subject),
        ],
    ))
}

/// A repair row: divider, tag, body, the agent's judgment when it has one, the buttons.
pub fn repair_row(idx: usize, total: usize, r: &Repair, strings: &Strings) -> Vec<J> {
    let tag = if r.kind == RepairKind::ConceptPlural {
        // the batch has no name of its own to show
        format!(
            "{REPAIR_ICON} *{}* · {}/{total}",
            strings.repair_tag_label_concept_plural,
            idx + 1
        )
    } else {
        let label = if r.kind == RepairKind::Concept {
            strings.repair_tag_label_concept
        } else {
            strings.repair_tag_label
        };
        format!(
            "{REPAIR_ICON} *{label}* · `{}` · {}/{total}",
            r.subject,
            idx + 1
        )
    };
    let mut row = vec![divider(), context(&tag), repair_section_block(r, strings)];
    row.extend(repair_judgment_block(r, strings));
    row.push(repair_actions_block(
        i64::try_from(idx).unwrap_or(i64::MAX),
        strings,
    ));
    row
}

fn review_evidence_shown(r: &Review) -> bool {
    let reason = plain_reason(&r.reason);
    let quote = evidence_excerpt(&reason);
    !quote.is_empty() && is_whole_sentence(&reason, &quote) && is_korean(&quote)
}

fn review_row_slot(r: &Review) -> &'static str {
    if review_evidence_shown(r) {
        "evidence"
    } else {
        "judge_reason"
    }
}

fn review_work_line(r: &Review, strings: &Strings, text_max: usize) -> String {
    let sessions: Vec<&str> = r.session_ids();
    let works: Vec<&str> = if r.works.is_empty() {
        vec![r.work.as_str()]
    } else {
        r.works.iter().map(String::as_str).collect()
    };
    if sessions.len() == 1 && works[0].is_empty() {
        return fill(
            strings.review_work_unknown,
            &[("session", &head(sessions[0], 8))],
        );
    }
    let mut parts: Vec<String> = sessions
        .iter()
        .zip(&works)
        .map(|(session, work)| {
            if work.is_empty() {
                fill(
                    strings.review_work_session,
                    &[("session", &head(session, 8))],
                )
            } else {
                mrkdwn_plain(work, text_max)
            }
        })
        .collect();
    if parts.len() > 2 {
        parts.truncate(2);
        parts.push(fill(
            strings.review_work_more,
            &[("n", &(sessions.len() - 2).to_string())],
        ));
    }
    fill(strings.review_work, &[("work", &parts.join("; "))])
}

fn review_tag_block(r: &Review, ctx: &Ctx, text_max: usize, show_work: bool) -> J {
    let label = note_label(&r.note);
    let mut note_line = if r.note_title.is_empty() {
        fill(ctx.strings.review_note_bare, &[("note", &label)])
    } else {
        fill(
            ctx.strings.review_note_titled,
            &[
                ("title", &mrkdwn_plain(&r.note_title, text_max)),
                ("note", &label),
            ],
        )
    };
    note_line.push_str(&note_links_text(&label, ctx.links, ctx.strings));
    let judged = if r.kind == "contested" {
        ctx.strings.review_judged_contested
    } else {
        ctx.strings.review_judged_used
    };
    let mut lines = vec![judged.to_owned()];
    if review_evidence_shown(r) {
        lines.push(fill(
            ctx.strings.review_evidence,
            &[(
                "quote",
                &escape_mrkdwn(&evidence_excerpt(&plain_reason(&r.reason))),
            )],
        ));
    }
    lines.push(note_line);
    if show_work {
        lines.push(review_work_line(r, ctx.strings, text_max));
    }
    section(&lines.join("\n"))
}

fn review_row_data(r: &Review) -> Vec<(&'static str, J)> {
    let mut data = vec![
        ("session", J::str(&r.session_id)),
        ("kind", J::str(&r.kind)),
    ];
    if !r.sessions.is_empty() {
        data.push(("sessions", J::Arr(r.sessions.iter().map(J::str).collect())));
    }
    data
}

/// The value a review row stands for, with the prose slot it showed.
pub fn review_row_value(r: &Review) -> Result<J, Stop> {
    let J::Obj(mut fields) = lane_data("review", review_row_data(r), Some(&r.note))? else {
        return Ok(J::Null);
    };
    fields.push(("slot".to_owned(), J::str(review_row_slot(r))));
    Ok(J::Obj(fields))
}

/// The value a 확인용 표본 row's buttons carry.
pub fn sample_row_value(r: &Review) -> Result<J, Stop> {
    let mut data = review_row_data(r);
    data.push(("sample", J::str(SAMPLE_CONFIRM)));
    lane_data("review", data, Some(&r.note))
}

pub fn advice_row_value(p: &Proposal) -> Result<J, Stop> {
    lane_data("advice", Vec::new(), Some(&p.note))
}

fn review_buttons(idx: i64, strings: &Strings) -> Tagged {
    let mut out: Tagged = ["do", "drop", "delegate", "defer"]
        .into_iter()
        .map(|choice| {
            let label = match choice {
                "do" => strings.review_button_do,
                "drop" => strings.review_button_drop,
                "delegate" => strings.review_button_delegate,
                _ => strings.review_button_defer,
            };
            (choice, bare_button(idx, choice, label))
        })
        .collect();
    out.push((
        "comment",
        bare_button(idx, "comment", strings.review_button_comment),
    ));
    out.push((
        "unclear",
        bare_button(idx, "unclear", strings.button_unclear),
    ));
    out
}

/// A 표본 row's buttons: 맞아요 / 아니에요 only, each carrying the row's value.
fn sample_actions(idx: i64, r: &Review, strings: &Strings) -> Result<J, Stop> {
    let value = button_value(&sample_row_value(r)?)?;
    let elements = ["do", "drop"]
        .into_iter()
        .map(|choice| {
            let label = if choice == "do" {
                strings.review_button_do
            } else {
                strings.review_button_drop
            };
            let mut fields = button_fields(idx, choice, label);
            if let Some(style) = style_of(choice) {
                fields.push(("style".to_owned(), J::str(style)));
            }
            fields.push(("value".to_owned(), J::str(&value)));
            J::Obj(fields)
        })
        .collect();
    Ok(actions(elements))
}

/// A review row (or, with `sample`, a 확인용 표본 row): divider, what the agent judged, buttons.
pub fn review_row(
    ctx: &Ctx,
    idx: i64,
    r: &Review,
    text_max: usize,
    sample: bool,
    show_work: bool,
    pairs: &Pairs,
) -> Result<Vec<J>, Stop> {
    let mut row = vec![divider(), review_tag_block(r, ctx, text_max, show_work)];
    if sample {
        row.push(sample_actions(idx, r, ctx.strings)?);
        return Ok(row);
    }
    let (cards, rest) = row_buttons(
        "review",
        review_buttons(idx, ctx.strings),
        pairs,
        ctx.strings,
    );
    row.extend(value_blocks(&r.note, pairs, ctx.strings, cards)?);
    row.push(actions(rest));
    Ok(row)
}

/// Per row: does it say its work? A row of the same session(s) as the one before rides under
/// that row's work line instead of repeating it.
pub fn works_once(rows: &[Review]) -> Vec<bool> {
    (0..rows.len())
        .map(|i| i == 0 || rows[i].session_ids() != rows[i - 1].session_ids())
        .collect()
}

/// 채점 줄: the machine's calls against the owner's. Below the minimum neither the count nor the
/// rate is written (a number reads as evidence).
pub fn scoreline_block(score: Score, strings: &Strings) -> J {
    let text = match score {
        Score::Scored { compared, .. } if compared < MIN_COMPARED => fill(
            strings.score_line_short,
            &[
                ("compared", &compared.to_string()),
                ("min", &MIN_COMPARED.to_string()),
            ],
        ),
        Score::Scored { agreed, compared } => {
            #[allow(clippy::cast_precision_loss)]
            let rate = agreed as f64 / compared as f64;
            fill(
                strings.score_line,
                &[
                    ("agreed", &agreed.to_string()),
                    ("compared", &compared.to_string()),
                    ("pct", &percent(rate)),
                    ("floor", &percent(AGREEMENT_FLOOR)),
                ],
            )
        }
        Score::Unreadable => strings.score_line_unreadable.to_owned(),
    };
    context(&text)
}

/// `round(rate * 100)`: Python rounds a tie to the even integer.
#[allow(clippy::cast_possible_truncation)]
fn percent(rate: f64) -> String {
    ((rate * 100.0).round_ties_even() as i64).to_string()
}

pub fn samples_header_block(strings: &Strings) -> J {
    J::obj([
        ("type", J::str("context")),
        ("block_id", J::str(SAMPLES_BLOCK_ID)),
        (
            "elements",
            J::Arr(vec![mrkdwn(&format!("*{}*", strings.sample_header))]),
        ),
    ])
}

/// The lane's 「N건 더 있음」 line with its one [더보기] button — a section, so the button costs
/// no block of its own.
pub fn overflow_block(n: usize, strings: &Strings, lane: &str) -> J {
    let id = format!("{MORE_ACTION_PREFIX}{lane}");
    J::obj([
        ("type", J::str("section")),
        ("block_id", J::str(&id)),
        (
            "text",
            mrkdwn(&fill(strings.overflow_line, &[("n", &n.to_string())])),
        ),
        (
            "accessory",
            J::obj([
                ("type", J::str("button")),
                ("text", plain(strings.more_button)),
                ("action_id", J::str(&id)),
            ]),
        ),
    ])
}

pub fn title_block(strings: &Strings, total: usize) -> J {
    lane_header(&format!("{} {total}", strings.card_title))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card::i18n::strings;

    #[test]
    fn a_rate_that_lands_on_a_half_rounds_to_the_even_integer() {
        assert_eq!(percent(0.125), "12");
        assert_eq!(percent(0.135), "14");
        assert_eq!(percent(0.8), "80");
    }

    #[test]
    fn an_obsidian_link_quotes_every_slash_and_a_file_link_keeps_them() {
        let obsidian = NoteLink::Obsidian {
            vault: "내 볼트".to_owned(),
            folder: "wiki".to_owned(),
        };
        let file = NoteLink::File {
            folder: "/Users/a b".to_owned(),
            editor: "vscode".to_owned(),
        };
        assert_eq!(
            note_link_url("wiki-1", &obsidian),
            "obsidian://open?vault=%EB%82%B4%20%EB%B3%BC%ED%8A%B8&file=wiki%2Fwiki-1"
        );
        assert_eq!(
            note_link_url("wiki-1", &file),
            "vscode://file/Users/a%20b/wiki-1.md"
        );
        assert!(note_links_text("wiki-1", &[obsidian], strings("en")).starts_with(" · <obsidian"));
    }

    #[test]
    fn the_lane_value_names_the_lane_first_and_the_note_by_its_label_last() {
        let value = lane_data("advice", Vec::new(), Some("/vault/wiki/wiki-0576.md"));
        let text = value.map(|v| dumps_compact(&v, false)).ok();
        assert_eq!(
            text.as_deref(),
            Some(r#"{"lane":"advice","note":"wiki-0576"}"#)
        );
        assert!(lane_data("advice", Vec::new(), Some("/vault/wiki/a/b.md")).is_err());
    }
}
