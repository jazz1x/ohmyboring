//! The values a button press is made of (`agents/slack/card_types.py`, the press half): the
//! vocabulary, the trusted press, what a row shows while it is worked on, and the effects the
//! decision table hands to its interpreter.

use crate::card::types::RepairKind;
use crate::hook::pyfmt::J;

/// The buttons every lane has; the review lane adds [`DELEGATE`].
pub const CHOICES: [&str; 3] = ["do", "defer", "drop"];
pub const DELEGATE: &str = "delegate";
pub const COMMENT: &str = "comment";
pub const UNCLEAR: &str = "unclear";
pub const COMMENT_CALLBACK_ID: &str = "card:comment";
pub const COMMENT_BLOCK_ID: &str = "comment";
pub const COMMENT_ACTION_ID: &str = "text";
pub const COMMENTS_IN_PROMPT: usize = 5;
pub const COMMENT_MAX_CHARS: usize = 1000;
pub const COMMENT_WINDOW_HOURS: i64 = 168;
/// The judge a delegated edge names: the agent lineage, never the owner.
pub const AGENT_DELEGATED: &str = "agent:delegated";
/// The judge a button press names: the owner's hand.
pub const OWNER: &str = "owner";
pub const MORE_LANES: [&str; 4] = ["repair", "advice", "review", "sample"];
pub const MORE_ACTION_PREFIX: &str = "card:more:";
/// `SAMPLE_CONFIRM`: the `sample` a 확인용 표본 row's value carries.
pub const SAMPLE_CONFIRM: &str = "confirm";

/// Who pressed which button of which card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub idx: i64,
    pub choice: String,
    pub user: String,
    pub card_ts: String,
    pub channel: String,
}

/// What the row's value says it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lane {
    Repair {
        subject: String,
        kind: RepairKind,
    },
    Advice {
        note: String,
    },
    Review {
        session: String,
        sessions: Vec<String>,
        note: String,
        /// `used` or `contested`.
        kind: String,
        sample: bool,
    },
}

impl Lane {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Repair { .. } => "repair",
            Self::Advice { .. } => "advice",
            Self::Review { .. } => "review",
        }
    }
}

/// A press the owner made on a row we can read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Press {
    pub key: Key,
    pub lane: Lane,
}

/// A 「[더보기]」 press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MorePress {
    pub lane: String,
    pub user: String,
    pub card_ts: String,
    pub channel: String,
}

/// A 「💬」 press: the modal opens on the click's trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentOpen {
    pub idx: i64,
    pub user: String,
    pub card_ts: String,
    pub channel: String,
    pub trigger_id: String,
}

/// A comment modal's submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentSubmit {
    pub idx: i64,
    pub user: String,
    pub card_ts: String,
    pub channel: String,
    pub text: String,
}

/// What a lane's 「[더보기]」 already sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoreSent {
    pub ts: String,
    pub n: i64,
}

/// Where one card row lives, what the door needs to settle a merge row itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowRef {
    pub channel: String,
    pub card_ts: String,
    pub idx: i64,
}

/// What a pressed row shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Done(String),
    Failed(String),
    Received(String),
    /// Rust only: a press that stopped half way, said without calling it a failure.
    Unfinished(String),
}

/// What the door answered to a merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairResult {
    Done {
        deleted_rows: i64,
        reread_notes: i64,
        owner_held: Vec<String>,
        kind: RepairKind,
        rewritten_notes: Option<i64>,
    },
    Failed {
        deleted_rows: i64,
        reread_notes: i64,
        reason: String,
        owner_held: Vec<String>,
    },
    Unanswered {
        reason: String,
    },
}

/// One event-log row to write.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub event: String,
    pub fields: Vec<(String, J)>,
}

/// What a press does to the outside world, in the order it does it.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Record(Record),
    Consumption {
        session: String,
        kind: String,
        paths: Vec<String>,
        judge: Option<String>,
    },
    ExecuteRepair {
        subject: String,
        kind: RepairKind,
    },
}

/// The model's answer for a 「맡길게요」, or the fact it could not give one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delegated {
    Judgment {
        kind: String,
        reason: String,
        comment_ids: Vec<i64>,
    },
    Failed(String),
}

/// One owner comment as a judge reads it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerComment {
    pub id: i64,
    pub at: String,
    pub text: String,
}

pub fn fields<const N: usize>(pairs: [(&str, J); N]) -> Vec<(String, J)> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}
