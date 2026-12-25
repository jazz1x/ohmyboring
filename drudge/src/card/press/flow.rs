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
use super::tidy::{DONE, Locked, OWN_DIR, SETTLED, lock_path};
use super::types::{
    Delegated, Effect, Key, Lane, MorePress, Outcome as Mark, Press, Record, RepairResult, RowRef,
    fields,
};
use crate::card::config;
use crate::card::py::Py;
use crate::card::pyjson::loads;
use crate::card::view::press::{
    MoreOutcome, comment_modal, fit_page, mark_pressed, more_progress, page_rows, page_title,
    received_outcome, replace_row, row_is_pending, row_pressed, row_progress,
};
use crate::card::wire::decode;
use crate::hook::pyfmt::{J, collapse, dumps};
use crate::hook::{Env, Outcome};
use crate::lock_file::open_after_making;
use crate::slack;
use crate::weekly::Clock;
use futures_util::FutureExt as _;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};

const TAG: &str = "boring-card";

/// Where the press keeps what must outlive it: the events the hook wrote, the claims, the log. It
/// is a folder of the press's own — `BORING_PRESS_STATE_DIR/boring-card-press`, or the default
/// under `~/.cache` — so a shared parent such as `/opt/data` is safe. A configured directory that
/// is relative, `/`, or the home folder itself is refused.
pub fn state_dir(env: &Env) -> Result<PathBuf, String> {
    let Some(raw) = env.nonempty("BORING_PRESS_STATE_DIR") else {
        let own = PathBuf::from(env.under_home(".cache/oh-my-boring/card-press"));
        if std::fs::symlink_metadata(&own).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!(
                "{} is a link — the press keeps its files in a folder of its own",
                own.display()
            ));
        }
        return Ok(own);
    };
    let dir = PathBuf::from(raw);
    if !dir.is_absolute() {
        return Err(format!(
            "BORING_PRESS_STATE_DIR {raw:?} is not an absolute path"
        ));
    }
    if dir.components().eq(Path::new("/").components()) {
        return Err("BORING_PRESS_STATE_DIR is the root folder".to_owned());
    }
    let home = env.home();
    if !home.is_empty() && dir.components().eq(Path::new(&home).components()) {
        return Err("BORING_PRESS_STATE_DIR is the home folder itself".to_owned());
    }
    let own = dir.join(OWN_DIR);
    if std::fs::symlink_metadata(&own).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!(
            "{} is a link — the press keeps its files in a folder of its own",
            own.display()
        ));
    }
    Ok(own)
}

/// Which file an open handle is: its device and inode.
fn identity(file: &File) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    file.metadata().ok().map(|m| (m.dev(), m.ino()))
}

/// The kind of a claim file's last line.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum Last {
    /// No complete line.
    #[default]
    None,
    /// A press started and nothing says it ended.
    Heal,
    /// The effects ran.
    Settled,
    /// The press ended without its effects, or its half-dead row was drawn: nothing is pending.
    Ended,
}

/// What a claim file says: the row to heal to, the row as settled, and where it stands.
#[derive(Default)]
struct Saved {
    heal: Vec<J>,
    settled: Vec<J>,
    last: Last,
    /// A settled line is there: the effects ran, whatever the file is called.
    ran: bool,
}

impl Saved {
    /// An unlocked file whose last line is `heal`: a press died half way.
    fn died_half_way(&self) -> bool {
        self.last == Last::Heal && !self.heal.is_empty()
    }
}

/// The one reading of a claim file. It is only ever appended to, a line at a time: each complete
/// (newline-ended) line is `{"heal":[..]}`, `{"settled":[..]}` or `{"ended":[]}`; the last heal
/// and the last settled count, and so does the last line's kind. Read as bytes and decoded line by
/// line: a half-written last line, or one cut inside a character, costs only that line.
fn saved_of(path: &Path) -> Saved {
    let mut saved = Saved::default();
    let Ok(bytes) = std::fs::read(path) else {
        return saved;
    };
    let mut lines: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    lines.pop(); // what follows the last newline is not a whole line
    for line in lines {
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        let Ok(doc) = loads(line) else { continue };
        let list = |key: &str| match doc.get(key) {
            Ok(Some(Py::List(items))) => Some(items.iter().map(Py::to_j).collect::<Vec<_>>()),
            _ => None,
        };
        if let Some(rows) = list("heal") {
            saved.heal = rows;
            saved.last = Last::Heal;
        } else if let Some(rows) = list("settled") {
            saved.settled = rows;
            saved.ran = true;
            saved.last = Last::Settled;
        } else if list("ended").is_some() {
            saved.last = Last::Ended;
        }
    }
    saved
}

/// Append one line. A file that does not end in a newline (a torn line) gets one first, in the
/// same write, so the new line is never glued to the torn one.
fn append_line(file: &mut File, key: &str, rows: &[J]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    let mut line = dumps(&J::obj([(key, J::Arr(rows.to_vec()))]), false, false);
    line.push('\n');
    #[cfg(feature = "test-knobs")]
    if std::env::var_os("PRESS_TEST_CLAIM_WRITE_FAILS").is_some()
        || (key == "ended" && std::env::var_os("PRESS_TEST_ENDED_FAILS").is_some())
    {
        return Err(std::io::Error::other("no space left on device"));
    }
    #[cfg(feature = "test-knobs")]
    if key == "settled" && std::env::var("PRESS_TEST_KILL_AT").is_ok_and(|s| s == "torn") {
        let half = line.len() / 2;
        let _ = file.write_all(&line.as_bytes()[..half]);
        std::process::abort();
    }
    let len = file.metadata()?.len();
    let mut last = *b"\n";
    let torn =
        len > 0 && file.read_at(&mut last, len - 1).is_ok_and(|n| n == 1) && last[0] != b'\n';
    let mut bytes = Vec::with_capacity(line.len() + 1);
    if torn {
        bytes.push(b'\n');
    }
    bytes.extend_from_slice(line.as_bytes());
    file.write_all(&bytes)?;
    file.sync_all()
}

/// A claim file that cannot be told "ended" (a full disk) is removed instead: an unlinked name
/// needs no space, and a file with no `heal` line left is a press that may start. Without this a
/// press on that row would draw the notice again and again and never run.
fn end_claim_file(file: &mut File, path: &Path) {
    if append_line(file, "ended", &[]).is_err() {
        let _ = std::fs::remove_file(path);
    }
}

/// Test only: die like a kill at the named step of a claim's writes.
#[cfg(feature = "test-knobs")]
fn kill_at(step: &str) {
    if std::env::var("PRESS_TEST_KILL_AT").is_ok_and(|s| s == step) {
        std::process::abort();
    }
}
#[cfg(not(feature = "test-knobs"))]
fn kill_at(_step: &str) {}

