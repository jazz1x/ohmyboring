//! A press, read (`agents/slack/card_press.py`): what the hook handed over becomes a trusted
//! press or a reason it is not, and a trusted press becomes the list of effects it has. Nothing
//! here touches the network or the clock: a press we cannot trust is a value, never a panic.

use super::types::{
    AGENT_DELEGATED, COMMENT, COMMENT_CALLBACK_ID, COMMENT_MAX_CHARS, CommentOpen, CommentSubmit,
    Delegated, Effect, Key, Lane, MORE_ACTION_PREFIX, MORE_LANES, MorePress, MoreSent, OWNER,
    Press, Record, SAMPLE_CONFIRM, UNCLEAR, fields,
};
use crate::card::press::types::{CHOICES, DELEGATE};
use crate::card::py::Py;
use crate::card::pyjson::loads;
use crate::card::types::RepairKind;
use crate::card::verdicts::{handover_paths, proposal_event_fields, sample_shown_fields};
use crate::card::view::press::{Item, PageRow};
use crate::hook::pyfmt::{J, strip};

/// One click as the shell hook hands it over (the hermes patch's `block_action` payload).
#[derive(Debug, Clone, Default)]
pub struct Click {
    pub action_id: Option<String>,
    pub value: Option<String>,
    pub user: Option<String>,
    pub channel: Option<String>,
    pub message_ts: Option<String>,
    pub trigger_id: Option<String>,
}

/// What `parse_press` made of a click.
#[derive(Debug, PartialEq)]
pub enum Parsed {
    Press(Press),
    /// The button carries no value: its row is read back by `(card_ts, idx)` first.
    NeedsRow(Key),
    Rejected(String),
}

fn owner_check(click: &Click, owner: Option<&str>) -> Result<String, String> {
    let user = click.user.as_deref().filter(|u| !u.is_empty());
    let Some(user) = user else {
        return Err("no user".to_owned());
    };
    if let Some(owner) = owner
        && user != owner
    {
        return Err(format!("user {user} is not the owner"));
    }
    Ok(user.to_owned())
}

fn where_of(click: &Click) -> Result<(String, String), String> {
    let Some(card_ts) = click.message_ts.as_deref().filter(|t| !t.is_empty()) else {
        return Err("no card ts".to_owned());
    };
    let Some(channel) = click.channel.as_deref().filter(|c| !c.is_empty()) else {
        return Err("no channel".to_owned());
    };
    Ok((card_ts.to_owned(), channel.to_owned()))
}

fn int_of(text: &str) -> Option<i64> {
    let t = strip(text);
    t.parse::<i64>().ok()
}

/// `parse_action_common`: the envelope, the action_id's idx and choice, the user and the owner.
fn action_common(click: &Click, owner: Option<&str>) -> Result<(i64, String, String), String> {
    let Some(action_id) = click.action_id.as_deref() else {
        return Err("unknown action_id None".to_owned());
    };
    let parts: Vec<&str> = action_id.split(':').collect();
    let unknown = || format!("unknown action_id {action_id:?}");
    if parts.len() != 3 || parts[0] != "card" {
        return Err(unknown());
    }
    let Some(idx) = int_of(parts[1]) else {
        return Err(unknown());
    };
    let choice = parts[2];
    if !CHOICES.contains(&choice) && choice != DELEGATE {
        return Err(format!("unknown choice {choice:?}"));
    }
    if idx < 0 {
        return Err(format!("no proposal {idx}"));
    }
    let user = owner_check(click, owner)?;
    Ok((idx, choice.to_owned(), user))
}

fn text_of<'a>(value: &'a Py, key: &str) -> Option<&'a str> {
    match value.get(key) {
        Ok(Some(Py::Str(s))) => Some(s),
        _ => None,
    }
}

fn flat_label(note: &str) -> bool {
    !note.is_empty() && !note.contains('/')
}

