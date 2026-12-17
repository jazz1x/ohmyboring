//! `drudge card press <file>` (`agents/hermes/plugins/boring-card/__init__.py`'s `_handler` and
//! `_view_handler`): one button press or one modal submission, from the event the shell hook
//! wrote to the edit of the card.
//!
//! The order of the calls is the plugin's: the claim, the 「진행 중」 mark, the effects folded in
//! order and stopped at the first failure, then the pressed row. Two things differ on purpose.
//! The claim is a file held under `flock` (a press is a process of its own now, and two presses
//! race across processes, not threads), and a press that fails also leaves one `card_press_failed`
//! 사건 — the hook that started it is long gone, so its return value cannot say so.

use super::delegate::{Seat, judge};
use super::live::Live;
use super::parse::{
    Click, Parsed, Submission, answerable, comment_fields, comment_metadata, effects,
    is_comment_action, is_more_action, is_unclear_action, left_out_from_entries, more_writes,
    parse_comment_open, parse_comment_submit, parse_more, parse_press, parse_unclear,
    row_from_entries, sent_from_entries, session_name, unclear_fields,
};
use super::types::{
    Delegated, Effect, Key, Lane, MorePress, Outcome as Mark, Press, Record, RepairResult, RowRef,
    fields,
};
use crate::card::config;
use crate::card::py::Py;
use crate::card::pyjson::loads;
use crate::card::view::press::{
    MoreOutcome, comment_modal, fit_page, mark_pressed, more_progress, page_rows, page_title,
    received_outcome, replace_row, row_pressed, row_progress,
};
use crate::card::wire::decode;
use crate::hook::pyfmt::{J, collapse};
use crate::hook::{Env, Outcome};
use crate::slack;
use crate::weekly::Clock;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

const TAG: &str = "boring-card";

/// Where the press keeps what must outlive it: the events the hook wrote, the claims, the log.
pub fn state_dir(env: &Env) -> PathBuf {
    env.nonempty("BORING_PRESS_STATE_DIR").map_or_else(
        || PathBuf::from(env.under_home(".cache/oh-my-boring/card-press")),
        PathBuf::from,
    )
}

/// One claimed press: the lock stays held until the process ends, so a crash releases it. The
/// file says `done` once the press's effects ran — a press that ran them is never run again.
struct Claim {
    file: File,
}

impl Claim {
    /// `None` when the press is taken: another process holds it, or it already ran.
    fn take(dir: &Path, name: &str) -> std::io::Result<Option<Self>> {
        std::fs::create_dir_all(dir)?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(name))?;
        if file.try_lock().is_err() {
            return Ok(None);
        }
        let mut seen = String::new();
        file.read_to_string(&mut seen)?;
        if seen.trim() == "done" {
            return Ok(None);
        }
        Ok(Some(Self { file }))
    }

    /// The effects ran: from now on the claim stays, even if the card could not be edited.
    fn done(&mut self) -> std::io::Result<()> {
        self.file.set_len(0)?;
        self.file.write_all(b"done")?;
        self.file.sync_all()
    }
}

fn text_of<'a>(py: &'a Py, key: &str) -> Option<&'a str> {
    match py.get(key) {
        Ok(Some(Py::Str(s))) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// What the hook wrote: the event's type and its payload.
struct Event {
    kind: String,
    payload: Py,
}

fn read_event(path: &Path) -> Result<Event, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let doc = decode(&bytes).map_err(|_| "the event file is not JSON".to_owned())?;
    let kind = text_of(&doc, "event_type")
        .ok_or("the event file has no event_type")?
        .to_owned();
    let payload = doc
        .get("payload")
        .ok()
        .flatten()
        .filter(|p| matches!(p, Py::Dict(_)))
        .cloned()
        .ok_or("the event file has no payload")?;
    Ok(Event { kind, payload })
}

fn click_of(payload: &Py) -> Click {
    let own = |key: &str| text_of(payload, key).map(str::to_owned);
    Click {
        action_id: own("action_id"),
        value: own("value"),
        user: own("user_id"),
        channel: own("channel_id"),
        message_ts: own("message_ts"),
        trigger_id: own("trigger_id"),
    }
}

fn submission_of(payload: &Py) -> Submission {
    let own = |key: &str| text_of(payload, key).map(str::to_owned);
    let text = payload
        .get("values")
        .ok()
        .flatten()
        .and_then(|v| v.get(super::types::COMMENT_BLOCK_ID).ok().flatten())
        .and_then(|b| b.get(super::types::COMMENT_ACTION_ID).ok().flatten())
        .cloned();
    Submission {
        callback_id: own("callback_id"),
        user: own("user_id"),
        private_metadata: own("private_metadata"),
        text,
    }
}

