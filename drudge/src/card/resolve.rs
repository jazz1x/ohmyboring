//! The resolve node both the advice step and the posting run walk (`card._nodes.resolve`): each
//! proposal's subject to its note path through the door, then the 7-day / 72-hour suppression.
//!
//! A subject that does not resolve is dropped as a value — 「근거 노트 없음」 never rides a card.
//! Fewer than three, even zero, ships.

use super::Stop;
use super::cross_check::Resolver;
use super::history::History;
use super::types::{Proposal, Resolved};
use super::verdicts::suppressed;
use chrono::{DateTime, Utc};

/// What the resolve node counted besides the proposals it kept.
pub struct Resolution {
    pub kept: Vec<Proposal>,
    pub suppressed: usize,
    pub unresolved: usize,
    pub same_note: usize,
}

/// subject to note path, for whatever came in, then the suppression on the history already read.
pub async fn resolve(
    resolver: &mut Resolver<'_>,
    proposals: Vec<Proposal>,
    history: &History,
    now: DateTime<Utc>,
) -> Result<Resolution, Stop> {
    let mut picked: Vec<Proposal> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let (mut unresolved, mut same_note) = (0, 0);
    for mut proposal in proposals {
        match resolver
            .resolve(&proposal.subject, &proposal.register)
            .await?
        {
            Resolved::Unresolved { .. } => unresolved += 1,
            Resolved::Note(note) if seen.contains(&note) => same_note += 1,
            Resolved::Note(note) => {
                seen.push(note.clone());
                proposal.note = note;
                picked.push(proposal);
            }
        }
    }
    let (kept, dropped) = suppressed(picked, history, now)?;
    Ok(Resolution {
        kept,
        suppressed: dropped.len(),
        unresolved,
        same_note,
    })
}