fn press_of(key: Key, value: &Py) -> Result<Press, String> {
    let malformed = || "malformed button value".to_owned();
    let Py::Dict(entries) = value else {
        return Err(malformed());
    };
    let Some(lane) = text_of(value, "lane") else {
        return Err(malformed());
    };
    let allowed = match lane {
        "repair" | "advice" => CHOICES.to_vec(),
        "review" => [CHOICES.as_slice(), &[DELEGATE]].concat(),
        other => return Err(format!("unknown lane {other:?}")),
    };
    if !allowed.contains(&key.choice.as_str()) {
        return Err(format!("{lane} lane has no {}", key.choice));
    }
    let sample = value.get("sample").map_err(|_| malformed())?;
    if sample.is_some_and(|s| *s != Py::None)
        && (lane != "review" || !["do", "drop"].contains(&key.choice.as_str()))
    {
        return Err(format!("sample row has no {}", key.choice));
    }
    if lane != "repair" {
        let note = text_of(value, "note");
        if !note.is_some_and(flat_label) {
            return Err(format!(
                "malformed note label {}",
                note.map_or_else(|| "None".to_owned(), |n| format!("{n:?}"))
            ));
        }
    }
    // `model(idx=…, **value)` — a value that names one of the press's own fields is a TypeError
    if entries
        .iter()
        .any(|(k, _)| ["idx", "choice", "user", "card_ts", "channel"].contains(&k.as_str()))
    {
        return Err(malformed());
    }
    let lane = match lane {
        "repair" => {
            let kind = match value.get("kind").map_err(|_| malformed())? {
                None => RepairKind::Subject,
                Some(Py::Str(k)) if k == "subject" => RepairKind::Subject,
                Some(Py::Str(k)) if k == "concept" => RepairKind::Concept,
                Some(_) => return Err(malformed()),
            };
            Lane::Repair {
                subject: text_of(value, "subject").ok_or_else(malformed)?.to_owned(),
                kind,
            }
        }
        "advice" => Lane::Advice {
            note: text_of(value, "note").ok_or_else(malformed)?.to_owned(),
        },
        _ => {
            let sessions = match value.get("sessions").map_err(|_| malformed())? {
                None => Vec::new(),
                Some(Py::List(items)) => items
                    .iter()
                    .map(|v| match v {
                        Py::Str(s) => Ok(s.clone()),
                        _ => Err(malformed()),
                    })
                    .collect::<Result<_, _>>()?,
                Some(_) => return Err(malformed()),
            };
            let kind = text_of(value, "kind").ok_or_else(malformed)?;
            if kind != "used" && kind != "contested" {
                return Err(malformed());
            }
            let sample = match sample {
                None | Some(Py::None) => false,
                Some(Py::Str(s)) if s == SAMPLE_CONFIRM => true,
                Some(_) => return Err(malformed()),
            };
            Lane::Review {
                session: text_of(value, "session").ok_or_else(malformed)?.to_owned(),
                sessions,
                note: text_of(value, "note").ok_or_else(malformed)?.to_owned(),
                kind: kind.to_owned(),
                sample,
            }
        }
    };
    Ok(Press { key, lane })
}

/// `parse_press`: a click in, one press out — or a reason. `row` is the `card_row` value the
/// caller read by `(card_ts, idx)` for a button that carries none of its own.
pub fn parse_press(click: &Click, owner: Option<&str>, row: Option<&Py>) -> Parsed {
    let (idx, choice, user) = match action_common(click, owner) {
        Ok(common) => common,
        Err(why) => return Parsed::Rejected(why),
    };
    let (card_ts, channel) = match where_of(click) {
        Ok(at) => at,
        Err(why) => return Parsed::Rejected(why),
    };
    let key = Key {
        idx,
        choice,
        user,
        card_ts,
        channel,
    };
    let parsed;
    let value = match click.value.as_deref() {
        None | Some("") => {
            let Some(row) = row else {
                return Parsed::NeedsRow(key);
            };
            row
        }
        Some(raw) => match loads(raw) {
            Ok(v) => {
                parsed = v;
                &parsed
            }
            Err(_) => return Parsed::Rejected("malformed button value".to_owned()),
        },
    };
    match press_of(key, value) {
        Ok(press) => Parsed::Press(press),
        Err(why) => Parsed::Rejected(why),
    }
}