/// What `Claim::take` found.
enum Taken {
    Fresh(Claim),
    /// Another process holds it, or it is running right now.
    Busy,
    /// Its effects ran; `settled` says the row was drawn in its settled state.
    Done {
        settled: bool,
        saved: Saved,
        /// The claim file that was found, and a handle on it (not locked): the claim this press
        /// saw. While the handle is open its inode is not reused, so it is compared through it.
        at: PathBuf,
        seen: Option<File>,
    },
    /// A press died half way on this row (the last line is `heal`): it is held, and this press
    /// draws the notice and writes `ended` instead of running.
    Unfinished(Claim, Saved),
}

/// One claimed press, its lock held to the process's end. The file is only appended to, never cut:
/// `heal` (start) · `settled` (effects ran; alone it means "ran", whatever the name) · `ended`
/// (ended without effects, or a half-dead row was drawn); then the rename to `.done` (the net for a
/// full disk) and, once the row is drawn, to `.settled`. Last line `heal` and no lock: died half way.
struct Claim {
    file: File,
    path: PathBuf,
    /// `done` was called.
    ran: bool,
}

impl Claim {
    fn take(dir: &Path, name: &str) -> std::io::Result<Taken> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(name);
        // locked first, then the name is checked: a rename can slip in between
        let mut tries = 0;
        let file = loop {
            match lock_path(&path, true)? {
                Locked::Got(file) => break file,
                Locked::Moved if tries < 3 => tries += 1,
                Locked::Held | Locked::Moved => return Ok(Taken::Busy),
            }
        };
        // `.done` first: a row whose effects ran and that is not yet drawn settled still has a
        // line to draw, whatever else is lying beside it
        for (suffix, settled) in [(DONE, false), (SETTLED, true)] {
            let at = dir.join(format!("{name}{suffix}"));
            if at.exists() {
                // a press still running holds the lock of the file it renamed
                let Ok(Locked::Got(found)) = lock_path(&at, false) else {
                    return Ok(Taken::Busy);
                };
                let saved = saved_of(&at);
                if file.metadata().is_ok_and(|m| m.len() == 0) {
                    let _ = std::fs::remove_file(&path);
                }
                let _ = found.unlock();
                return Ok(Taken::Done {
                    settled,
                    saved,
                    at,
                    seen: Some(found),
                });
            }
        }
        // a settled line in the file itself: the effects ran, the rename was never made
        let saved = saved_of(&path);
        if saved.ran {
            let _ = file.unlock();
            return Ok(Taken::Done {
                settled: false,
                saved,
                at: path,
                seen: Some(file),
            });
        }
        let claim = Self {
            file,
            path,
            ran: false,
        };
        Ok(if saved.died_half_way() {
            Taken::Unfinished(claim, saved)
        } else {
            Taken::Fresh(claim)
        })
    }

    /// Add one line. Best effort for the heal line (a full disk costs the next press its help,
    /// never the once-only of the effects); `done` answers for the settled one.
    fn append(&mut self, key: &str, rows: &[J]) -> std::io::Result<()> {
        append_line(&mut self.file, key, rows)
    }

    /// The press starts: the row to heal to is written before anything else is done.
    fn begin(&mut self, heal: &[J]) {
        let _ = self.append("heal", heal);
        kill_at("heal");
    }

    /// The press ended without its effects (or its half-dead row was drawn): nothing is pending.
    fn end(&mut self) {
        end_claim_file(&mut self.file, &self.path);
    }

    /// The effects ran: the settled line, then the rename. Either one is enough to say so; from
    /// now on the press is never run again, even if the card cannot be edited.
    fn done(&mut self, settled: &[J]) -> std::io::Result<()> {
        kill_at("effect");
        self.ran = true;
        let wrote = self.append("settled", settled);
        kill_at("line");
        let at = PathBuf::from(format!("{}{DONE}", self.path.display()));
        let renamed = std::fs::rename(&self.path, &at);
        if renamed.is_ok() {
            self.path = at;
        }
        kill_at("rename");
        match (wrote, renamed) {
            (Err(_), Err(e)) => Err(e),
            _ => Ok(()),
        }
    }

    /// The row was drawn settled.
    fn settled(&mut self) {
        if let Some(at) = settled_name(&self.path)
            && std::fs::rename(&self.path, &at).is_ok()
        {
            self.path = at;
        }
    }

    /// Take away the claim file this press saw, and only that one: a file that has changed hands
    /// since (another press took its place) or that is locked by a live press stays.
    fn give_back_seen(at: &Path, seen: Option<&File>) {
        let Ok(Locked::Got(file)) = lock_path(at, false) else {
            return;
        };
        let seen = seen.and_then(identity);
        if seen.is_none() || identity(&file) != seen {
            return;
        }
        // the lock is held while the name goes: nobody can take the file over in between
        let _ = std::fs::remove_file(at);
    }

    /// A claim another run left with its effects run is drawn: it is `.settled` now.
    fn settle_path(at: &Path) {
        if let Some(to) = settled_name(at) {
            let _ = std::fs::rename(at, to);
        }
    }
}

/// `X`, `X.done` -> `X.settled`.
fn settled_name(path: &Path) -> Option<PathBuf> {
    let p = path.to_str()?;
    if p.ends_with(SETTLED) {
        return None;
    }
    Some(PathBuf::from(format!(
        "{}{SETTLED}",
        p.strip_suffix(DONE).unwrap_or(p)
    )))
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

/// How a press that did not settle its row leaves the claim; `press` folds it in one place.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ending {
    /// The row on the card says where the press ended (a refusal, a first effect that failed, a
    /// failed delegation whose 사건 line is written, or a press that settled): the claim ends and
    /// the next press may run the list again.
    Closed,
    /// A failure that could not be drawn: the row is still "in progress" on the card, so the claim
    /// stays open and the next press draws the notice.
    Undrawn,
    /// An effect had been applied when a later one failed: running the list again would apply it
    /// twice, so the claim stays open and the next press draws the notice and runs nothing.
    PartlyApplied,
}

impl Ending {
    const fn of_drawn(drawn: bool) -> Self {
        if drawn { Self::Closed } else { Self::Undrawn }
    }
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
    /// How long a press waits for the card's lock before it gives up.
    lock_wait: std::time::Duration,
    /// The card and row this press is about, for its closing record.
    ident: (String, i64),
    /// A closing record is written: the press's one `card_press_done` or `card_press_failed`.
    closed: bool,
    /// The press ran its effects (the claim is `done`).
    effect_done: bool,
    /// The last redraw of the card was refused, after its retries; cleared by a redraw that went
    /// through.
    redraw_failed: Option<String>,
    /// The card's lock was not given in time at some point: the press's record says so at its end,
    /// with what the press had done by then (not what it had done when the lock first failed).
    lock_failed: Option<String>,
}

/// How many times a refused `chat.update` is tried, and the pause before the n-th retry.
const REDRAW_TRIES: u32 = 3;
const REDRAW_PAUSE: std::time::Duration = std::time::Duration::from_millis(150);

