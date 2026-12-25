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

/// The value a claim replaced: its text, the note it came from, when it was sealed (ISO UTC).
#[derive(Debug, Clone, PartialEq)]
pub struct SealedValue {
    pub value: String,
    pub note: String,
    pub superseded_at: String,
}

/// One current claim of a row's note and what it replaced (`prior` is none when the engine found
/// no sealed earlier value).
#[derive(Debug, Clone, PartialEq)]
pub struct ValuePair {
    pub subject: String,
    pub predicate: String,
    pub value: String,
    pub prior: Option<SealedValue>,
}

/// What `/claim-priors` said of a row's note: its pairs, or that they could not be read — which
/// the row says, and never draws as an absent prior.
#[derive(Debug, Clone, PartialEq)]
pub enum Pairs {
    Found(Vec<ValuePair>),
    Unread,
}

/// A note nobody looked up has no pairs.
pub static NO_PAIRS: Pairs = Pairs::Found(Vec::new());

impl Pairs {
    /// `row.pairs_unread or any(p.prior is not None ...)`: the row draws new | prior side by side.
    pub fn draws_carousel(&self) -> bool {
        match self {
            Self::Unread => true,
            Self::Found(pairs) => pairs.iter().any(|p| p.prior.is_some()),
        }
    }

    pub fn unread(&self) -> bool {
        matches!(self, Self::Unread)
    }

    /// The `pairs` and `pairs_unread` a model dump ends with.
    fn dump(&self) -> [(&'static str, J); 2] {
        let pairs = match self {
            Self::Unread => Vec::new(),
            Self::Found(found) => found
                .iter()
                .map(|p| {
                    let prior = p.prior.as_ref().map_or(J::Null, |s| {
                        J::obj([
                            ("value", J::str(&s.value)),
                            ("note", J::str(&s.note)),
                            ("superseded_at", J::str(&s.superseded_at)),
                        ])
                    });
                    J::obj([
                        ("subject", J::str(&p.subject)),
                        ("predicate", J::str(&p.predicate)),
                        ("value", J::str(&p.value)),
                        ("prior", prior),
                    ])
                })
                .collect(),
        };
        [
            ("pairs", J::Arr(pairs)),
            ("pairs_unread", J::Bool(self.unread())),
        ]
    }
}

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
/// posted card draws: the card keeps those by note, see [`Pairs`]).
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

impl Proposal {
    /// `model_dump(by_alias=True)` with the pairs the card looked up for its note.
    pub fn dump(&self, pairs: &Pairs) -> J {
        let mut fields = vec![
            ("subject".to_owned(), J::str(&self.subject)),
            ("note".to_owned(), J::str(&self.note)),
            ("project".to_owned(), J::str(&self.project)),
            ("register".to_owned(), J::str(&self.register)),
            ("bottleneck".to_owned(), J::str(&self.bottleneck)),
            ("advice".to_owned(), J::str(&self.advice)),
            (
                "evidence".to_owned(),
                J::Arr(self.evidence.iter().map(Evidence::to_j).collect()),
            ),
        ];
        fields.extend(pairs.dump().map(|(k, v)| (k.to_owned(), v)));
        J::Obj(fields)
    }
}

/// What a repair row merges: claim subjects or concept names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairKind {
    Subject,
    Concept,
    /// C-MERGE-BATCH1: the one row whose press merges every plural-only bundle.
    ConceptPlural,
}

/// The batch row has no subject of its own; this is the key its hold and its events carry
/// (`card_types.PLURAL_BATCH_SUBJECT`).
pub const PLURAL_BATCH_SUBJECT: &str = "concept-plural-batch";

impl RepairKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Subject => "subject",
            Self::Concept => "concept",
            Self::ConceptPlural => "concept-plural",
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
    /// What the merge changes (rows, notes not already spelled as `subject`); `None` from an
    /// older engine, and the card then says no count.
    pub change_rows: Option<i64>,
    pub change_notes: Option<i64>,
    pub judgment: Option<RepairJudgment>,
    pub kind: RepairKind,
    /// `PluralBatchRepair.examples`: a few "plural → singular" lines; empty (and not dumped) on
    /// every other row.
    pub examples: Vec<String>,
}

impl Repair {
    /// `model_dump()`. The judgment's other fields are the defaults `judged_map` never sets: its
    /// subject is the group's, the judge and the prompt version are the repair judge's own.
    pub fn dump(&self) -> J {
        let strings = |v: &[String]| J::Arr(v.iter().map(J::str).collect());
        let judgment = self.judgment.as_ref().map_or(J::Null, |j| {
            J::obj([
                ("subject", J::str(&self.subject)),
                ("variants", strings(&j.variants)),
                ("verdict", J::str(&j.verdict)),
                ("reason", J::str(&j.reason)),
                ("judge", J::str("agent:repair-judge")),
                ("prompt_version", J::Int(2)),
                ("comment_ids", J::Arr(Vec::new())),
            ])
        });
        let mut fields = vec![
            ("subject", J::str(&self.subject)),
            ("variants", strings(&self.variants)),
            ("rows", J::Int(self.rows)),
            ("notes", J::Int(self.notes)),
            ("change_rows", self.change_rows.map_or(J::Null, J::Int)),
            ("change_notes", self.change_notes.map_or(J::Null, J::Int)),
            ("judgment", judgment),
            ("kind", J::str(self.kind.name())),
        ];
        if self.kind == RepairKind::ConceptPlural {
            fields.push(("examples", strings(&self.examples)));
        }
        J::Obj(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    }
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
    /// `model_dump()` with the pairs the card looked up for its note.
    pub fn dump(&self, pairs: &Pairs) -> J {
        let strings = |v: &[String]| J::Arr(v.iter().map(J::str).collect());
        let mut fields = vec![
            ("session_id".to_owned(), J::str(&self.session_id)),
            ("note".to_owned(), J::str(&self.note)),
            ("kind".to_owned(), J::str(&self.kind)),
            ("at".to_owned(), J::str(&self.at)),
            ("note_title".to_owned(), J::str(&self.note_title)),
            ("work".to_owned(), J::str(&self.work)),
            ("sessions".to_owned(), strings(&self.sessions)),
            ("works".to_owned(), strings(&self.works)),
            ("reason".to_owned(), J::str(&self.reason)),
        ];
        fields.extend(pairs.dump().map(|(k, v)| (k.to_owned(), v)));
        J::Obj(fields)
    }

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
