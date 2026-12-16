//! The card's value layer (`card_types.py`): what a proposal is, what a subject resolves to.

use super::py::Py;
use crate::hook::pyfmt::J;

/// The registers an answer can be asked from and a proposal can cite.
pub const ANSWER_REGISTERS: [&str; 3] = ["next_actions", "risks", "stalled"];
/// Where a bottleneck can come from, in the owner's order: 재발 → 위험 → 정체.
pub const BOTTLENECK_REGISTERS: [&str; 3] = ["recurrences", "risks", "stalled"];

/// `card_types.NO_CURRENT_CLAIM`: the door answered 404 and the subject has no current claim.
pub const NO_CURRENT_CLAIM: &str = "no current claim for subject";

pub const MIN_BOTTLENECK_CHARS: usize = 10;
pub const MIN_ADVICE_CHARS: usize = 10;
pub const MIN_QUOTE_CHARS: usize = 12;

/// One cited note, its quote found at `line` (1-based) of the note's own text.
#[derive(Debug, Clone, PartialEq)]
pub struct Evidence {
    pub note: String,
    pub quote: String,
    pub line: i64,
    pub superseded_by: Vec<String>,
}

impl Evidence {
    /// `Evidence.model_dump()`, fields in the model's order.
    pub fn to_j(&self) -> J {
        J::obj([
            ("note", J::str(&self.note)),
            ("quote", J::str(&self.quote)),
            ("line", J::Int(self.line)),
            (
                "superseded_by",
                J::Arr(self.superseded_by.iter().map(J::str).collect()),
            ),
        ])
    }
}

/// One thing the card advises (`card_types.Proposal`, without the value-pair fields that only the
/// posted card draws).
#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    pub subject: String,
    /// The current claim's path the door resolved `subject` to; empty until resolve fills it.
    pub note: String,
    pub project: String,
    pub register: String,
    pub bottleneck: String,
    pub advice: String,
    pub evidence: Vec<Evidence>,
}

/// What a subject resolves to through `/claim-source`.
#[derive(Debug, Clone, PartialEq)]
pub enum Resolved {
    Note(String),
    /// No current claim, or no answer at all; `reason` tells which (only
    /// [`NO_CURRENT_CLAIM`] proves absence).
    Unresolved {
        reason: String,
    },
}

/// `str(s)` of every item of a register's `sources`.
pub fn texts_of(items: &[Py]) -> Vec<String> {
    items.iter().map(Py::text).collect()
}