fn action_tail(click: &Click, tail: &str) -> Result<i64, String> {
    let action_id = click.action_id.clone().unwrap_or_else(|| "None".to_owned());
    let parts: Vec<&str> = action_id.split(':').collect();
    let idx = parts
        .get(1)
        .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        .and_then(|p| p.parse::<i64>().ok());
    match idx {
        Some(idx) if parts.len() == 3 && parts[0] == "card" && parts[2] == tail => Ok(idx),
        _ => Err(format!("unknown action_id {action_id:?}")),
    }
}

/// Whether the click's action_id ends in `:{word}`.
fn ends_with_word(click: &Click, word: &str) -> bool {
    click
        .action_id
        .as_deref()
        .is_some_and(|id| id.ends_with(&format!(":{word}")))
}

pub fn is_comment_action(click: &Click) -> bool {
    ends_with_word(click, COMMENT)
}

pub fn is_unclear_action(click: &Click) -> bool {
    ends_with_word(click, UNCLEAR)
}

pub fn is_more_action(click: &Click) -> bool {
    click
        .action_id
        .as_deref()
        .is_some_and(|id| id.starts_with(MORE_ACTION_PREFIX))
}

/// `parse_comment_open`: the row's key and the click's trigger.
pub fn parse_comment_open(click: &Click, owner: Option<&str>) -> Result<CommentOpen, String> {
    let idx = action_tail(click, COMMENT)?;
    let user = owner_check(click, owner)?;
    let (card_ts, channel) = where_of(click)?;
    let Some(trigger_id) = click.trigger_id.as_deref().filter(|t| !t.is_empty()) else {
        return Err("no trigger_id".to_owned());
    };
    Ok(CommentOpen {
        idx,
        user,
        card_ts,
        channel,
        trigger_id: trigger_id.to_owned(),
    })
}

/// `parse_unclear`: a 「모르겠음」 press's key; its row is read back like the comment path's.
pub fn parse_unclear(click: &Click, owner: Option<&str>) -> Result<Key, String> {
    let idx = action_tail(click, UNCLEAR)?;
    let user = owner_check(click, owner)?;
    let (card_ts, channel) = where_of(click)?;
    Ok(Key {
        idx,
        choice: UNCLEAR.to_owned(),
        user,
        card_ts,
        channel,
    })
}

/// `parse_more`: which lane of which card the owner asked to continue.
pub fn parse_more(click: &Click, owner: Option<&str>) -> Result<MorePress, String> {
    let action_id = click.action_id.clone().unwrap_or_else(|| "None".to_owned());
    let lane = action_id
        .strip_prefix(MORE_ACTION_PREFIX)
        .unwrap_or(&action_id);
    if lane == action_id || !MORE_LANES.contains(&lane) {
        return Err(format!("unknown action_id {action_id:?}"));
    }
    let user = owner_check(click, owner)?;
    let (card_ts, channel) = where_of(click)?;
    Ok(MorePress {
        lane: lane.to_owned(),
        user,
        card_ts,
        channel,
    })
}

/// `comment_metadata`: the modal's private_metadata — the row's key, nothing else.
pub fn comment_metadata(opened: &CommentOpen) -> String {
    crate::hook::pyfmt::dumps(
        &J::obj([
            ("card_ts", J::str(&opened.card_ts)),
            ("channel", J::str(&opened.channel)),
            ("idx", J::Int(opened.idx)),
        ]),
        true,
        false,
    )
}

/// A modal submission as the hook hands it over.
#[derive(Debug, Clone, Default)]
pub struct Submission {
    pub callback_id: Option<String>,
    pub user: Option<String>,
    pub private_metadata: Option<String>,
    /// `values[COMMENT_BLOCK_ID][COMMENT_ACTION_ID]`, when the modal sent one.
    pub text: Option<Py>,
}

