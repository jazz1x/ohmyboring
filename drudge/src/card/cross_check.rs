//! The head line's cross-check (`card._nodes.cross_check` · `_live_approved` · `_live_resolve` ·
//! `card_verdicts.confirm_past`): yesterday's 「해」, each checked against whether its note still
//! resolves from today's registers.
//!
//! A 404 from `/claim-source` establishes absence; a door failure (5xx, 불통) leaves the approval
//! unknown — the card never reads a dead door as 「했다」. A dead `/approved` is not a value
//! either: it stops the run.

use super::Stop;
use super::door::{Door, quote};
use super::py::{Exc, Py};
use super::pyd::{self, FieldError};
use super::registers::ProjectRegisters;
use super::types::{ANSWER_REGISTERS, NO_CURRENT_CLAIM, Resolved};
use super::wire::{Reply, decode};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The confirmation window on the card's head line: yesterday's and the day before's approvals.
pub const CONFIRM_SINCE_HOURS: i64 = 48;

/// One 「해」 from a past card, as `/approved` reports it.
#[derive(Debug, Clone)]
pub struct PastApproved {
    pub session: String,
    pub note: String,
    pub at: String,
}

/// `card_types.Confirmation`: the past approvals as note paths.
#[derive(Debug, Clone)]
pub struct Confirmation {
    pub total: usize,
    pub done: Vec<String>,
    pub pending: Vec<String>,
    pub unknown: Vec<(String, String)>,
    pub session: Option<String>,
}

/// `_live_approved(hours)`.
pub async fn approved(door: &Door, hours: i64) -> Result<Vec<PastApproved>, Stop> {
    let payload = door.json(&format!("/approved?since_hours={hours}")).await?;
    let mut out = Vec::new();
    for item in payload
        .item("approved")
        .and_then(Py::iterate)
        .map_err(Exc::crash)?
    {
        let session = item.item("session").map_err(Exc::crash)?;
        let note = item.item("note").map_err(Exc::crash)?;
        let at = item.item("at").map_err(Exc::crash)?;
        let fields = [("session", session), ("note", note), ("at", at)];
        let mut errors: Vec<FieldError> = Vec::new();
        let mut texts = Vec::new();
        for (name, value) in fields {
            match pyd::string(&[name.to_owned()], value, 0) {
                Ok(s) => texts.push(s),
                Err(e) => errors.push(e),
            }
        }
        if !errors.is_empty() {
            return Err(Stop::Refused(pyd::render("PastApproved", &errors)));
        }
        let mut texts = texts.into_iter();
        if let (Some(session), Some(note), Some(at)) = (texts.next(), texts.next(), texts.next()) {
            out.push(PastApproved { session, note, at });
        }
    }
    Ok(out)
}

/// Resolutions of `(subject, register)` through `/claim-source`, asked once each per run: the
/// cross-check and the resolve step share them.
pub struct Resolver<'a> {
    door: &'a Door,
    cache: HashMap<(String, String), Resolved>,
}

impl<'a> Resolver<'a> {
    pub fn new(door: &'a Door) -> Self {
        Self {
            door,
            cache: HashMap::new(),
        }
    }

    pub async fn resolve(&mut self, subject: &str, register: &str) -> Result<Resolved, Stop> {
        let key = (subject.to_owned(), register.to_owned());
        if let Some(known) = self.cache.get(&key) {
            return Ok(known.clone());
        }
        let live = self.live(subject).await?;
        self.cache.insert(key, live.clone());
        Ok(live)
    }

    /// `_live_resolve`: a recurrence source is already a note path and needs no round trip;
    /// every failure of the door is an [`Resolved::Unresolved`] value.
    async fn live(&self, subject: &str) -> Result<Resolved, Stop> {
        if subject.starts_with('/') {
            return Ok(Resolved::Note(subject.to_owned()));
        }
        let url = format!(
            "{}/claim-source?subject={}",
            self.door.base(),
            quote(subject)
        );
        let unresolved = |reason: String| Ok(Resolved::Unresolved { reason });
        match self.door.wire().get(&url).await? {
            Reply::Status(404, _) => unresolved(NO_CURRENT_CLAIM.to_owned()),
            Reply::Status(code, _) => unresolved(format!("claim-source answered {code}")),
            Reply::Down(text) => unresolved(format!("claim-source unreachable: {text}")),
            Reply::Body(bytes) => {
                let payload = decode(&bytes)?;
                let note = payload.item("note").map_err(Exc::crash)?;
                let note = pyd::string(&["note".to_owned()], note, 0)
                    .map_err(|e| Stop::Refused(pyd::render("ResolvedNote", &[e])))?;
                Ok(Resolved::Note(note))
            }
        }
    }
}

/// `confirm_past`: partition the past approvals against the notes today's registers resolve to.
/// A failure while resolving degrades the run — what a dead door cannot disprove stays unknown.
pub fn confirm_past(
    past: &[PastApproved],
    today_notes: &BTreeSet<String>,
    failures: &[String],
) -> Confirmation {
    let reason = {
        let mut unique: Vec<&str> = failures.iter().map(String::as_str).collect();
        unique.sort_unstable();
        unique.dedup();
        unique.join("; ")
    };
    let mut confirmation = Confirmation {
        total: past.len(),
        done: Vec::new(),
        pending: Vec::new(),
        unknown: Vec::new(),
        session: past.first().map(|p| p.session.clone()),
    };
    for item in past {
        if today_notes.contains(&item.note) {
            confirmation.pending.push(item.note.clone());
        } else if failures.is_empty() {
            confirmation.done.push(item.note.clone());
        } else {
            confirmation
                .unknown
                .push((item.note.clone(), reason.clone()));
        }
    }
    confirmation
}

/// The advise queue's priority pairs and the head line's confirmation.
pub struct Checked {
    pub confirmation: Option<Confirmation>,
    pub priority: Vec<(String, String)>,
}

/// `cross_check`: without past approvals there is nothing to confirm and nothing to put first.
pub async fn cross_check(
    door: &Door,
    resolver: &mut Resolver<'_>,
    registers: &ProjectRegisters,
) -> Result<Checked, Stop> {
    let past = approved(door, CONFIRM_SINCE_HOURS).await?;
    if past.is_empty() {
        return Ok(Checked {
            confirmation: None,
            priority: Vec::new(),
        });
    }
    let mut today_notes = BTreeSet::new();
    let mut note_to_pick: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut failures = Vec::new();
    for (project, regs) in registers.items() {
        for name in ANSWER_REGISTERS {
            for subject in regs.sources_of(name) {
                match resolver.resolve(subject, name).await? {
                    Resolved::Note(note) => {
                        today_notes.insert(note.clone());
                        note_to_pick
                            .entry(note)
                            .or_insert_with(|| (project.clone(), subject.clone()));
                    }
                    Resolved::Unresolved { reason } if reason != NO_CURRENT_CLAIM => {
                        failures.push(reason);
                    }
                    Resolved::Unresolved { .. } => {}
                }
            }
        }
        for path in regs.sources_of("recurrences") {
            today_notes.insert(path.clone());
            note_to_pick
                .entry(path.clone())
                .or_insert_with(|| (project.clone(), path.clone()));
        }
    }
    let confirmation = confirm_past(&past, &today_notes, &failures);
    let priority: BTreeSet<(String, String)> = confirmation
        .pending
        .iter()
        .filter_map(|note| note_to_pick.get(note).cloned())
        .collect();
    Ok(Checked {
        confirmation: Some(confirmation),
        priority: priority.into_iter().collect(),
    })
}