fn blocks_of(payload: &Py) -> Vec<J> {
    match payload.get("message_blocks") {
        Ok(Some(Py::List(items))) => items.iter().map(Py::to_j).collect(),
        _ => Vec::new(),
    }
}

/// What a card edit needs to name the card.
#[allow(clippy::struct_field_names)] // the plugin's own names for the three things that find a row
struct Card<'a> {
    channel: &'a str,
    card_ts: &'a str,
    idx: i64,
}

struct Handler<'a> {
    env: &'a Env,
    live: Live<'a>,
    owner: String,
    lang: String,
    seat: &'a Seat,
    /// The epoch second the press is judged at.
    now: f64,
    answerable_hours: f64,
    row_window: String,
    state: PathBuf,
    out: Outcome,
}

impl Handler<'_> {
    fn log(&mut self, line: &str) {
        self.out.warn(&format!("{TAG}: {line}"));
    }

    /// The press ended badly: its line in the log and one 사건 the next reader can find.
    async fn failed(&mut self, stage: &str, card: &Card<'_>, reason: &str) {
        let record = Record {
            event: "card_press_failed".to_owned(),
            fields: fields([
                ("stage", J::str(stage)),
                ("card_ts", J::str(card.card_ts)),
                ("idx", J::Int(card.idx)),
                ("reason", J::str(collapse(reason))),
            ]),
        };
        if let Err(e) = self.live.record(&record, &mut self.out).await {
            self.log(&format!("card_press_failed could not be recorded — {e}"));
        }
    }

    /// The card as Slack holds it now — the door may have settled another row since the click.
    /// When it cannot be read the click's snapshot stands in, and the log says so.
    async fn current_blocks(&mut self, card: &Card<'_>, snapshot: &[J]) -> Vec<J> {
        let said = match slack::history_text(self.env, card.channel, card.card_ts).await {
            Ok(text) => text,
            Err(e) => {
                self.log(&format!(
                    "press card_ts={} re-read failed, using the click's card — {}",
                    card.card_ts, e.text
                ));
                return snapshot.to_vec();
            }
        };
        let found = loads(&said)
            .ok()
            .and_then(|doc| match doc.get("messages") {
                Ok(Some(Py::List(messages))) => messages
                    .iter()
                    .find(|m| text_of(m, "ts") == Some(card.card_ts))
                    .cloned(),
                _ => None,
            })
            .and_then(|m| match m.get("blocks") {
                Ok(Some(Py::List(blocks))) if !blocks.is_empty() => {
                    Some(blocks.iter().map(Py::to_j).collect::<Vec<_>>())
                }
                _ => None,
            });
        if let Some(blocks) = found {
            return blocks;
        }
        self.log(&format!(
            "press card_ts={} not in the re-read, using the click's card",
            card.card_ts
        ));
        snapshot.to_vec()
    }

    /// One chat.update of the card: the pressed row's own blocks spliced into the card as Slack
    /// holds it now. A refused value or a failed call is one log line, never a dead press.
    async fn put(&mut self, card: &Card<'_>, current: &[J], row: &[J]) {
        let blocks = match replace_row(current, card.idx, row) {
            Ok(blocks) => blocks,
            Err(reason) => {
                self.log(&format!(
                    "press card_ts={} idx={} could not re-render the card — {reason}",
                    card.card_ts, card.idx
                ));
                return;
            }
        };
        if let Err(e) = slack::chat_update(self.env, card.channel, card.card_ts, &blocks).await {
            self.log(&format!(
                "press card_ts={} idx={} chat_update failed — {}",
                card.card_ts, card.idx, e.text
            ));
        }
    }

    async fn push(&mut self, card: &Card<'_>, snapshot: &[J], row: Result<Vec<J>, String>) {
        match row {
            Err(reason) => self.log(&format!(
                "press card_ts={} idx={} could not re-render the card — {reason}",
                card.card_ts, card.idx
            )),
            Ok(row) => {
                let _held = self.card_lock(card.card_ts);
                let current = self.current_blocks(card, snapshot).await;
                self.put(card, &current, &row).await;
            }
        }
    }

    /// One card is read and written back by one press at a time: another row's press in another
    /// process would otherwise read the card before this one's write and write it back without
    /// this row's mark. The lock is held until the guard drops; a lock that cannot be taken is
    /// logged and the press goes on without it (the card edit is not worth a dead press).
    fn card_lock(&mut self, card_ts: &str) -> Option<File> {
        let dir = self.state.join("cards");
        let opened = std::fs::create_dir_all(&dir).and_then(|()| {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join(format!("card-{card_ts}.lock")))?;
            file.lock()?;
            Ok(file)
        });
        match opened {
            Ok(file) => Some(file),
            Err(e) => {
                self.log(&format!("card {card_ts} lock not taken — {e}"));
                None
            }
        }
    }

    /// One outcome on one row of the card as Slack holds it now — the row keeps its buttons for a
    /// failure or a received comment.
    async fn show(&mut self, card: &Card<'_>, outcome: &Mark) {
        let _held = self.card_lock(card.card_ts);
        let current = self.current_blocks(card, &[]).await;
        match row_progress(&current, card.idx, outcome, &self.lang) {
            Err(reason) => self.log(&format!(
                "press card_ts={} idx={} could not re-render the card — {reason}",
                card.card_ts, card.idx
            )),
            Ok(row) => self.put(card, &current, &row).await,
        }
    }

    async fn read_row(&mut self, card_ts: &str, idx: i64) -> Result<Py, String> {
        let window = self.row_window.clone();
        let entries = self
            .live
            .fetch_events("card_row", &window)
            .await
            .map_err(|e| collapse(&e))?;
        row_from_entries(&entries, card_ts, idx)
    }

    fn strings(&self) -> &'static crate::card::i18n::Strings {
        crate::card::i18n::strings(&self.lang)
    }

    fn fresh(&mut self, card_ts: &str, what: &str) -> bool {
        if answerable(card_ts, self.now, self.answerable_hours) {
            return true;
        }
        let hours = self.answerable_hours;
        self.log(&format!(
            "{what} card_ts={card_ts} refused — the card is older than {hours}h"
        ));
        false
    }

    // ───────────────────────── 모르겠음 · 💬 ─────────────────────────

    async fn unclear(&mut self, click: &Click) {
        let key = match parse_unclear(click, Some(&self.owner)) {
            Ok(key) => key,
            Err(why) => return self.log(&format!("unclear press rejected — {why}")),
        };
        if !self.fresh(&key.card_ts, "unclear press") {
            return;
        }
        let card = Card {
            channel: &key.channel,
            card_ts: &key.card_ts,
            idx: key.idx,
        };
        let row = match self.read_row(&key.card_ts, key.idx).await {
            Ok(row) => row,
            Err(why) => {
                self.log(&format!(
                    "unclear card_ts={} idx={} row unread — {why}",
                    key.card_ts, key.idx
                ));
                self.failed("row_unread", &card, &why).await;
                let mark = Mark::Failed(self.strings().row_unread_reason.to_owned());
                return self.show(&card, &mark).await;
            }
        };
        let fields = match unclear_fields(&key, &row) {
            Ok(fields) => fields,
            Err(why) => {
                self.log(&format!(
                    "unclear card_ts={} idx={} refused — {why}",
                    key.card_ts, key.idx
                ));
                self.failed("row_refused", &card, &why).await;
                return self.show(&card, &Mark::Failed(why)).await;
            }
        };
        let record = Record {
            event: "card_unclear".to_owned(),
            fields,
        };
        if let Err(e) = self.live.record(&record, &mut self.out).await {
            let why = collapse(&e.to_string());
            self.log(&format!(
                "unclear card_ts={} idx={} not recorded — {why}",
                key.card_ts, key.idx
            ));
            self.failed("not_recorded", &card, &why).await;
            return self.show(&card, &Mark::Failed(why)).await;
        }
        let mark = Mark::Received(self.strings().button_unclear.to_owned());
        let received = match &mark {
            Mark::Received(text) => received_outcome(text),
            other => other.clone(),
        };
        self.show(&card, &received).await;
    }

    async fn open_comment(&mut self, click: &Click) {
        let opened = match parse_comment_open(click, Some(&self.owner)) {
            Ok(opened) => opened,
            Err(why) => return self.log(&format!("comment press rejected — {why}")),
        };
        if !self.fresh(&opened.card_ts, "comment press") {
            return;
        }
        let view = comment_modal(&comment_metadata(&opened), &self.lang);
        if let Err(e) = slack::views_open(self.env, &opened.trigger_id, &view).await {
            self.log(&format!(
                "comment card_ts={} idx={} views_open failed — {}",
                opened.card_ts, opened.idx, e.text
            ));
            let card = Card {
                channel: &opened.channel,
                card_ts: &opened.card_ts,
                idx: opened.idx,
            };
            self.failed("views_open", &card, &e.text).await;
            let mark = Mark::Failed(self.strings().comment_open_failed_reason.to_owned());
            self.show(&card, &mark).await;
        }
    }

    async fn submit_comment(&mut self, sub: &Submission) {
        let submit = match parse_comment_submit(sub, Some(&self.owner)) {
            Ok(submit) => submit,
            Err(why) => return self.log(&format!("comment rejected — {why}")),
        };
        if !self.fresh(&submit.card_ts, "comment") {
            return;
        }
        let card = Card {
            channel: &submit.channel,
            card_ts: &submit.card_ts,
            idx: submit.idx,
        };
        let row = match self.read_row(&submit.card_ts, submit.idx).await {
            Ok(row) => row,
            Err(why) => {
                self.log(&format!(
                    "comment card_ts={} idx={} row unread — {why}",
                    submit.card_ts, submit.idx
                ));
                self.failed("row_unread", &card, &why).await;
                let mark = Mark::Failed(self.strings().row_unread_reason.to_owned());
                return self.show(&card, &mark).await;
            }
        };
        let fields = match comment_fields(&submit, &row) {
            Ok(fields) => fields,
            Err(why) => {
                self.log(&format!(
                    "comment card_ts={} idx={} refused — {why}",
                    submit.card_ts, submit.idx
                ));
                self.failed("row_refused", &card, &why).await;
                return self.show(&card, &Mark::Failed(why)).await;
            }
        };
        let record = Record {
            event: "card_comment".to_owned(),
            fields,
        };
        if let Err(e) = self.live.record(&record, &mut self.out).await {
            let why = collapse(&e.to_string());
            self.log(&format!(
                "comment card_ts={} idx={} not recorded — {why}",
                submit.card_ts, submit.idx
            ));
            self.failed("not_recorded", &card, &why).await;
            return self.show(&card, &Mark::Failed(why)).await;
        }
        self.show(&card, &received_outcome(&submit.text)).await;
    }

    // ───────────────────────── 더보기 ─────────────────────────

    /// The lane's [더보기] line on the card as Slack holds it now, settled: only that block changes.
    async fn settle_more(&mut self, press: &MorePress, outcome: &MoreOutcome, snapshot: &[J]) {
        let card = Card {
            channel: &press.channel,
            card_ts: &press.card_ts,
            idx: 0,
        };
        let _held = self.card_lock(card.card_ts);
        let current = self.current_blocks(&card, snapshot).await;
        let blocks = match more_progress(&current, &press.lane, outcome, &self.lang) {
            Ok(blocks) => blocks,
            Err(reason) => {
                return self.log(&format!(
                    "card_ts={} lane={} [더보기] line not settled — {reason}",
                    press.card_ts, press.lane
                ));
            }
        };
        if let Err(e) = slack::chat_update(self.env, &press.channel, &press.card_ts, &blocks).await
        {
            self.log(&format!(
                "card_ts={} lane={} [더보기] chat_update failed — {}",
                press.card_ts, press.lane, e.text
            ));
        }
    }

    async fn write_page(
        &mut self,
        writes: &super::parse::MoreWrites,
        session: &str,
    ) -> Result<(), String> {
        for record in &writes.before {
            self.live
                .record(record, &mut self.out)
                .await
                .map_err(|e| e.to_string())?;
        }
        if !writes.paths.is_empty() {
            self.live.handover(session, &writes.paths).await?;
        }
        for record in &writes.after {
            self.live
                .record(record, &mut self.out)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // the plugin's `_more`, read → page → post → record, in its order
    async fn more(&mut self, click: &Click, snapshot: &[J]) {
        let press = match parse_more(click, Some(&self.owner)) {
            Ok(press) => press,
            Err(why) => return self.log(&format!("more press rejected — {why}")),
        };
        if !self.fresh(&press.card_ts, "more press") {
            return;
        }
        let name = format!("more-{}-{}", press.card_ts, press.lane);
        let mut claim = match Claim::take(&self.state.join("claims"), &name) {
            Ok(Some(claim)) => claim,
            Ok(None) => {
                return self.log(&format!(
                    "more press card_ts={} lane={} refused — already taken",
                    press.card_ts, press.lane
                ));
            }
            Err(e) => {
                let card = Card {
                    channel: &press.channel,
                    card_ts: &press.card_ts,
                    idx: 0,
                };
                self.claim_failed(&card, "more press", &e).await;
                let failed = MoreOutcome::Failed(collapse(&e.to_string()));
                return self.settle_more(&press, &failed, snapshot).await;
            }
        };
        let card = Card {
            channel: &press.channel,
            card_ts: &press.card_ts,
            idx: 0,
        };
        let window = self.row_window.clone();
        let read = async {
            let sent = self.live.fetch_events("card_more", &window).await?;
            if let Some(sent) = sent_from_entries(&sent, &press.card_ts, &press.lane) {
                return Ok(Err(sent));
            }
            let rows = self.live.fetch_events("card_row", &window).await?;
            left_out_from_entries(&rows, &press.card_ts, &press.lane).map(Ok)
        }
        .await;
        let left = match read {
            Ok(Err(sent)) => {
                return self
                    .settle_more(&press, &MoreOutcome::Sent(sent.n), snapshot)
                    .await;
            }
            Ok(Ok(left)) => left,
            Err(why) => {
                self.log(&format!(
                    "more card_ts={} lane={} rows unread — {why}",
                    press.card_ts, press.lane
                ));
                self.failed("row_unread", &card, &why).await;
                let reason = self.strings().row_unread_reason.to_owned();
                return self
                    .settle_more(&press, &MoreOutcome::Failed(reason), snapshot)
                    .await;
            }
        };
        // a left-out row that does not rebuild is a row nobody can read: the plugin's
        // `_read_more_inputs` answers it as RowUnread, in the owner's words
        let rows = match page_rows(&press.lane, &left) {
            Ok(rows) => rows,
            Err(why) => {
                self.log(&format!(
                    "more card_ts={} lane={} rows unread — {}",
                    press.card_ts,
                    press.lane,
                    collapse(&why)
                ));
                self.failed("row_unread", &card, &why).await;
                let reason = self.strings().row_unread_reason.to_owned();
                return self
                    .settle_more(&press, &MoreOutcome::Failed(reason), snapshot)
                    .await;
            }
        };
        let page = (|| {
            let links = config::note_links(self.env, &mut Outcome::default())
                .map_err(|_| "note_links".to_owned())?;
            fit_page(&press.lane, &rows, &self.lang, &links)
        })();
        let page = match page {
            Ok(page) => page,
            Err(why) => {
                self.log(&format!(
                    "more card_ts={} lane={} page refused — {why}",
                    press.card_ts, press.lane
                ));
                self.failed("page_refused", &card, &why).await;
                return self
                    .settle_more(&press, &MoreOutcome::Failed(collapse(&why)), snapshot)
                    .await;
            }
        };
        let title = page_title(&press.lane, &self.lang).unwrap_or_default();
        let posted = match slack::post_to(self.env, &press.channel, &page.blocks, title).await {
            Ok(posted) => posted,
            Err(e) => {
                self.log(&format!(
                    "more card_ts={} lane={} post failed — {}",
                    press.card_ts, press.lane, e.text
                ));
                self.failed("post_failed", &card, &e.text).await;
                return self
                    .settle_more(&press, &MoreOutcome::Failed(collapse(&e.text)), snapshot)
                    .await;
            }
        };
        if let Err(e) = claim.done() {
            self.log(&format!("more claim not kept — {e}"));
        }
        let new_ts = match &posted {
            serde_json::Value::String(ts) => ts.clone(),
            other => other.to_string(),
        };
        let writes = more_writes(&page, &press, &new_ts, &self.lang);
        if let Err(why) = self
            .write_page(&writes, &session_name(&press.channel, &new_ts))
            .await
        {
            self.log(&format!(
                "more card_ts={} lane={} page {new_ts} records failed — {why}",
                press.card_ts, press.lane
            ));
            self.failed("page_records", &card, &why).await;
        }
        let n = i64::try_from(page.shown.len()).unwrap_or(i64::MAX);
        self.settle_more(&press, &MoreOutcome::Sent(n), snapshot)
            .await;
    }

    // ───────────────────────── 보통 누름 ─────────────────────────

    async fn press(&mut self, click: &Click, snapshot: &[J]) {
        let mut parsed = parse_press(click, Some(&self.owner), None);
        if let Parsed::Rejected(why) = &parsed {
            return self.log(&format!("press rejected — {why}"));
        }
        let card_ts = match &parsed {
            Parsed::Press(p) => p.key.card_ts.clone(),
            Parsed::NeedsRow(k) => k.card_ts.clone(),
            Parsed::Rejected(_) => return,
        };
        if !self.fresh(&card_ts, "press") {
            return;
        }
        // No card in the click (over 256 KiB, or a hermes without the patch's blocks): the plugin
        // would refuse the press; here the card is read from Slack. Unreadable stays empty, and an
        // empty card is refused below — nothing is ever written from blocks that were not read.
        let fetched;
        let snapshot: &[J] = if snapshot.is_empty() {
            let (channel, idx) = match &parsed {
                Parsed::Press(p) => (p.key.channel.clone(), p.key.idx),
                Parsed::NeedsRow(k) => (k.channel.clone(), k.idx),
                Parsed::Rejected(_) => return,
            };
            let card = Card {
                channel: &channel,
                card_ts: &card_ts,
                idx,
            };
            fetched = self.current_blocks(&card, &[]).await;
            if fetched.is_empty() {
                // nothing to write the mark on: the 사건 is all this press can leave
                self.log(&format!(
                    "press card_ts={card_ts} idx={idx} refused — the card could not be read"
                ));
                self.failed("card_unread", &card, "the card could not be read")
                    .await;
                return;
            }
            &fetched
        } else {
            snapshot
        };
        if let Parsed::NeedsRow(key) = &parsed {
            let card = Card {
                channel: &key.channel,
                card_ts: &key.card_ts,
                idx: key.idx,
            };
            let row = match self.read_row(&key.card_ts, key.idx).await {
                Ok(row) => row,
                Err(why) => {
                    self.log(&format!(
                        "press card_ts={} idx={} row unread — {why}",
                        key.card_ts, key.idx
                    ));
                    self.failed("row_unread", &card, &why).await;
                    let failed = Mark::Failed(self.strings().row_unread_reason.to_owned());
                    let shown = row_progress(snapshot, key.idx, &failed, &self.lang);
                    return self.push(&card, snapshot, shown).await;
                }
            };
            parsed = parse_press(click, Some(&self.owner), Some(&row));
        }
        let press = match parsed {
            Parsed::Press(press) => press,
            Parsed::Rejected(why) => return self.log(&format!("press rejected — {why}")),
            Parsed::NeedsRow(_) => return,
        };
        let name = format!("press-{}-{}", press.key.card_ts, press.key.idx);
        let mut claim = match Claim::take(&self.state.join("claims"), &name) {
            Ok(Some(claim)) => claim,
            Ok(None) => {
                return self.log(&format!(
                    "press card_ts={} idx={} refused — already pressed",
                    press.key.card_ts, press.key.idx
                ));
            }
            Err(e) => {
                let card = Card {
                    channel: &press.key.channel,
                    card_ts: &press.key.card_ts,
                    idx: press.key.idx,
                };
                self.claim_failed(&card, "press", &e).await;
                let failed = Mark::Failed(collapse(&e.to_string()));
                let shown = row_progress(snapshot, press.key.idx, &failed, &self.lang);
                return self.push(&card, snapshot, shown).await;
            }
        };
        if let Err(reason) = mark_pressed(snapshot, &press, &self.lang, None) {
            return self.log(&format!(
                "press card_ts={} idx={} refused — {reason}",
                press.key.card_ts, press.key.idx
            ));
        }
        self.run_press(&press, snapshot, &mut claim).await;
    }

    async fn run_press(&mut self, press: &Press, snapshot: &[J], claim: &mut Claim) {
        let key: &Key = &press.key;
        let card = Card {
            channel: &key.channel,
            card_ts: &key.card_ts,
            idx: key.idx,
        };
        let row = RowRef {
            channel: key.channel.clone(),
            card_ts: key.card_ts.clone(),
            idx: key.idx,
        };
        let pending = row_progress(snapshot, key.idx, &Mark::Pending, &self.lang);
        self.push(&card, snapshot, pending).await;
        let delegated = if matches!(press.lane, Lane::Review { .. }) && key.choice == "delegate" {
            Some(judge(press, &self.live, self.seat).await)
        } else {
            None
        };
        let list: Vec<Effect> = match effects(press, delegated.as_ref()) {
            Ok(list) => list,
            Err(why) => {
                return self.log(&format!(
                    "press card_ts={} idx={} {why}",
                    key.card_ts, key.idx
                ));
            }
        };
        let mut results: Vec<RepairResult> = Vec::new();
        let total = list.len();
        for (i, effect) in list.iter().enumerate() {
            match self.live.apply(effect, &row, &mut self.out).await {
                Ok(Some(result)) => results.push(result),
                Ok(None) => {}
                Err(e) => {
                    let reason = collapse(&e);
                    let reason = if reason.is_empty() {
                        "Error".to_owned()
                    } else {
                        reason
                    };
                    let shown =
                        row_progress(snapshot, key.idx, &Mark::Failed(reason.clone()), &self.lang);
                    self.push(&card, snapshot, shown).await;
                    self.log(&format!(
                        "press card_ts={} idx={} effect={} failed — {} effect(s) skipped — {e}",
                        key.card_ts,
                        key.idx,
                        effect_name(effect),
                        total - i - 1
                    ));
                    self.failed("effect", &card, &reason).await;
                    return;
                }
            }
        }
        if let Err(e) = claim.done() {
            self.log(&format!("press claim not kept — {e}"));
        }
        for result in &results {
            match result {
                RepairResult::Done { .. } => {}
                RepairResult::Failed { reason, .. } | RepairResult::Unanswered { reason } => {
                    self.log(&format!(
                        "press card_ts={} idx={} execute_repair failed — {reason}",
                        key.card_ts, key.idx
                    ));
                }
            }
        }
        self.log(&format!(
            "press card_ts={} idx={} {} {} applied",
            key.card_ts,
            key.idx,
            press.lane.name(),
            key.choice
        ));
        let repair = results.first();
        if matches!(
            repair,
            Some(RepairResult::Done {
                kind: crate::card::types::RepairKind::Subject,
                ..
            })
        ) {
            // The door committed the merge and rereads in the background; it settles this row
            // itself when the reread ends, so the row stays "in progress" until then.
            return;
        }
        if let Some(Delegated::Failed(reason)) = &delegated {
            // The model could not answer: the 사건 line is out and no edge was written. The claim
            // is let go so the owner can press again.
            if let Err(e) = claim.release() {
                self.log(&format!("press claim not released — {e}"));
            }
            let shown = row_progress(snapshot, key.idx, &Mark::Failed(reason.clone()), &self.lang);
            self.push(&card, snapshot, shown).await;
            self.failed("delegation", &card, reason).await;
            return;
        }
        let shown = row_pressed(snapshot, press, &self.lang, repair, self.live.now);
        self.push(&card, snapshot, shown).await;
    }
}

impl Handler<'_> {
    /// A press that cannot start (a setting does not parse): the 사건 is written always, and the
    /// row says so whenever the card can be read — nothing is applied, so the buttons stay.
    async fn refuse_setup(&mut self, kind: &str, payload: &Py, why: &str) {
        self.log(&format!("press cannot start — {why}"));
        let reason = collapse(why);
        if kind == "view_submission" {
            let Ok(submit) = parse_comment_submit(&submission_of(payload), Some(&self.owner))
            else {
                return;
            };
            if !self.fresh(&submit.card_ts, "comment") {
                return;
            }
            let card = Card {
                channel: &submit.channel,
                card_ts: &submit.card_ts,
                idx: submit.idx,
            };
            self.failed("setup", &card, &reason).await;
            self.show(&card, &Mark::Failed(reason)).await;
            return;
        }
        let click = click_of(payload);
        let snapshot = blocks_of(payload);
        if is_more_action(&click) {
            let Ok(press) = parse_more(&click, Some(&self.owner)) else {
                return;
            };
            if !self.fresh(&press.card_ts, "more press") {
                return;
            }
            let card = Card {
                channel: &press.channel,
                card_ts: &press.card_ts,
                idx: 0,
            };
            self.failed("setup", &card, &reason).await;
            self.settle_more(&press, &MoreOutcome::Failed(reason), &snapshot)
                .await;
            return;
        }
        let key = if is_comment_action(&click) {
            parse_comment_open(&click, Some(&self.owner)).map(|o| (o.channel, o.card_ts, o.idx))
        } else if is_unclear_action(&click) {
            parse_unclear(&click, Some(&self.owner)).map(|k| (k.channel, k.card_ts, k.idx))
        } else {
            match parse_press(&click, Some(&self.owner), None) {
                Parsed::Press(p) => Ok((p.key.channel, p.key.card_ts, p.key.idx)),
                Parsed::NeedsRow(k) => Ok((k.channel, k.card_ts, k.idx)),
                Parsed::Rejected(why) => Err(why),
            }
        };
        let Ok((channel, card_ts, idx)) = key else {
            return;
        };
        if !self.fresh(&card_ts, "press") {
            return;
        }
        let card = Card {
            channel: &channel,
            card_ts: &card_ts,
            idx,
        };
        self.failed("setup", &card, &reason).await;
        if snapshot.is_empty() {
            self.show(&card, &Mark::Failed(reason)).await;
        } else {
            let shown = row_progress(&snapshot, idx, &Mark::Failed(reason), &self.lang);
            self.push(&card, &snapshot, shown).await;
        }
    }

    /// The claims folder cannot be made or opened: the press does not run and leaves its 사건;
    /// the caller marks the row.
    async fn claim_failed(&mut self, card: &Card<'_>, what: &str, e: &std::io::Error) {
        self.log(&format!("{what} cannot claim — {e}"));
        let reason = collapse(&e.to_string());
        self.failed("claim", card, &reason).await;
    }
}