/// `parse_comment_submit`: the owner's comment, the row's key from the modal's private metadata.
pub fn parse_comment_submit(
    sub: &Submission,
    owner: Option<&str>,
) -> Result<CommentSubmit, String> {
    if sub.callback_id.as_deref() != Some(COMMENT_CALLBACK_ID) {
        return Err("not the comment modal".to_owned());
    }
    let click = Click {
        user: sub.user.clone(),
        ..Click::default()
    };
    let user = owner_check(&click, owner)?;
    let malformed = || "malformed comment modal".to_owned();
    let meta = sub
        .private_metadata
        .as_deref()
        .and_then(|raw| loads(raw).ok())
        .ok_or_else(malformed)?;
    let card_ts = text_of(&meta, "card_ts").ok_or_else(malformed)?;
    let channel = text_of(&meta, "channel").ok_or_else(malformed)?;
    let idx = match meta.get("idx") {
        Ok(Some(Py::Int(i))) => *i,
        _ => return Err(malformed()),
    };
    let Some(Py::Str(text)) = sub.text.as_ref() else {
        return Err(malformed());
    };
    if card_ts.is_empty() || channel.is_empty() || idx < 0 {
        return Err(malformed());
    }
    let text = strip(text).to_owned();
    if text.is_empty() {
        return Err("empty comment".to_owned());
    }
    if text.chars().count() > COMMENT_MAX_CHARS {
        return Err(format!("comment over {COMMENT_MAX_CHARS} chars"));
    }
    Ok(CommentSubmit {
        idx,
        user,
        card_ts: card_ts.to_owned(),
        channel: channel.to_owned(),
        text,
    })
}

fn attrs_of(entry: &Py) -> Option<&Py> {
    match entry {
        Py::Dict(_) => match entry.get("attributes") {
            Ok(Some(a @ Py::Dict(_))) => Some(a),
            _ => None,
        },
        _ => None,
    }
}

fn same_int(found: Option<&Py>, want: i64) -> bool {
    #[allow(clippy::cast_precision_loss, clippy::float_cmp)]
    match found {
        Some(Py::Int(i)) => *i == want,
        Some(Py::Float(f)) => *f == want as f64,
        Some(Py::Bool(b)) => i64::from(*b) == want,
        _ => false,
    }
}

fn observed(entry: &Py) -> String {
    entry
        .get("observed_at")
        .ok()
        .flatten()
        .map_or_else(|| "None".to_owned(), Py::text)
}

/// `row_from_entries`: the card_row value for `(card_ts, idx)` out of `/events` entries — the
/// newest when a row was written twice. No such row is the reason, never a guess at a lane.
pub fn row_from_entries(entries: &Py, card_ts: &str, idx: i64) -> Result<Py, String> {
    let list = match entries {
        Py::List(items) => items.as_slice(),
        _ => &[],
    };
    let mut found: Option<&Py> = None;
    for entry in list {
        let Some(attrs) = attrs_of(entry) else {
            continue;
        };
        if text_of(attrs, "card_ts") == Some(card_ts)
            && same_int(attrs.get("idx").ok().flatten(), idx)
        {
            // `max` keeps the first of equal keys
            if found.is_none_or(|best| observed(entry) > observed(best)) {
                found = Some(entry);
            }
        }
    }
    let Some(entry) = found else {
        return Err(format!("card_row 가 없다: card_ts={card_ts} idx={idx}"));
    };
    match attrs_of(entry).and_then(|a| a.get("value").ok().flatten()) {
        Some(value @ Py::Dict(_)) => Ok(value.clone()),
        _ => Err(format!(
            "card_row 의 value 가 객체가 아니다: card_ts={card_ts} idx={idx}"
        )),
    }
}