/// What the card lock gave.
enum Held {
    Lock(#[allow(dead_code)] File),
    /// The lock could not even be made: the press goes on without it (the edit is not worth a dead
    /// press).
    Without,
    /// The wait ran out: nothing is written to this card by this press.
    TimedOut,
}

impl Handler<'_> {
    /// One line in the press's log, written at once — a press that is killed has said where it was.
    #[allow(clippy::unused_self)] // a method so every line is the handler's own
    fn log(&mut self, line: &str) {
        let _ = writeln!(std::io::stderr(), "{TAG}: {line}");
    }

    /// The press ended badly: its line in the log and, if it has none yet, the one closing 사건
    /// the next reader can find. A press has exactly one closing record.
    async fn failed(&mut self, stage: &str, card: &Card<'_>, reason: &str) {
        if self.closed {
            self.log(&format!(
                "{stage} after the press closed — {}",
                collapse(reason)
            ));
            return;
        }
        self.closed = true;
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

    /// The press's closing record when nothing went wrong, and the failure's when something did
    /// that no step recorded: a redraw that never went through, or a panic.
    async fn close(&mut self, panicked: Option<String>) {
        if self.closed {
            return;
        }
        let (card_ts, idx) = self.ident.clone();
        let card = Card {
            channel: "",
            card_ts: &card_ts,
            idx,
        };
        if let Some(why) = panicked {
            let effect = if self.effect_done { "done" } else { "not run" };
            self.failed("panic", &card, &format!("effects {effect}; {why}"))
                .await;
        } else if let Some(why) = self.lock_failed.take() {
            let effect = if self.effect_done { "done" } else { "not run" };
            self.failed("card_lock", &card, &format!("effects {effect}; {why}"))
                .await;
        } else if let Some(why) = self.redraw_failed.take() {
            let effect = if self.effect_done { "done" } else { "not run" };
            self.failed(
                "redraw",
                &card,
                &format!("effects {effect}; the card was not redrawn — {why}"),
            )
            .await;
        } else {
            self.closed = true;
            let record = Record {
                event: "card_press_done".to_owned(),
                fields: fields([
                    ("card_ts", J::str(&card_ts)),
                    ("idx", J::Int(idx)),
                    ("effects", J::Bool(self.effect_done)),
                ]),
            };
            if let Err(e) = self.live.record(&record, &mut self.out).await {
                self.log(&format!("card_press_done could not be recorded — {e}"));
            }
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

    /// One `chat.update`, tried a bounded number of times. A call that never goes through is the
    /// press's closing record (`redraw`) unless a later one does: the effect is done and the card
    /// does not say so.
    async fn update(&mut self, channel: &str, card_ts: &str, idx: i64, blocks: &[J]) -> bool {
        let mut last = String::new();
        for attempt in 0..REDRAW_TRIES {
            if attempt > 0 {
                tokio::time::sleep(REDRAW_PAUSE * attempt).await;
            }
            match slack::chat_update(self.env, channel, card_ts, blocks).await {
                Ok(()) => {
                    self.redraw_failed = None;
                    return true;
                }
                Err(e) => {
                    self.log(&format!(
                        "press card_ts={card_ts} idx={idx} chat_update failed ({} of {REDRAW_TRIES}) — {}",
                        attempt + 1,
                        e.text
                    ));
                    last = e.text;
                }
            }
        }
        self.redraw_failed = Some(collapse(&last));
        false
    }

    /// One chat.update of the card: the pressed row's own blocks spliced into the card as Slack
    /// holds it now. A refused value or a failed call is a log line and, in the end, the closing
    /// record — never a dead press.
    async fn put(&mut self, card: &Card<'_>, current: &[J], row: &[J]) -> bool {
        let blocks = match replace_row(current, card.idx, row) {
            Ok(blocks) => blocks,
            Err(reason) => {
                self.log(&format!(
                    "press card_ts={} idx={} could not re-render the card — {reason}",
                    card.card_ts, card.idx
                ));
                return false;
            }
        };
        self.update(card.channel, card.card_ts, card.idx, &blocks)
            .await
    }

    async fn push(&mut self, card: &Card<'_>, snapshot: &[J], row: Result<Vec<J>, String>) -> bool {
        match row {
            Err(reason) => {
                self.log(&format!(
                    "press card_ts={} idx={} could not re-render the card — {reason}",
                    card.card_ts, card.idx
                ));
                false
            }
            Ok(row) => {
                let held = self.card_lock(card).await;
                if matches!(held, Held::TimedOut) {
                    return false;
                }
                let current = self.current_blocks(card, snapshot).await;
                self.put(card, &current, &row).await
            }
        }
    }

    /// One card is read and written back by one press at a time: another row's press in another
    /// process would otherwise read the card before this one's write and write it back without
    /// this row's mark. The lock is held until the guard drops. A lock that cannot be made is
    /// logged and the press goes on without it; one that is not given within `lock_wait` ends the
    /// wait: the press writes nothing to this card, and says so in its closing record.
    async fn card_lock(&mut self, card: &Card<'_>) -> Held {
        let dir = self.state.join("cards");
        let card_ts = card.card_ts;
        let opened = std::fs::create_dir_all(&dir).and_then(|()| {
            open_after_making(
                &dir.join(super::tidy::card_lock(card_ts)),
                std::fs::OpenOptions::new().read(true).write(true),
            )
        });
        let file = match opened {
            Ok(file) => file,
            Err(e) => {
                self.log(&format!("card {card_ts} lock not taken — {e}"));
                return Held::Without;
            }
        };
        let deadline = std::time::Instant::now() + self.lock_wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Held::Lock(file),
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(e)) => {
                    self.log(&format!("card {card_ts} lock not taken — {e}"));
                    return Held::Without;
                }
            }
            if std::time::Instant::now() >= deadline {
                let secs = self.lock_wait.as_secs_f64();
                self.log(&format!(
                    "card {card_ts} lock not given in {secs}s — nothing is written to the card"
                ));
                self.lock_failed = Some(format!("the card's lock was not given in {secs}s"));
                return Held::TimedOut;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// One outcome on one row of the card as Slack holds it now — the row keeps its buttons for a
    /// failure or a received comment.
    async fn show(&mut self, card: &Card<'_>, outcome: &Mark) -> bool {
        let held = self.card_lock(card).await;
        if matches!(held, Held::TimedOut) {
            return false;
        }
        let current = self.current_blocks(card, &[]).await;
        match row_progress(&current, card.idx, outcome, &self.lang) {
            Err(reason) => {
                self.log(&format!(
                    "press card_ts={} idx={} could not re-render the card — {reason}",
                    card.card_ts, card.idx
                ));
                false
            }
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
                self.show(&card, &mark).await;
                return;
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
                self.show(&card, &Mark::Failed(why)).await;
                return;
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
            self.show(&card, &Mark::Failed(why)).await;
            return;
        }
        self.effect_done = true;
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
                self.show(&card, &mark).await;
                return;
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
                self.show(&card, &Mark::Failed(why)).await;
                return;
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
            self.show(&card, &Mark::Failed(why)).await;
            return;
        }
        self.effect_done = true;
        self.show(&card, &received_outcome(&submit.text)).await;
    }

    // ───────────────────────── 더보기 ─────────────────────────

    /// The lane's [더보기] line on the card as Slack holds it now, settled: only that block changes.
    async fn settle_more(
        &mut self,
        press: &MorePress,
        outcome: &MoreOutcome,
        snapshot: &[J],
    ) -> bool {
        let card = Card {
            channel: &press.channel,
            card_ts: &press.card_ts,
            idx: 0,
        };
        let held = self.card_lock(&card).await;
        if matches!(held, Held::TimedOut) {
            return false;
        }
        let current = self.current_blocks(&card, snapshot).await;
        let blocks = match more_progress(&current, &press.lane, outcome, &self.lang) {
            Ok(blocks) => blocks,
            Err(reason) => {
                self.log(&format!(
                    "card_ts={} lane={} [더보기] line not settled — {reason}",
                    press.card_ts, press.lane
                ));
                return false;
            }
        };
        self.update(&press.channel, &press.card_ts, 0, &blocks)
            .await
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
        let name = super::tidy::more_claim(&press.card_ts, &press.lane);
        self.ident = (press.card_ts.clone(), 0);
        let claims = self.state.join("claims");
        // A page already sent whose line was never redrawn is taken up again: the page is not
        // posted twice (the sent page is read back below), the line is drawn.
        let mut seen_done = None;
        let mut claim = match Claim::take(&claims, &name) {
            Ok(Taken::Fresh(claim) | Taken::Unfinished(claim, _)) => Some(claim),
            Ok(Taken::Done {
                settled: false,
                seen,
                at,
                ..
            }) => {
                seen_done = Some((at, seen));
                None
            }
            Ok(Taken::Busy | Taken::Done { settled: true, .. }) => {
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
                self.settle_more(&press, &failed, snapshot).await;
                return;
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
            Ok(Ok(_)) if claim.is_none() => {
                // taken up again, but no page was ever recorded as sent: nothing to draw, and
                // nothing to post a second time
                // (the page may be up and the owner cannot tell: the line says so, once)
                self.log(&format!(
                    "more press card_ts={} lane={} — taken, no page recorded",
                    press.card_ts, press.lane
                ));
                let reason = self.strings().more_unrecorded_reason.to_owned();
                self.failed("more_unrecorded", &card, &reason).await;
                let shown = self
                    .settle_more(&press, &MoreOutcome::Failed(reason), snapshot)
                    .await;
                // With the notice shown the claim is given back in the same step, so the next
                // press posts the page (once more, knowingly) and records it like any other. A
                // notice that did not get drawn keeps the claim: no repeat without the notice.
                if shown && let Some((at, seen)) = &seen_done {
                    Claim::give_back_seen(at, seen.as_ref());
                }
                return;
            }
            Ok(Err(sent)) => {
                let drawn = self
                    .settle_more(&press, &MoreOutcome::Sent(sent.n), snapshot)
                    .await;
                if drawn {
                    match claim.as_mut() {
                        Some(claim) => claim.settled(),
                        None => {
                            if let Some((at, _)) = &seen_done {
                                Claim::settle_path(at);
                            }
                        }
                    }
                }
                return;
            }
            Ok(Ok(left)) => left,
            Err(why) => {
                self.log(&format!(
                    "more card_ts={} lane={} rows unread — {why}",
                    press.card_ts, press.lane
                ));
                self.failed("row_unread", &card, &why).await;
                let reason = self.strings().row_unread_reason.to_owned();
                self.settle_more(&press, &MoreOutcome::Failed(reason), snapshot)
                    .await;
                return;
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
                self.settle_more(&press, &MoreOutcome::Failed(reason), snapshot)
                    .await;
                return;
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
                self.settle_more(&press, &MoreOutcome::Failed(collapse(&why)), snapshot)
                    .await;
                return;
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
                self.settle_more(&press, &MoreOutcome::Failed(collapse(&e.text)), snapshot)
                    .await;
                return;
            }
        };
        if let Some(Err(e)) = claim.as_mut().map(|c| c.done(&[])) {
            self.log(&format!("more claim not kept — {e}"));
        }
        self.effect_done = true;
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
        let drawn = self
            .settle_more(&press, &MoreOutcome::Sent(n), snapshot)
            .await;
        if drawn && let Some(claim) = claim.as_mut() {
            claim.settled();
        }
    }

    // ───────────────────────── 보통 누름 ─────────────────────────

    #[allow(clippy::too_many_lines)] // one press, read top to bottom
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
                    self.push(&card, snapshot, shown).await;
                    return;
                }
            };
            parsed = parse_press(click, Some(&self.owner), Some(&row));
        }
        let press = match parsed {
            Parsed::Press(press) => press,
            Parsed::Rejected(why) => return self.log(&format!("press rejected — {why}")),
            Parsed::NeedsRow(_) => return,
        };
        let name = super::tidy::press_claim(&press.key.card_ts, press.key.idx);
        let claims = self.state.join("claims");
        let mut claim = match Claim::take(&claims, &name) {
            Ok(Taken::Fresh(claim)) => claim,
            Ok(Taken::Unfinished(mut claim, saved)) => {
                // A press died half way on this row and may have run its effect: whoever meets it
                // first says so (the row, with its buttons and the notice) and only the next press
                // runs. Every second run therefore comes after a notice.
                let card = Card {
                    channel: &press.key.channel,
                    card_ts: &press.key.card_ts,
                    idx: press.key.idx,
                };
                self.log(&format!(
                    "press card_ts={} idx={} found a press that died half way — drawing its notice, not running",
                    press.key.card_ts, press.key.idx
                ));
                // (the click's own card stands in where Slack's cannot be read, as everywhere else)
                if self.push(&card, snapshot, Ok(saved.heal)).await {
                    claim.end();
                }
                return;
            }
            Ok(Taken::Done {
                settled: false,
                saved,
                at,
                ..
            }) => return self.resettle(&press, snapshot, saved, &at).await,
            Ok(Taken::Busy | Taken::Done { settled: true, .. }) => {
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
                self.push(&card, snapshot, shown).await;
                return;
            }
        };
        if let Err(reason) = mark_pressed(snapshot, &press, &self.lang, None) {
            return self.log(&format!(
                "press card_ts={} idx={} refused — {reason}",
                press.key.card_ts, press.key.idx
            ));
        }
        // The two rows the next press may need if this one ends half way: the row as it was
        // (pressable again, with a line saying the press did not finish) and the row settled.
        let unfinished = Mark::Unfinished(self.strings().press_unfinished_reason.to_owned());
        let heal =
            row_progress(snapshot, press.key.idx, &unfinished, &self.lang).unwrap_or_default();
        let settled =
            row_pressed(snapshot, &press, &self.lang, None, self.live.now).unwrap_or_default();
        claim.begin(&heal);
        let ending = self.run_press(&press, snapshot, &mut claim, &settled).await;
        if !claim.ran && ending == Ending::Closed {
            // ended without its effects (a refusal, a failure on the first effect shown on the
            // row): nothing pending. A row that could not be drawn stays "in progress" on the
            // card, and a press that failed after an effect ran has nothing safe to run again:
            // the claim is not ended, so the next press finds it and draws the notice.
            claim.end();
        }
    }

    /// A press whose effects ran and whose row was never drawn settled — the redraw was refused,
    /// or the process was killed before it. The effects are not run again; the row is drawn.
    async fn resettle(&mut self, press: &Press, snapshot: &[J], saved: Saved, at: &Path) {
        let key = &press.key;
        self.log(&format!(
            "press card_ts={} idx={} already pressed — drawing its row settled",
            key.card_ts, key.idx
        ));
        let card = Card {
            channel: &key.channel,
            card_ts: &key.card_ts,
            idx: key.idx,
        };
        let row = if saved.settled.is_empty() {
            row_pressed(snapshot, press, &self.lang, None, self.live.now)
        } else {
            Ok(saved.settled)
        };
        if self.push(&card, snapshot, row).await {
            Claim::settle_path(at);
        }
    }

    /// Returns how the press left its claim (see `Ending`): `Undrawn` when a failure could not be
    /// drawn over the 「진행 중」 row it left, `PartlyApplied` when an effect ran before the failure.
    #[allow(clippy::too_many_lines)] // the effect, then the row, in the one order
    async fn run_press(
        &mut self,
        press: &Press,
        snapshot: &[J],
        claim: &mut Claim,
        settled_row: &[J],
    ) -> Ending {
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
                self.log(&format!(
                    "press card_ts={} idx={} {why}",
                    key.card_ts, key.idx
                ));
                // the 「진행 중」 row drawn above is not replaced by anything
                return Ending::Undrawn;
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
                    let drawn = self.push(&card, snapshot, shown).await;
                    self.log(&format!(
                        "press card_ts={} idx={} effect={} failed — {} effect(s) skipped — {e}",
                        key.card_ts,
                        key.idx,
                        effect_name(effect),
                        total - i - 1
                    ));
                    self.failed("effect", &card, &reason).await;
                    // an earlier effect already ran: the claim stays open, drawn or not
                    return if i > 0 {
                        Ending::PartlyApplied
                    } else {
                        Ending::of_drawn(drawn)
                    };
                }
            }
        }
        // the row as this press settles it, kept for a next press if this one cannot draw it
        let repair = results.first();
        let shown_final = row_pressed(snapshot, press, &self.lang, repair, self.live.now);
        if !matches!(delegated, Some(Delegated::Failed(_))) {
            // (the row as the effect's own answer settles it, else the one made at the start)
            let row = shown_final.as_ref().map_or(settled_row, Vec::as_slice);
            if let Err(e) = claim.done(row) {
                self.log(&format!("press claim not kept — {e}"));
            }
            self.effect_done = true;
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
        if matches!(
            repair,
            Some(RepairResult::Done {
                kind: crate::card::types::RepairKind::Subject,
                ..
            })
        ) {
            // The door committed the merge and rereads in the background; it settles this row
            // itself when the reread ends, so the row stays "in progress" until then.
            claim.settled();
            return Ending::Closed;
        }
        if let Some(Delegated::Failed(reason)) = &delegated {
            // The model could not answer: the 사건 line is out and no edge was written. No settled
            // line was written, so the owner can press again.
            let shown = row_progress(snapshot, key.idx, &Mark::Failed(reason.clone()), &self.lang);
            let drawn = self.push(&card, snapshot, shown).await;
            self.failed("delegation", &card, reason).await;
            return Ending::of_drawn(drawn);
        }
        if self.push(&card, snapshot, shown_final).await {
            claim.settled();
        }
        Ending::Closed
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

fn effect_name(effect: &Effect) -> String {
    match effect {
        Effect::Record(r) => format!("record({})", r.event),
        Effect::Consumption { .. } => "consumption".to_owned(),
        Effect::ExecuteRepair { .. } => "execute_repair".to_owned(),
    }
}

/// `drudge card press <file>`: the event file, read and removed; the exit code is 0 when the
/// press was handled (whatever it showed the owner) and 1 when it could not even start.
#[allow(clippy::too_many_lines)] // setup, then the one outer call that closes the press
pub async fn run(env: &Env, file: &Path, clock: Clock, seat: &Seat) -> Outcome {
    let mut out = Outcome::default();
    let now = clock.now();
    // The event file is the press's mark of being alive: its lock is held to the end, so a press
    // that was killed leaves a file nobody holds, and the next press sees it.
    let Some(held) = hold(file) else {
        out.warn(&format!(
            "{TAG}: {} is held by another press — nothing to do",
            file.display()
        ));
        out.exit = 1;
        return out;
    };
    let event = match read_event(file) {
        Ok(event) => event,
        Err(why) => {
            out.warn(&format!("{TAG}: {why}"));
            record_failure(env, now, "", &Py::None, "event_unreadable", &why, &mut out).await;
            drop(held);
            drop_event(env, file);
            out.exit = 1;
            return out;
        }
    };
    let Some(owner) = env.nonempty("SECRETARY_OWNER_ID").map(str::to_owned) else {
        let why = "SECRETARY_OWNER_ID is not set — refusing the press; without an owner check no press is trustworthy";
        out.warn(&format!("{TAG}: {why}"));
        record_failure(
            env,
            now,
            &event.kind,
            &event.payload,
            "owner_unset",
            why,
            &mut out,
        )
        .await;
        drop(held);
        drop_event(env, file);
        out.exit = 1;
        return out;
    };
    // Not the owner's card press: nothing is read, written or tidied for it.
    if !is_ours(&event, &owner) {
        out.warn(&format!("{TAG}: not the owner's card press — ignored"));
        drop(held);
        drop_event(env, file);
        return out;
    }
    let state = match state_dir(env) {
        Ok(state) => state,
        Err(why) => {
            out.warn(&format!("{TAG}: {why}"));
            record_failure(
                env,
                now,
                &event.kind,
                &event.payload,
                "state_dir",
                &why,
                &mut out,
            )
            .await;
            drop(held);
            drop_event(env, file);
            out.exit = 1;
            return out;
        }
    };
    // Settings are checked at the boundary: a number that is not finite, not above 0 or past its
    // cap refuses the press (the refusal is still a 사건 and a mark on the row), and the values
    // read here fall back to their defaults for that.
    let mut refused: Option<String> = None;
    let mut setting = |name: &str, default: f64, cap: f64| match bounded(env, name, default, cap) {
        Ok(v) => v,
        Err(why) => {
            refused.get_or_insert(why);
            default
        }
    };
    let answerable_hours = setting("CARD_ANSWERABLE_HOURS", 23.0, 24.0 * 365.0);
    let lock_wait = setting("CARD_LOCK_WAIT", 20.0, 120.0);
    setting("CARD_ENGINE_TIMEOUT", 30.0, 600.0);
    setting("CARD_REPAIR_TIMEOUT", 600.0, 3600.0);
    let live = match Live::new(env, now) {
        Ok(live) if refused.is_none() => live,
        other => {
            if let Err(why) = other {
                refused.get_or_insert(why);
            }
            match Live::lenient(env, now) {
                Ok(live) => live,
                Err(why) => {
                    out.warn(&format!("{TAG}: {why}"));
                    record_failure(
                        env,
                        now,
                        &event.kind,
                        &event.payload,
                        "setup",
                        &why,
                        &mut out,
                    )
                    .await;
                    drop(held);
                    drop_event(env, file);
                    out.exit = 1;
                    return out;
                }
            }
        }
    };
    let lang = match config::note_lang(env, &mut out) {
        Ok(lang) => lang,
        Err(crate::card::Stop::Refused(why) | crate::card::Stop::Crashed(why)) => {
            refused.get_or_insert(why);
            "en".to_owned()
        }
    };
    // what earlier presses left behind: old files out, a press that was killed recorded as such
    let tidied = super::tidy::tidy(
        &state,
        std::time::SystemTime::now(),
        super::tidy::claim_keep(answerable_hours),
    );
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
    for (path, text, found) in super::tidy::unfinished_events(&state, std::time::SystemTime::now())
    {
        if path == file {
            continue;
        }
        let (kind, payload) = decode(text.as_bytes()).map_or_else(
            |_| (String::new(), Py::None),
            |doc| {
                (
                    text_of(&doc, "event_type").unwrap_or_default().to_owned(),
                    doc.get("payload")
                        .ok()
                        .flatten()
                        .cloned()
                        .unwrap_or(Py::None),
                )
            },
        );
        let why = "a press ended without a closing record — it was killed, or lost its process";
        out.warn(&format!("{TAG}: {} — {why}", path.display()));
        record_failure(env, now, &kind, &payload, "killed", why, &mut out).await;
        let _ = std::fs::remove_file(&path);
        drop(found);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    let row_window = (answerable_hours.ceil() as i64 + 1).to_string();
    let (card_ts, idx, _) = event_card(&event.kind, &event.payload);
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
        state,
        out,
        lock_wait: std::time::Duration::from_secs_f64(lock_wait),
        ident: (card_ts, idx),
        closed: false,
        effect_done: false,
        redraw_failed: None,
        lock_failed: None,
    };
    let payload = event.payload;
    handler.log(&format!(
        "start {} card_ts={} idx={}",
        event.kind, handler.ident.0, handler.ident.1
    ));
    // The whole press runs inside this one call; whatever it does, however it ends, the press is
    // closed here with its one record — done, or failed with the stage — and a panic is caught.
    let ran = std::panic::AssertUnwindSafe(async {
        if let Some(why) = &refused {
            handler.refuse_setup(&event.kind, &payload, why).await;
        } else {
            handler.dispatch(&event.kind, &payload).await;
        }
    })
    .catch_unwind()
    .await;
    let panicked = ran.err().map(|p| {
        let said = p
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic".to_owned());
        handler.log(&format!("panicked — {said}"));
        format!("panicked — {said}")
    });
    if refused.is_some() {
        handler.out.exit = 1;
    }
    handler.close(panicked).await;
    handler.log("end");
    drop(held);
    drop_event(env, file);
    handler.out
}

/// The press's event file is removed when the press ends — and only when it is one of ours, in
/// our own `events` folder; a path somebody typed is never deleted.
fn drop_event(env: &Env, file: &Path) {
    if let Ok(state) = state_dir(env)
        && super::tidy::is_own_event(&state, file)
    {
        let _ = std::fs::remove_file(file);
    }
}

/// The event file, locked for the press's whole life; `None` when another press holds it.
fn hold(file: &Path) -> Option<File> {
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(file)
        .ok()?;
    held.try_lock().ok()?;
    Some(held)
}

/// A number setting that is finite, above 0 and at most `cap`.
fn bounded(env: &Env, name: &str, default: f64, cap: f64) -> Result<f64, String> {
    let value = crate::card::env_float(env, name, default)?;
    if value.is_finite() && value > 0.0 && value <= cap {
        Ok(value)
    } else {
        Err(format!(
            "ValueError: {name} must be a number above 0 and at most {cap}, not {value}"
        ))
    }
}

/// Is this event a card button of the owner's, or the owner's comment modal: the hook's own test,
/// repeated, so that a press started by hand on anything else touches nothing.
fn is_ours(event: &Event, owner: &str) -> bool {
    let payload = &event.payload;
    let ours = match event.kind.as_str() {
        "block_action" => text_of(payload, "action_id").is_some_and(|id| id.starts_with("card:")),
        "view_submission" => {
            text_of(payload, "callback_id") == Some(super::types::COMMENT_CALLBACK_ID)
        }
        _ => false,
    };
    ours && text_of(payload, "user_id") == Some(owner)
}

/// The card, row and channel an event names: the message's ts and the row of `card:<idx>:…` (0 for
/// the lane buttons), or the comment modal's own metadata.
pub fn event_card(kind: &str, payload: &Py) -> (String, i64, String) {
    if kind == "view_submission" {
        let meta = text_of(payload, "private_metadata").and_then(|raw| loads(raw).ok());
        let field = |key: &str| {
            meta.as_ref()
                .and_then(|m| text_of(m, key))
                .unwrap_or_default()
                .to_owned()
        };
        let idx = match meta.as_ref().map(|m| m.get("idx")) {
            Some(Ok(Some(Py::Int(i)))) => *i,
            _ => 0,
        };
        return (field("card_ts"), idx, field("channel"));
    }
    let idx = text_of(payload, "action_id")
        .and_then(|id| id.split(':').nth(1))
        .and_then(|n| n.parse::<i64>().ok())
        .unwrap_or(0);
    let own = |key: &str| text_of(payload, key).unwrap_or_default().to_owned();
    (own("message_ts"), idx, own("channel_id"))
}

/// One `card_press_failed` 사건 for a press that has no handler to write it: the hook's failures,
/// a press refused before it started, a press that was found killed.
pub async fn record_failure(
    env: &Env,
    now: chrono::DateTime<chrono::Utc>,
    kind: &str,
    payload: &Py,
    stage: &str,
    reason: &str,
    out: &mut Outcome,
) {
    let (card_ts, idx, _) = event_card(kind, payload);
    let pairs = [
        ("stage", J::str(stage)),
        ("card_ts", J::str(&card_ts)),
        ("idx", J::Int(idx)),
        ("reason", J::str(collapse(reason))),
    ];
    if let Err(e) = crate::hook::events::append_ordered_at(
        env,
        "slack-card",
        "card_press_failed",
        "ok",
        &pairs,
        out,
        now,
    )
    .await
    {
        out.warn(&format!(
            "{TAG}: card_press_failed could not be recorded — {e}"
        ));
    }
}

impl Handler<'_> {
    /// The event, by kind. Rows another press left half done on this card are given back first.
    async fn dispatch(&mut self, kind: &str, payload: &Py) {
        #[cfg(feature = "test-knobs")]
        assert!(
            std::env::var_os("PRESS_TEST_PANIC").is_none(),
            "a press that panics (test knob)"
        );
        match kind {
            "block_action" => {
                let pressed = click_of(payload);
                let snapshot = blocks_of(payload);
                if is_more_action(&pressed) {
                    self.more(&pressed, &snapshot).await;
                } else if is_comment_action(&pressed) {
                    self.open_comment(&pressed).await;
                } else if is_unclear_action(&pressed) {
                    self.unclear(&pressed).await;
                } else {
                    self.press(&pressed, &snapshot).await;
                }
            }
            "view_submission" => self.submit_comment(&submission_of(payload)).await,
            other => self.log(&format!("unknown event_type {other:?}")),
        }
        // after the press's own work, so the modal and the owner's own row never wait for it
        let (card_ts, idx, channel) = event_card(kind, payload);
        if !card_ts.is_empty() && !channel.is_empty() {
            let click = click_of(payload);
            let own_row = kind == "block_action"
                && !is_more_action(&click)
                && !is_comment_action(&click)
                && !is_unclear_action(&click);
            // another press's row is not this press's failure: what the heal could not do is a log
            // line, and this press's own record stays as it was
            let (redraw, lock) = (self.redraw_failed.take(), self.lock_failed.take());
            self.heal(&channel, &card_ts, if own_row { idx } else { -1 })
                .await;
            self.redraw_failed = redraw;
            self.lock_failed = lock;
        }
    }

    /// Rows of this card whose press ended half way — killed before its end — are made pressable
    /// again (their effects had not run to the end) or drawn settled (they had), by the next press
    /// on the card. A press that is running right now holds its claim and is left alone.
    async fn heal(&mut self, channel: &str, card_ts: &str, own_idx: i64) {
        let dir = self.state.join("claims");
        for (path, idx) in super::tidy::claims_of_card(&dir, card_ts) {
            let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            if idx == own_idx || name.ends_with(SETTLED) {
                continue;
            }
            let Ok(Locked::Got(mut held)) = lock_path(&path, false) else {
                continue;
            };
            let saved = saved_of(&path);
            let done = name.ends_with(DONE) || saved.ran;
            if !done && !saved.died_half_way() {
                // ended (or never begun): nothing pending, no Slack read, the lock goes at once
                continue;
            }
            let row = if done { saved.settled } else { saved.heal };
            if row.is_empty() {
                continue;
            }
            let card = Card {
                channel,
                card_ts,
                idx,
            };
            // Only a row the card still shows as 「진행 중」 is drawn over: one that shows anything
            // else was pressed again or settled since, and is Slack's to say. A card that cannot
            // be read says nothing, so nothing is touched.
            let current = self.current_blocks(&card, &[]).await;
            if current.is_empty() {
                self.log(&format!(
                    "card_ts={card_ts} idx={idx} left half done; card unreadable — left as it is"
                ));
                continue;
            }
            // What the saved row is for is never thrown away because the card's state was not
            // recognised: the claim stays as it is (an effect that ran stays `.done`, and its own
            // next press draws the row).
            if !row_is_pending(&current, idx) {
                self.log(&format!(
                    "card_ts={card_ts} idx={idx} left half done, but its row is not in progress — left as it is"
                ));
                continue;
            }
            self.log(&format!(
                "card_ts={card_ts} idx={idx} was left half done ({}) — drawing its row {}",
                if done {
                    "effects ran"
                } else {
                    "killed before its end"
                },
                if done { "settled" } else { "pressable again" }
            ));
            if self.push(&card, &[], Ok(row)).await {
                if done {
                    Claim::settle_path(&path);
                } else {
                    end_claim_file(&mut held, &path);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;
    use crate::card::press::tidy::AFTER_OPEN;
    use crate::lock_file::{BETWEEN, LockFileLost};

    fn line(key: &str) -> String {
        format!("{{\"{key}\": [{{\"type\": \"divider\"}}]}}\n")
    }

    fn hold(path: &Path) -> File {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        f.lock().unwrap();
        f
    }

    /// Swap `path` for a new file the first time the hook is reached.
    fn swap_once(content: &'static str) {
        let done = std::cell::Cell::new(false);
        AFTER_OPEN.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |p: &Path| {
                if !done.replace(true) {
                    std::fs::remove_file(p).unwrap();
                    std::fs::write(p, content).unwrap();
                }
            }));
        });
    }

    fn no_hook() {
        AFTER_OPEN.with(|h| *h.borrow_mut() = None);
    }

    #[tokio::test]
    async fn the_cards_lock_is_opened_again_after_it_is_made() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::from_pairs(&[("HOME", tmp.path().to_str().unwrap())]);
        let seat = Seat::missing();
        let mut handler = Handler {
            env: &env,
            live: Live::new(&env, chrono::Utc::now()).unwrap(),
            owner: String::new(),
            lang: "en".to_owned(),
            seat: &seat,
            now: 0.0,
            answerable_hours: 23.0,
            row_window: "24".to_owned(),
            state: tmp.path().to_owned(),
            out: Outcome::default(),
            lock_wait: std::time::Duration::from_secs(1),
            ident: ("1.2".to_owned(), 0),
            closed: false,
            effect_done: false,
            redraw_failed: None,
            lock_failed: None,
        };
        let card = Card {
            channel: "C",
            card_ts: "1.2",
            idx: 0,
        };
        let lost = LockFileLost::between_the_opens();
        assert!(matches!(handler.card_lock(&card).await, Held::Without));
        drop(lost);
        assert!(matches!(handler.card_lock(&card).await, Held::Lock(_)));
    }

    #[test]
    fn a_claim_whose_name_goes_while_it_is_taken_is_tried_again_and_then_busy() {
        let tmp = tempfile::tempdir().unwrap();
        // how many takes lose the name between the two opens
        let take = |losses: u32| {
            let opens = std::rc::Rc::new(std::cell::Cell::new(0));
            let seen = opens.clone();
            BETWEEN.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |p: &Path| {
                    seen.set(seen.get() + 1);
                    if seen.get() <= losses {
                        std::fs::remove_file(p).unwrap();
                    }
                }));
            });
            let taken = Claim::take(tmp.path(), "press-1-1");
            BETWEEN.with(|h| *h.borrow_mut() = None);
            (taken, opens.get())
        };
        assert!(matches!(take(3), (Ok(Taken::Fresh(_)), 4)));
        // never an error: an error is what draws the failed mark on the row
        assert!(matches!(take(u32::MAX), (Ok(Taken::Busy), 4)));
    }

    #[test]
    fn the_last_complete_line_of_each_kind_is_the_state_and_a_torn_line_is_not_there() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().join("c");
        std::fs::write(&at, line("heal")).unwrap();
        assert!(!saved_of(&at).ran && saved_of(&at).heal.len() == 1);
        std::fs::write(&at, format!("{}{}", line("heal"), "{\"settled\": [{\"ty")).unwrap();
        assert!(!saved_of(&at).ran, "a torn line counted");
        // cut just before its newline, the line is whole JSON but not a whole line
        let whole = line("settled");
        std::fs::write(
            &at,
            format!("{}{}", line("heal"), whole.trim_end_matches('\n')),
        )
        .unwrap();
        assert!(!saved_of(&at).ran, "a line without its newline counted");
        std::fs::write(&at, format!("{}{}", line("heal"), line("settled"))).unwrap();
        assert!(saved_of(&at).ran && saved_of(&at).settled.len() == 1);
    }

    #[test]
    fn the_last_heal_line_is_the_one_that_counts_and_the_last_kind_is_the_state() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().join("c");
        let row = |t: &str| format!("{{\"heal\": [{{\"type\": \"{t}\"}}]}}\n");
        std::fs::write(&at, format!("{}{}", row("first"), row("second"))).unwrap();
        let saved = saved_of(&at);
        assert_eq!(saved.heal.len(), 1);
        assert!(dumps(&saved.heal[0], false, false).contains("second"));
        assert!(saved.died_half_way());
        std::fs::write(&at, format!("{}{}", row("first"), line("ended"))).unwrap();
        assert!(!saved_of(&at).died_half_way() && saved_of(&at).last == Last::Ended);
        std::fs::write(
            &at,
            format!("{}{}{}", line("heal"), line("ended"), line("heal")),
        )
        .unwrap();
        assert!(
            saved_of(&at).died_half_way(),
            "a press that began after an ended one"
        );
    }

    #[test]
    fn a_line_cut_inside_a_character_costs_only_that_line() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().join("c");
        let mut bytes = line("heal").into_bytes();
        let korean = "{\"heal\": [{\"text\": \"처리\"}]}\n".as_bytes();
        bytes.extend_from_slice(&korean[..korean.len() - 7]); // cut inside the last character
        bytes.push(b'\n');
        bytes.extend_from_slice(line("settled").as_bytes());
        std::fs::write(&at, bytes).unwrap();
        let saved = saved_of(&at);
        assert!(
            saved.ran && saved.heal.len() == 1,
            "the file was lost as a whole"
        );
    }

    #[test]
    fn a_line_is_never_glued_to_a_torn_one() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().join("c");
        std::fs::write(&at, format!("{}{}", line("heal"), "{\"settled\": [{\"ty")).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .read(true)
            .open(&at)
            .unwrap();
        append_line(&mut f, "ended", &[]).unwrap();
        let saved = saved_of(&at);
        assert!(
            saved.last == Last::Ended && !saved.ran,
            "glued to the torn line"
        );
    }

    #[test]
    fn a_settled_line_means_the_effects_ran_whatever_the_name() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("press-1-1"),
            format!("{}{}", line("heal"), line("settled")),
        )
        .unwrap();
        match Claim::take(tmp.path(), "press-1-1").unwrap() {
            Taken::Done { settled, saved, .. } => assert!(!settled && saved.ran),
            _ => panic!("a press whose effects ran was taken for a fresh one"),
        }
        // a press that began and left no end: it died half way, so the next one only says so
        std::fs::write(tmp.path().join("press-1-2"), line("heal")).unwrap();
        assert!(matches!(
            Claim::take(tmp.path(), "press-1-2").unwrap(),
            Taken::Unfinished(..)
        ));
        // one that ended (or never began) may start
        std::fs::write(
            tmp.path().join("press-1-3"),
            format!("{}{}", line("heal"), line("ended")),
        )
        .unwrap();
        assert!(matches!(
            Claim::take(tmp.path(), "press-1-3").unwrap(),
            Taken::Fresh(_)
        ));
    }

    #[test]
    fn a_name_that_changed_hands_between_the_open_and_the_lock_is_not_taken_as_it_was() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("press-1-1"), "").unwrap();
        swap_once("");
        let taken = Claim::take(tmp.path(), "press-1-1").unwrap();
        no_hook();
        let Taken::Fresh(claim) = taken else {
            panic!("not taken")
        };
        // the lock is on the file the name has now, not on the one that was swapped out
        let other = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&claim.path)
            .unwrap();
        assert!(
            other.try_lock().is_err(),
            "the lock is on a file nobody can see"
        );
    }

    #[test]
    fn a_claim_given_back_is_only_the_one_that_was_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().join("more-1-advice.done");
        std::fs::write(&at, "").unwrap();
        // (the handle stays open: an inode is not reused while one is, which a bare number is)
        let seen = File::open(&at).unwrap();
        // another file under the name, nobody holding it: not the one that was seen
        std::fs::remove_file(&at).unwrap();
        std::fs::write(&at, "other").unwrap();
        Claim::give_back_seen(&at, Some(&seen));
        assert!(at.exists(), "a file this press never saw was removed");
        // the one that was seen, held by a live press: stays
        let at2 = tmp.path().join("more-1-lane.done");
        std::fs::write(&at2, "").unwrap();
        let seen2 = File::open(&at2).unwrap();
        let live = hold(&at2);
        Claim::give_back_seen(&at2, Some(&seen2));
        assert!(at2.exists(), "a claim a live press holds was removed");
        drop(live);
        // swapped between the open and the lock: the handle is the one seen, the name is not
        swap_once("other");
        Claim::give_back_seen(&at2, Some(&seen2));
        no_hook();
        assert_eq!(std::fs::read_to_string(&at2).unwrap(), "other");
        // the one that was seen, free: goes
        let at3 = tmp.path().join("more-1-third.done");
        std::fs::write(&at3, "").unwrap();
        let seen3 = File::open(&at3).unwrap();
        Claim::give_back_seen(&at3, Some(&seen3));
        assert!(!at3.exists());
    }

    #[test]
    fn a_name_is_settled_from_either_form() {
        let tmp = tempfile::tempdir().unwrap();
        for (from, to) in [
            ("press-1-1.done", "press-1-1.settled"),
            ("press-1-2", "press-1-2.settled"),
        ] {
            std::fs::write(tmp.path().join(from), "x").unwrap();
            Claim::settle_path(&tmp.path().join(from));
            assert!(tmp.path().join(to).exists() && !tmp.path().join(from).exists());
        }
    }
}