impl Claim {
    fn release(&mut self) -> std::io::Result<()> {
        self.file.set_len(0)?;
        self.file.sync_all()
    }
}

fn effect_name(effect: &Effect) -> String {
    match effect {
        Effect::Record(r) => format!("record({})", r.event),
        Effect::Consumption { .. } => "consumption".to_owned(),
        Effect::ExecuteRepair { .. } => "execute_repair".to_owned(),
    }
}

/// `drudge card press <file>`: the event file, read and removed; the exit code is 0 when the
/// press was handled (whatever it showed the owner) and 1 when it could not even start.
#[allow(clippy::too_many_lines)] // setup, then the one dispatch on the event's kind
pub async fn run(env: &Env, file: &Path, clock: Clock, seat: &Seat) -> Outcome {
    let mut out = Outcome::default();
    // what earlier presses and a crashed hook left behind, before this press adds its own
    let tidied = super::tidy::tidy(&state_dir(env), std::time::SystemTime::now());
    if tidied.removed > 0 || tidied.log_cut {
        out.warn(&format!(
            "{TAG}: tidied {} old state file(s){}",
            tidied.removed,
            if tidied.log_cut {
                ", press.log cut"
            } else {
                ""
            }
        ));
    }
    let event = read_event(file);
    // the file holds a click; nothing waits for it after this read
    let _ = std::fs::remove_file(file);
    let event = match event {
        Ok(event) => event,
        Err(why) => {
            out.warn(&format!("{TAG}: {why}"));
            out.exit = 1;
            return out;
        }
    };
    let Some(owner) = env.nonempty("SECRETARY_OWNER_ID").map(str::to_owned) else {
        out.warn(&format!(
            "{TAG}: SECRETARY_OWNER_ID is not set — refusing the press; without an owner check no press is trustworthy"
        ));
        out.exit = 1;
        return out;
    };
    let now = clock.now();
    // A setting that does not parse refuses the press — but the refusal is still a 사건 and a mark
    // on the row, so the settings read here fall back to their defaults for that.
    let mut refused: Option<String> = None;
    let live = match Live::new(env, now) {
        Ok(live) => live,
        Err(why) => {
            refused = Some(why);
            match Live::lenient(env, now) {
                Ok(live) => live,
                Err(why) => {
                    out.warn(&format!("{TAG}: {why}"));
                    out.exit = 1;
                    return out;
                }
            }
        }
    };
    let answerable_hours = match crate::card::env_float(env, "CARD_ANSWERABLE_HOURS", 23.0) {
        Ok(hours) => hours,
        Err(why) => {
            refused.get_or_insert(why);
            23.0
        }
    };
    let lang = match config::note_lang(env, &mut out) {
        Ok(lang) => lang,
        Err(crate::card::Stop::Refused(why) | crate::card::Stop::Crashed(why)) => {
            refused.get_or_insert(why);
            "en".to_owned()
        }
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    let row_window = (answerable_hours.ceil() as i64 + 1).to_string();
    let mut handler = Handler {
        env,
        live,
        owner,
        lang,
        seat,
        #[allow(clippy::cast_precision_loss)]
        now: now.timestamp_micros() as f64 / 1e6,
        answerable_hours,
        row_window,
        state: state_dir(env),
        out,
    };
    let payload = event.payload;
    if let Some(why) = refused {
        handler.refuse_setup(&event.kind, &payload, &why).await;
        handler.out.exit = 1;
        return handler.out;
    }
    match event.kind.as_str() {
        "block_action" => {
            let pressed = click_of(&payload);
            let snapshot = blocks_of(&payload);
            if is_more_action(&pressed) {
                handler.more(&pressed, &snapshot).await;
            } else if is_comment_action(&pressed) {
                handler.open_comment(&pressed).await;
            } else if is_unclear_action(&pressed) {
                handler.unclear(&pressed).await;
            } else {
                handler.press(&pressed, &snapshot).await;
            }
        }
        "view_submission" => handler.submit_comment(&submission_of(&payload)).await,
        other => handler.log(&format!("unknown event_type {other:?}")),
    }
    handler.out
}