/// `left_out_from_entries`: the rows `lane` of the card left out, `(idx, detail)` in idx order.
pub fn left_out_from_entries(
    entries: &Py,
    card_ts: &str,
    lane: &str,
) -> Result<Vec<(i64, Py)>, String> {
    let list = match entries {
        Py::List(items) => items.as_slice(),
        _ => &[],
    };
    let mut newest: Vec<(i64, &Py)> = Vec::new();
    for entry in list {
        let Some(attrs) = attrs_of(entry) else {
            continue;
        };
        if text_of(attrs, "card_ts") != Some(card_ts) || text_of(attrs, "lane") != Some(lane) {
            continue;
        }
        let Some(Py::Int(idx)) = attrs.get("idx").ok().flatten() else {
            continue;
        };
        match newest.iter_mut().find(|(i, _)| i == idx) {
            Some(slot) => {
                if observed(entry) >= observed(slot.1) {
                    slot.1 = entry;
                }
            }
            None => newest.push((*idx, entry)),
        }
    }
    newest.sort_by_key(|(i, _)| *i);
    let left: Vec<(i64, &Py)> = newest
        .into_iter()
        .filter(|(_, e)| {
            attrs_of(e)
                .and_then(|a| a.get("shown").ok().flatten())
                .is_some_and(|s| *s == Py::Bool(false))
        })
        .collect();
    if left.is_empty() {
        return Err(format!("넘긴 줄이 없다: card_ts={card_ts} lane={lane}"));
    }
    let mut out = Vec::new();
    for (idx, entry) in left {
        match attrs_of(entry).and_then(|a| a.get("detail").ok().flatten()) {
            Some(detail @ Py::Dict(_)) => out.push((idx, detail.clone())),
            _ => {
                return Err(format!(
                    "넘긴 줄에 detail 이 없다: card_ts={card_ts} lane={lane}"
                ));
            }
        }
    }
    Ok(out)
}

/// `sent_from_entries`: the card_more 사건 for `(card_ts, lane)` when the lane was already
/// continued — the newest one.
pub fn sent_from_entries(entries: &Py, card_ts: &str, lane: &str) -> Option<MoreSent> {
    let list = match entries {
        Py::List(items) => items.as_slice(),
        _ => &[],
    };
    let mut best: Option<&Py> = None;
    for entry in list {
        let Some(attrs) = attrs_of(entry) else {
            continue;
        };
        if text_of(attrs, "card_ts") == Some(card_ts)
            && text_of(attrs, "lane") == Some(lane)
            && best.is_none_or(|b| observed(entry) > observed(b))
        {
            best = Some(entry);
        }
    }
    let attrs = attrs_of(best?)?;
    let ts = text_of(attrs, "ts").filter(|t| !t.is_empty())?;
    match attrs.get("n").ok().flatten() {
        Some(Py::Int(n)) => Some(MoreSent {
            ts: ts.to_owned(),
            n: *n,
        }),
        _ => None,
    }
}

/// `session_name`: the engine's name for a Slack card.
pub fn session_name(channel: &str, ts: &str) -> String {
    format!("slack:{channel}:{ts}")
}

/// `note_path`: `wiki-0576` → `/vault/wiki/wiki-0576.md`.
pub fn note_path(label: &str) -> String {
    format!("/vault/wiki/{label}.md")
}

/// `answerable`: whether a press on the card posted at `card_ts` still counts.
pub fn answerable(card_ts: &str, now: f64, hours: f64) -> bool {
    card_ts
        .trim()
        .parse::<f64>()
        .is_ok_and(|ts| now - ts <= hours * 3600.0)
}

fn review_identity(row: &Py) -> Result<(String, String, Vec<String>), String> {
    let refused = || "review row without session or note".to_owned();
    let note = text_of(row, "note")
        .filter(|n| flat_label(n))
        .ok_or_else(refused)?;
    let session = text_of(row, "session")
        .filter(|s| !s.is_empty())
        .ok_or_else(refused)?;
    let sessions = match row.get("sessions") {
        Ok(Some(Py::List(items))) if !items.is_empty() => {
            items.iter().map(Py::to_j).collect::<Vec<_>>()
        }
        _ => vec![J::str(session)],
    };
    let sessions = sessions
        .into_iter()
        .map(|j| match j {
            J::Str(s) => s,
            other => crate::hook::pyfmt::dumps(&other, false, false),
        })
        .collect();
    Ok((note.to_owned(), session.to_owned(), sessions))
}

fn variants_of(row: &Py) -> J {
    match row.get("variants") {
        Ok(Some(v @ Py::List(_))) => v.to_j(),
        _ => J::Arr(Vec::new()),
    }
}

fn sessions_j(sessions: &[String]) -> J {
    J::Arr(sessions.iter().map(J::str).collect())
}

