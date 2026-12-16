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

/// What a repair row merges: claim subjects or concept names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairKind {
    Subject,
    Concept,
}

impl RepairKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Subject => "subject",
            Self::Concept => "concept",
        }
    }
}

/// The agent's judgment on one repair group (`card_types.RepairJudgment`): what the card draws of
/// it. `variants` are the judged group's spellings, sorted.
#[derive(Debug, Clone, PartialEq)]
pub struct RepairJudgment {
    pub verdict: String,
    pub reason: String,
    pub variants: Vec<String>,
}

/// One group of the execute lane (`card_types.Repair`).
#[derive(Debug, Clone, PartialEq)]
pub struct Repair {
    pub subject: String,
    pub variants: Vec<String>,
    pub rows: i64,
    pub notes: i64,
    pub judgment: Option<RepairJudgment>,
    pub kind: RepairKind,
}

/// One session-end call the agent made (`card_types.ProposedVerdict`, without the claim pairs the
/// live card looks up). `sessions` and `works` are the grouped row's parallel lists, empty on an
/// ungrouped one.
#[derive(Debug, Clone, PartialEq)]
pub struct Review {
    pub session_id: String,
    pub note: String,
    /// `used` or `contested`.
    pub kind: String,
    pub at: String,
    pub note_title: String,
    pub work: String,
    pub sessions: Vec<String>,
    pub works: Vec<String>,
    pub reason: String,
}

impl Review {
    /// `r.sessions or [r.session_id]`.
    pub fn session_ids(&self) -> Vec<&str> {
        if self.sessions.is_empty() {
            vec![&self.session_id]
        } else {
            self.sessions.iter().map(String::as_str).collect()
        }
    }
}

/// The 채점 줄's reading: the owner's tally, or the fact that it could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Score {
    Scored { agreed: i64, compared: i64 },
    Unreadable,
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