/// `comment_fields`: the card_comment 사건's fields for one submission on `row`.
pub fn comment_fields(submit: &CommentSubmit, row: &Py) -> Result<Vec<(String, J)>, String> {
    let mut out = fields([
        ("judge", J::str(OWNER)),
        ("card_ts", J::str(&submit.card_ts)),
        ("idx", J::Int(submit.idx)),
        ("text", J::str(&submit.text)),
    ]);
    match text_of(row, "lane") {
        Some("review") => {
            let (note, session, sessions) = review_identity(row)?;
            out.extend(fields([
                ("lane", J::str("review")),
                ("session_id", J::str(session)),
                ("sessions", sessions_j(&sessions)),
                ("note", J::str(note_path(&note))),
                (
                    "proposed_kind",
                    row.get("kind").ok().flatten().map_or(J::Null, Py::to_j),
                ),
            ]));
            Ok(out)
        }
        Some("repair") => {
            let subject = text_of(row, "subject")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "repair row without subject".to_owned())?;
            out.extend(fields([
                ("lane", J::str("repair")),
                ("subject", J::str(subject)),
                ("variants", variants_of(row)),
            ]));
            Ok(out)
        }
        other => Err(format!(
            "{} rows take no comment",
            other.map_or_else(|| "None".to_owned(), |l| format!("{l:?}"))
        )),
    }
}

/// `unclear_fields`: the card_unclear 사건's fields for one 「모르겠음」 press on `row`.
pub fn unclear_fields(key: &Key, row: &Py) -> Result<Vec<(String, J)>, String> {
    let mut out = fields([
        ("judge", J::str(OWNER)),
        ("card_ts", J::str(&key.card_ts)),
        ("idx", J::Int(key.idx)),
    ]);
    match text_of(row, "lane") {
        Some("review") => {
            let (note, session, sessions) = review_identity(row)?;
            let slot = text_of(row, "slot").unwrap_or("judge_reason");
            out.extend(fields([
                ("lane", J::str("review")),
                ("session_id", J::str(session)),
                ("sessions", sessions_j(&sessions)),
                ("note", J::str(note_path(&note))),
                (
                    "proposed_kind",
                    row.get("kind").ok().flatten().map_or(J::Null, Py::to_j),
                ),
                ("slot", J::str(slot)),
            ]));
            Ok(out)
        }
        Some("repair") => {
            let subject = text_of(row, "subject")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "repair row without subject".to_owned())?;
            out.extend(fields([
                ("lane", J::str("repair")),
                ("subject", J::str(subject)),
                ("variants", variants_of(row)),
                ("slot", J::str("judge_reason")),
            ]));
            Ok(out)
        }
        other => Err(format!(
            "{} rows take no unclear press",
            other.map_or_else(|| "None".to_owned(), |l| format!("{l:?}"))
        )),
    }
}

/// Everything a continued page leaves behind, in the order it is written.
pub struct MoreWrites {
    pub before: Vec<Record>,
    pub paths: Vec<String>,
    pub after: Vec<Record>,
}

fn joined<'a>(base: &[(&'a str, J)], extra: Vec<(&'a str, J)>) -> Vec<(&'a str, J)> {
    let mut pairs = base.to_vec();
    pairs.extend(extra);
    pairs
}

fn record<'a>(event: &str, pairs: impl IntoIterator<Item = (&'a str, J)>) -> Record {
    Record {
        event: event.to_owned(),
        fields: pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
    }
}

/// `more_writes`: the records one [더보기] page writes once it is posted at `new_ts`.
pub fn more_writes(
    page: &crate::card::view::press::Page,
    press: &MorePress,
    new_ts: &str,
    lang: &str,
) -> MoreWrites {
    let mut before = vec![record(
        "card_more",
        [
            ("card_ts", J::str(&press.card_ts)),
            ("lane", J::str(&press.lane)),
            ("ts", J::str(new_ts)),
            (
                "n",
                J::Int(i64::try_from(page.shown.len()).unwrap_or(i64::MAX)),
            ),
        ],
    )];
    before.extend(
        page.rows
            .iter()
            .map(|row| record("card_row", row.fields(new_ts))),
    );
    let mut after = Vec::new();
    let mut paths = Vec::new();
    if press.lane == "advice" {
        let proposals: Vec<&crate::card::types::Proposal> = page
            .shown
            .iter()
            .filter_map(|r| match &r.item {
                Item::Advice(p, _) => Some(p),
                _ => None,
            })
            .collect();
        paths = handover_paths(&proposals);
        for row in &page.shown {
            if let Item::Advice(p, _) = &row.item {
                let mut pairs = proposal_event_fields(p, lang, new_ts, row.idx);
                pairs.push(("more_of", J::str(&press.card_ts)));
                after.push(record("card_proposal", pairs));
            }
        }
    }
    if press.lane == "sample" {
        for PageRow { item, .. } in &page.shown {
            if let Item::Review(r, _) = item {
                before.push(record(
                    "verdict_sample_shown",
                    sample_shown_fields(r, new_ts),
                ));
            }
        }
    }
    MoreWrites {
        before,
        paths,
        after,
    }
}

/// `effects`: the one decision table — press in, what it does out. Pure: no I/O.
#[allow(clippy::too_many_lines)] // the plugin's effects table, one arm per lane and button
pub fn effects(press: &Press, delegated: Option<&Delegated>) -> Result<Vec<Effect>, String> {
    let key = &press.key;
    match &press.lane {
        Lane::Repair { subject, kind } => {
            if key.choice == "do" {
                return Ok(vec![Effect::ExecuteRepair {
                    subject: subject.clone(),
                    kind: *kind,
                }]);
            }
            let mut pairs = vec![
                ("card_ts", J::str(&key.card_ts)),
                ("idx", J::Int(key.idx)),
                ("choice", J::str(&key.choice)),
                ("subject", J::str(subject)),
            ];
            if *kind != RepairKind::Subject {
                pairs.push(("kind", J::str(kind.name())));
            }
            Ok(vec![Effect::Record(record("repair_reviewed", pairs))])
        }
        Lane::Advice { note } => {
            let verdict = Effect::Record(record(
                "card_verdict",
                [
                    ("card_ts", J::str(&key.card_ts)),
                    ("idx", J::Int(key.idx)),
                    ("choice", J::str(&key.choice)),
                ],
            ));
            if key.choice == "defer" {
                return Ok(vec![verdict]);
            }
            Ok(vec![
                verdict,
                Effect::Consumption {
                    session: session_name(&key.channel, &key.card_ts),
                    kind: if key.choice == "do" {
                        "used"
                    } else {
                        "contested"
                    }
                    .to_owned(),
                    paths: vec![note_path(note)],
                    judge: None,
                },
            ])
        }
        Lane::Review {
            session,
            sessions,
            note,
            kind,
            sample,
        } => {
            let path = note_path(note);
            let mut base = vec![
                ("note", J::str(&path)),
                ("proposed_kind", J::str(kind)),
                ("card_ts", J::str(&key.card_ts)),
            ];
            if *sample {
                base.push(("sample", J::str(SAMPLE_CONFIRM)));
            }
            let all: Vec<String> = if sessions.is_empty() {
                vec![session.clone()]
            } else {
                sessions.clone()
            };
            let with = |extra: Vec<(&'static str, J)>| joined(&base, extra);
            match key.choice.as_str() {
                "defer" => Ok(vec![Effect::Record(record(
                    "verdict_reviewed",
                    with(vec![
                        ("session_id", J::str(session)),
                        ("sessions", sessions_j(&all)),
                        ("choice", J::str("defer")),
                    ]),
                ))]),
                "delegate" => delegate_effects(session, &all, &path, &base, delegated),
                choice => {
                    let mut out = Vec::new();
                    for sid in &all {
                        let (to_kind, word) = if choice == "do" {
                            (kind.clone(), "agree")
                        } else {
                            (
                                if kind == "used" { "contested" } else { "used" }.to_owned(),
                                "flip",
                            )
                        };
                        out.push(Effect::Consumption {
                            session: sid.clone(),
                            kind: to_kind,
                            paths: vec![path.clone()],
                            judge: None,
                        });
                        out.push(Effect::Record(record(
                            "verdict_reviewed",
                            with(vec![("session_id", J::str(sid)), ("choice", J::str(word))]),
                        )));
                    }
                    Ok(out)
                }
            }
        }
    }
}

fn delegate_effects(
    session: &str,
    sessions: &[String],
    path: &str,
    base: &[(&str, J)],
    delegated: Option<&Delegated>,
) -> Result<Vec<Effect>, String> {
    let with = |extra: Vec<(&'static str, J)>| joined(base, extra);
    match delegated {
        None => Err("delegate press needs the delegated judgment".to_owned()),
        Some(Delegated::Failed(reason)) => Ok(vec![Effect::Record(record(
            "verdict_reviewed",
            with(vec![
                ("session_id", J::str(session)),
                ("choice", J::str("delegate")),
                ("judge", J::str(AGENT_DELEGATED)),
                ("error", J::str(reason)),
            ]),
        ))]),
        Some(Delegated::Judgment {
            kind,
            reason,
            comment_ids,
        }) => {
            let mut out = Vec::new();
            for sid in sessions {
                out.push(Effect::Consumption {
                    session: sid.clone(),
                    kind: kind.clone(),
                    paths: vec![path.to_owned()],
                    judge: Some(AGENT_DELEGATED.to_owned()),
                });
                out.push(Effect::Record(record(
                    "verdict_reviewed",
                    with(vec![
                        ("session_id", J::str(sid)),
                        ("choice", J::str("delegate")),
                        ("judge", J::str(AGENT_DELEGATED)),
                        ("kind", J::str(kind)),
                        ("reason", J::str(reason)),
                        (
                            "comment_ids",
                            J::Arr(comment_ids.iter().map(|i| J::Int(*i)).collect()),
                        ),
                    ]),
                )));
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click(action: &str, value: Option<&str>) -> Click {
        Click {
            action_id: Some(action.to_owned()),
            value: value.map(str::to_owned),
            user: Some("U1".to_owned()),
            channel: Some("C1".to_owned()),
            message_ts: Some("1.0".to_owned()),
            trigger_id: Some("T1".to_owned()),
        }
    }

    #[test]
    fn a_press_by_anyone_but_the_owner_is_a_reason_not_a_press() {
        let c = click("card:0:do", Some(r#"{"lane":"advice","note":"wiki-0576"}"#));
        assert!(matches!(
            parse_press(&c, Some("U1"), None),
            Parsed::Press(_)
        ));
        assert_eq!(
            parse_press(&c, Some("U2"), None),
            Parsed::Rejected("user U1 is not the owner".to_owned())
        );
    }

    #[test]
    fn a_valueless_button_asks_for_its_row_and_a_note_with_a_slash_is_refused() {
        let c = click("card:3:drop", None);
        assert!(matches!(
            parse_press(&c, Some("U1"), None),
            Parsed::NeedsRow(_)
        ));
        let bad = click("card:0:do", Some(r#"{"lane":"advice","note":"a/b"}"#));
        assert!(matches!(
            parse_press(&bad, Some("U1"), None),
            Parsed::Rejected(_)
        ));
    }

    /// C-MERGE-BATCH1: the Python card draws a batch row (`kind: concept-plural`) that this port
    /// does not know. It must refuse the press, never fall back to merging one bundle by name.
    #[test]
    fn a_batch_row_press_is_refused_until_this_port_draws_the_row() {
        let c = click(
            "card:0:do",
            Some(
                r#"{"lane":"repair","subject":"concept-plural-batch","variants":["a","b"],"kind":"concept-plural"}"#,
            ),
        );
        assert!(matches!(
            parse_press(&c, Some("U1"), None),
            Parsed::Rejected(_)
        ));
    }

    #[test]
    fn a_delegate_press_is_the_review_lanes_alone() {
        let c = click(
            "card:0:delegate",
            Some(r#"{"lane":"advice","note":"wiki-1"}"#),
        );
        assert_eq!(
            parse_press(&c, Some("U1"), None),
            Parsed::Rejected("advice lane has no delegate".to_owned())
        );
    }
}
