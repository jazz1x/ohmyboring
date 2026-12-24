//! C-SURALL2 Z1: the three places pg locks claim rows (`FOR UPDATE OF c`), done on Surreal.
//!
//! pg takes row locks so that two requests on one slot wait for each other. Surreal has snapshot
//! isolation and no row lock: a transaction that only READS a row does not conflict with one that
//! writes it, so a read-then-write loses an update silently (a lost update, not an error). The
//! equivalent is a write both transactions make: every transaction here first bumps a
//! `claim_slot:<subject, predicate>` guard row, which turns "reads the slot" into a write-write
//! conflict on the guard. The loser fails at COMMIT with a conflict error and the whole
//! transaction is sent again (over HTTP only `BEGIN ... COMMIT` inside one request is a
//! transaction, so a retry is a new request that re-reads).
//!
//! The three places, by what they replace in `store.rs`:
//! - `claim_slot_upsert`  <- `lock_claim_slot_on` + the upsert and seal of `upsert_claim_with_anchor_on`
//! - `seal_note`          <- `lock_claim_slots_of` + `seal_superseded_claims` (every slot of a note)
//! - `merge_split_subject` <- `lock_split_slots` + `Store::merge_split_subject`
//!
//! They work on Surreal's own rows: `claim_row` (every claim, sealed ones too), the vector `claim`
//! table (open claims with an embedding), `document` and `edge`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::claim_reads::epoch_micros;
use super::reads::en_us_order;
use super::{KEY_SEP, RpcReply, SurrealClient, claim_key, floats, rejection, text, texts};
use crate::ingest::{canon, group_key};
use crate::split_subjects::{Found, Merged, find_group};

/// Whole-transaction resends before a conflict goes up as an error. A conflict means another
/// transaction committed a write to the same guard between this one's snapshot and its COMMIT, so
/// each failed attempt is somebody else's progress: k writers racing for one slot cost at most
/// k-1 conflicts for the unluckiest. The writers of one slot are the ingest, the door, a seal
/// pass and a repair, single digits at the busiest; 8 clears that with room and still ends in
/// well under a second of backoff, so a stuck conflict reads as an error, not a hang.
pub const TX_RETRIES: u32 = 8;

/// What the split merge throws when the rows it planned on changed before it committed: not a
/// Surreal conflict, but the same remedy (read again, plan again).
const SPLIT_STALE: &str = "z1-split-stale";
/// Thrown by a note write when a project table was made after it listed them (`doc_tx.rs`).
pub(super) const TABLES_STALE: &str = "project-tables-stale";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxPlace {
    Slot,
    Note,
    Split,
    /// C0b1: a note's `document` + `chunk` rows written by the engine (`doc_tx.rs`).
    Doc,
}

impl TxPlace {
    pub const ALL: [Self; 4] = [Self::Slot, Self::Note, Self::Split, Self::Doc];

    fn index(self) -> usize {
        match self {
            Self::Slot => 0,
            Self::Note => 1,
            Self::Split => 2,
            Self::Doc => 3,
        }
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Slot => "slot",
            Self::Note => "note",
            Self::Split => "split",
            Self::Doc => "doc",
        }
    }
}

#[derive(Debug, Default)]
struct Cell {
    committed: AtomicU64,
    conflicts: AtomicU64,
    retries: AtomicU64,
    exhausted: AtomicU64,
}

/// Per place: transactions committed, conflicts seen, resends made, requests that gave up.
#[derive(Debug, Default)]
pub struct TxStats {
    cells: [Cell; 4],
    /// Tests only: the next `tx_once` of any clone stops here until released (`hold_next_tx`).
    #[cfg(test)]
    gate: std::sync::Mutex<Option<std::sync::Arc<TxGate>>>,
}

/// The two ends of one stop: `reached` is told when a request arrives, `go` lets it send.
#[cfg(test)]
#[derive(Debug, Default)]
pub(super) struct TxGate {
    pub(super) reached: tokio::sync::Notify,
    pub(super) go: tokio::sync::Notify,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxCount {
    pub committed: u64,
    pub conflicts: u64,
    pub retries: u64,
    pub exhausted: u64,
}

pub(super) enum Attempt<T> {
    Done(T),
    Conflict(String),
}

/// Who asks for the split merge: the owner may rewrite owner-written notes, anyone else leaves
/// them as they are (`Store::merge_split_subject`'s `Standing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitStanding {
    Owner,
    NotOwner,
}

/// One claim row to write, in the terms `Store::upsert_claim_with_anchor` takes.
#[derive(Debug, Clone, Copy)]
pub struct ClaimWrite<'a> {
    pub subject: &'a str,
    pub predicate: &'a str,
    pub value: &'a str,
    pub source_path: &'a str,
    pub valid_from_us: i64,
    pub embedding: &'a [f32],
    pub kind: &'a str,
    pub confidence: &'a str,
    pub anchor: Option<&'a str>,
    pub anchor_hash: Option<&'a str>,
    pub anchor_symbol: Option<&'a str>,
}

#[derive(Deserialize)]
struct LiveRow {
    subject: String,
    predicate: String,
    source_path: String,
    valid_from_us: i64,
}

#[derive(Deserialize)]
struct SplitAnswer {
    deleted: u64,
    reread: u64,
    owner_held: Vec<String>,
}

fn opt(v: Option<&str>) -> String {
    v.map_or_else(|| "NONE".to_owned(), text)
}

/// The guard of one slot, keyed the way pg's lock is: by the canon spelling of subject and
/// predicate (`lock_claim_slot_on` matches `canon(c.subject) = canon($1)`), so two spellings of
/// one slot meet on one guard.
fn guard_key(subject: &str, predicate: &str) -> String {
    format!("{}{KEY_SEP}{}", canon(subject), canon(predicate))
}

/// `LET $guards = [..]` for these `(subject, predicate)` pairs: their canon keys, each once.
fn guards_let<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let keys: std::collections::BTreeSet<String> =
        pairs.into_iter().map(|(s, p)| guard_key(s, p)).collect();
    let keys: Vec<String> = keys.into_iter().collect();
    format!("LET $guards = {};", texts(&keys))
}

/// `[[s, p], ..]` as a SurrealQL literal, each pair once.
fn pairs_literal(pairs: &[(String, String)]) -> String {
    let set: std::collections::BTreeSet<&(String, String)> = pairs.iter().collect();
    let inner: Vec<String> = set
        .into_iter()
        .map(|(s, p)| format!("[{},{}]", text(s), text(p)))
        .collect();
    format!("[{}]", inner.join(","))
}

/// Throws `SPLIT_STALE` when the pairs a transaction planned its guards on are not the pairs in
/// `$slots` any more (a spelling appeared or went away since the plan was read).
const SLOTS_UNCHANGED: &str = "IF array::len(array::complement($slots, $planned)) > 0 OR \
     array::len(array::complement($planned, $slots)) > 0 { THROW 'z1-split-stale'; };";

/// The write both sides of a race make; the Surreal stand-in for pg's row lock.
const BUMP_GUARDS: &str =
    "FOR $g IN $guards { UPSERT type::record('claim_slot', $g) SET n = (n ?? 0) + 1; };";

/// How many slots one condition names. The server's parser stops an expression nested deeper than
/// its limit (`Exceeded expression recursion depth limit`), and a chain of `OR` is as deep as it is
/// long: 116 slots parsed and 118 did not.
const SLOTS_PER_READ: usize = 24;

/// Conditions true of the `claim_row` rows in these `(subject, predicate)` slots, each slot once,
/// `SLOTS_PER_READ` slots to a condition: a read over all the slots is the union of one read per
/// condition (`union_of`), however many slots there are. No slot is one condition, `false`.
///
/// They stand where `[subject, predicate] INSIDE $slots` stood: that form is a table scan on
/// v3.3.5 (`pre_decode_filter: no (unsupported predicate)`, 166,802 rows with their embeddings,
/// 9.3 seconds); these are read off the `claim_row_slot` index.
fn slot_filters<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<String> {
    let set: std::collections::BTreeSet<(&str, &str)> = pairs.into_iter().collect();
    if set.is_empty() {
        return vec!["false".to_owned()];
    }
    let each: Vec<String> = set
        .into_iter()
        .map(|(s, p)| format!("(subject = {} AND predicate = {})", text(s), text(p)))
        .collect();
    each.chunks(SLOTS_PER_READ)
        .map(|group| group.join(" OR "))
        .collect()
}

/// The reads `read` makes, one per condition, as one expression for the rows of all of them: the
/// read itself when there is one condition, else a flat list of them (not nested, so as deep as
/// one read however many conditions). Each read sees the transaction's own writes, so the union is
/// the read the long condition would have made.
fn union_of(filters: &[String], read: impl Fn(&str) -> String) -> String {
    match filters {
        [one] => read(one),
        many => format!(
            "array::flatten([{}])",
            many.iter()
                .map(|f| format!("({})", read(f)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The notes that hold a row in the slots `filter` names, which of them (or of the notes that
/// replaced them) the owner wrote, and which are retired: `Store`'s `RETIRED_NOTE` over Surreal's
/// rows. A `supersedes` edge retires its older note when its newer note exists and either the
/// newer note is owner-written or the older one is not. Documents are read by record key (the
/// key is the note's path), not by a scan of the table.
fn retired_lets(filters: &[String]) -> String {
    retired_parts(filters)
        .iter()
        .map(LetPart::statement)
        .collect::<Vec<_>>()
        .join("\n")
}

/// One `LET $var = <selects>;` of a transaction: kept as parts so that the plan test can take each
/// select to the server's EXPLAIN with the same text the transaction sends. A part that reads
/// slots has a select per condition (`slot_filters`), and the variable holds all their rows.
pub(super) struct LetPart {
    var: &'static str,
    selects: Vec<String>,
    distinct: bool,
    batched: Option<&'static str>,
}

const EDGE_KEYS_PER_READ: usize = 32;

impl LetPart {
    fn new(var: &'static str, selects: Vec<String>, distinct: bool) -> Self {
        Self {
            var,
            selects,
            distinct,
            batched: None,
        }
    }

    fn batched_over(mut self, list: &'static str) -> Self {
        self.batched = Some(list);
        self
    }

    pub(super) fn selects(&self) -> &[String] {
        &self.selects
    }

    fn statement(&self) -> String {
        let Self {
            var,
            selects,
            distinct,
            batched,
        } = self;
        let mut value = union_of(selects, ToOwned::to_owned);
        if let Some(list) = batched {
            value = format!(
                "array::flatten(array::map(array::clump(${list}, {EDGE_KEYS_PER_READ}), |${list}| ({value})))"
            );
        }
        if *distinct {
            format!("LET ${var} = array::distinct({value});")
        } else {
            format!("LET ${var} = {value};")
        }
    }
}

pub(super) fn retired_parts(filters: &[String]) -> Vec<LetPart> {
    let per = |read: fn(&str) -> String| filters.iter().map(|f| read(f)).collect::<Vec<_>>();
    vec![
        LetPart::new("paths", per(|f| format!("SELECT VALUE source_path FROM claim_row WHERE ({f})")), true),
        LetPart::new("dsts", per(|f| format!("SELECT VALUE string::concat('doc:', source_path) FROM claim_row WHERE ({f})")), true),
        LetPart::new("srcs", vec!["SELECT VALUE string::slice(src, 4) FROM edge WHERE kind = 'supersedes' AND dst INSIDE $dsts".to_owned()], true).batched_over("dsts"),
        LetPart::new("src_docs", vec!["SELECT VALUE source_path FROM array::map($srcs, |$p| type::record('document', $p)) WHERE source_path != NONE".to_owned()], false),
        LetPart::new("owners", vec!["SELECT VALUE source_path FROM array::map(array::union($paths, $srcs), |$p| type::record('document', $p)) WHERE author = 'owner'".to_owned()], false),
        LetPart::new("retired", vec!["SELECT VALUE string::slice(dst, 4) FROM edge WHERE kind = 'supersedes' AND dst INSIDE $dsts AND string::slice(src, 4) INSIDE $src_docs AND (string::slice(src, 4) INSIDE $owners OR !(string::slice(dst, 4) INSIDE $owners))".to_owned()], false).batched_over("dsts"),
    ]
}

/// The select of `open_rows_to_claim` over one condition.
pub(super) fn open_rows_select(filter: &str) -> String {
    format!(
        "SELECT * FROM claim_row WHERE ({filter}) AND superseded_us = NONE AND embedding != NONE AND origin != NONE AND project != NONE AND (cid = $force OR !record::exists(type::record('claim', cid)))"
    )
}

/// Open rows of the slots `filters` name that are missing from `claim` are put back from
/// `claim_row` with their stored embedding: pg keeps it on a sealed row, so a promoted row returns
/// with its own floats. `$force` is the row written now, put in even if present (its embedding may
/// be new). A `claim` row is keyed by its `cid`, so "missing" is a look at that key.
fn open_rows_to_claim(filters: &[String]) -> String {
    let select = union_of(filters, open_rows_select);
    format!(
        "FOR $r IN ({select}) {{
    UPSERT type::record('claim', $r.cid) CONTENT {{cid: $r.cid, subject: $r.subject, predicate: $r.predicate,
        valid_from_us: $r.valid_from_us, source_path: $r.source_path, origin: $r.origin, project: $r.project,
        kind: $r.kind, anchor: $r.anchor, stale_us: $r.stale_us, embedding: $r.embedding}};
}};"
    )
}

/// The rows a transaction wrote to or took out of the vector `claim` table, added to
/// `vector_meta:claim.dirty` (what `swap_if_changed` reads). Since C0b1 bundle 3 no copy from pg
/// bumps it, so each write transaction does; `n` is a SurrealQL integer expression.
fn claim_dirty_bump(n: &str) -> String {
    format!("UPSERT type::record('vector_meta', 'claim') SET dirty = (dirty ?? 0) + {n};")
}

fn slot_sql(w: &ClaimWrite<'_>) -> String {
    let cid = text(&claim_key(w.subject, w.predicate, w.valid_from_us));
    let (s, p, sp) = (text(w.subject), text(w.predicate), text(w.source_path));
    let era = if w.anchor.is_some() {
        "'anchored'"
    } else {
        "'unanchored'"
    };
    let guards = guards_let([(w.subject, w.predicate)]);
    let slots = format!("LET $slots = [[{s},{p}]];");
    let filters = slot_filters([(w.subject, w.predicate)]);
    let seal = if w.kind == "fact" {
        format!(
            "LET $mx = (SELECT VALUE valid_from_us FROM claim_row WHERE subject = {s} AND predicate = {p} AND !(source_path INSIDE $retired) ORDER BY valid_from_us DESC LIMIT 1)[0];
             IF $mx != NONE {{
                 LET $latest_owner = array::len(SELECT VALUE cid FROM claim_row WHERE subject = {s} AND predicate = {p} AND valid_from_us = $mx AND source_path INSIDE $owners) > 0;
                 LET $older = SELECT VALUE id FROM claim_row WHERE subject = {s} AND predicate = {p} AND valid_from_us < $mx AND superseded_us != $mx AND (!(source_path INSIDE $owners) OR $latest_owner);
                 UPDATE $older SET superseded_us = $mx, via = 'surreal';
                 UPDATE claim_row SET superseded_us = NONE, via = 'surreal' WHERE subject = {s} AND predicate = {p} AND superseded_us != NONE AND valid_from_us = $mx;
             }};"
        )
    } else {
        format!(
            "LET $mx = (SELECT VALUE valid_from_us FROM claim_row WHERE subject = {s} AND predicate = {p} AND source_path = {sp} ORDER BY valid_from_us DESC LIMIT 1)[0];
             UPDATE claim_row SET superseded_us = $mx, via = 'surreal' WHERE subject = {s} AND predicate = {p} AND source_path = {sp} AND valid_from_us < $mx AND superseded_us != $mx;
             IF !({sp} INSIDE $retired) {{
                 UPDATE claim_row SET superseded_us = NONE, via = 'surreal' WHERE subject = {s} AND predicate = {p} AND source_path = {sp} AND superseded_us != NONE AND valid_from_us = $mx;
             }};"
        )
    };
    format!(
        "{guards}
         LET $force = {cid};
         {BUMP_GUARDS}
         {slots}
         LET $d = (SELECT origin, project FROM type::record('document', {sp}))[0];
         UPSERT type::record('claim_row', {cid}) SET cid = {cid}, subject = {s}, predicate = {p},
             value = {value}, source_path = {sp}, valid_from_us = {vf}, kind = {kind},
             confidence = {conf}, anchor = {anchor}, anchor_hash = {ah}, anchor_symbol = {asym},
             era = {era}, origin = $d.origin, project = $d.project, via = 'surreal',
             embedding = {emb};
         {retired}
         {seal}
         DELETE (SELECT VALUE type::record('claim', cid) FROM claim_row WHERE subject = {s} AND predicate = {p} AND superseded_us != NONE);
         {open}
         {bump}",
        retired = retired_lets(&filters),
        open = open_rows_to_claim(&filters),
        bump = claim_dirty_bump("1"),
        value = text(w.value),
        vf = w.valid_from_us,
        kind = text(w.kind),
        conf = text(w.confidence),
        anchor = opt(w.anchor),
        ah = opt(w.anchor_hash),
        asym = opt(w.anchor_symbol),
        emb = floats(w.embedding),
    )
}

/// One canon slot as the spellings of it that exist in `claim_row`: the canon-spelled ones
/// (subject and predicate equal their own canon) and every other spelling. pg's unseal ranks a
/// canon-spelled row above any other whatever its `valid_from` (`is_canon_sql`).
#[derive(Debug, Default, PartialEq, Eq)]
struct SlotGroup {
    canon: Vec<(String, String)>,
    other: Vec<(String, String)>,
}

/// The canon slots `touched` names, each with every spelling `every` holds for it. `canon` is
/// `guard_key`'s, so a slot's group is the group its guard covers.
fn slot_groups(touched: &[(String, String)], every: &[(String, String)]) -> Vec<SlotGroup> {
    let keys: std::collections::BTreeSet<String> =
        touched.iter().map(|(s, p)| guard_key(s, p)).collect();
    let mut groups: std::collections::BTreeMap<String, SlotGroup> = keys
        .into_iter()
        .map(|k| (k, SlotGroup::default()))
        .collect();
    for (s, p) in every {
        if let Some(g) = groups.get_mut(&guard_key(s, p)) {
            if *s == canon(s) && *p == canon(p) {
                g.canon.push((s.clone(), p.clone()));
            } else {
                g.other.push((s.clone(), p.clone()));
            }
        }
    }
    groups.into_values().collect()
}

/// `[{c: [[s, p], ..], o: [[s, p], ..]}, ..]` as a SurrealQL literal.
fn groups_literal(groups: &[SlotGroup]) -> String {
    let each: Vec<String> = groups
        .iter()
        .map(|g| {
            format!(
                "{{c: {}, o: {}}}",
                pairs_literal(&g.canon),
                pairs_literal(&g.other)
            )
        })
        .collect();
    format!("[{}]", each.join(","))
}

/// Everything `note_sql` plans from rows read before the transaction.
struct NotePlan {
    /// `(subject, predicate)` of every row of `older`.
    planned: Vec<(String, String)>,
    /// The same for `older`'s fact rows.
    facts: Vec<(String, String)>,
    /// Every distinct `(subject, predicate)` in `claim_row` that spells one of `facts`' slots
    /// (`spellings_read`): the spellings the unseal's groups are made of, and no others.
    spelled: Vec<(String, String)>,
}

/// `canon` (`crate::ingest`) as SurrealQL over the expression `e`: lowercase, every run of
/// whitespace, `_` and `-` one `-`, none at either end. `no_canon_drift_between_rust_and_sql`
/// holds the two together.
fn canon_sql(e: &str) -> String {
    format!(
        r"string::replace(string::replace(string::lowercase({e}), /^[\s_-]+|[\s_-]+$/, ''), /[\s_-]+/, '-')"
    )
}

/// The guard keys (`guard_key`) of these slots, each once.
fn slot_keys(pairs: &[(String, String)]) -> Vec<String> {
    let keys: std::collections::BTreeSet<String> =
        pairs.iter().map(|(s, p)| guard_key(s, p)).collect();
    keys.into_iter().collect()
}

/// An array of `{subject, predicate}`: every distinct pair in `claim_row` whose guard key is one
/// of `keys`. The slot's spellings are found by their canon, which is not an index, so this reads
/// the table once; what it hands back (and what a request has to carry) is only the spellings of
/// those slots, not every pair of the table.
fn spellings_read(keys: &[String]) -> String {
    let key = format!(
        "string::concat({}, {}, {})",
        canon_sql("$r.subject"),
        text(&KEY_SEP.to_string()),
        canon_sql("$r.predicate")
    );
    format!(
        "array::filter((SELECT subject, predicate FROM claim_row GROUP BY subject, predicate), |$r| {key} INSIDE {})",
        texts(keys)
    )
}

/// `plan.planned` is the `(subject, predicate)` pairs of `older`'s rows as read before the
/// transaction; the guards are made from them, and the transaction throws if the rows hold other
/// pairs now (or if `claim_row` holds a different set of spellings than `plan.spelled` in the slots of `plan.facts`, which is
/// what the unseal's groups were made from: a swapped spelling keeps the count and not the set).
fn note_sql(newer: &str, older: &str, plan: &NotePlan) -> String {
    let (n, o) = (text(newer), text(older));
    let guards = guards_let(plan.planned.iter().map(|(s, p)| (s.as_str(), p.as_str())));
    let groups = slot_groups(&plan.facts, &plan.spelled);
    let members: Vec<(String, String)> = groups
        .iter()
        .flat_map(|g| g.canon.iter().chain(g.other.iter()).cloned())
        .chain(plan.planned.iter().cloned())
        .collect();
    let (planned, facts, members_lit, groups_lit) = (
        pairs_literal(&plan.planned),
        pairs_literal(&plan.facts),
        pairs_literal(&members),
        groups_literal(&groups),
    );
    // No fact slot, no group, nothing the spellings could change: the table is not read.
    let spelled_check = if plan.facts.is_empty() {
        String::new()
    } else {
        format!(
            "LET $seen = {seen};
         LET $spelled = array::map({read}, |$r| [$r.subject, $r.predicate]);
         IF array::len(array::complement($spelled, $seen)) > 0 OR array::len(array::complement($seen, $spelled)) > 0 {{ THROW {stale}; }};",
            seen = pairs_literal(
                &groups
                    .iter()
                    .flat_map(|g| g.canon.iter().chain(g.other.iter()).cloned())
                    .collect::<Vec<_>>()
            ),
            read = spellings_read(&slot_keys(&plan.facts)),
            stale = text(SPLIT_STALE),
        )
    };
    format!(
        "{guards}
         LET $planned = {planned};
         LET $slots = array::distinct(SELECT VALUE [subject, predicate] FROM claim_row WHERE source_path = {o});
         {SLOTS_UNCHANGED}
         {BUMP_GUARDS}
         LET $fslots = array::distinct(SELECT VALUE [subject, predicate] FROM claim_row WHERE source_path = {o} AND kind = 'fact');
         IF array::len(array::complement($fslots, {facts})) > 0 OR array::len(array::complement({facts}, $fslots)) > 0 {{ THROW {stale}; }};
         {spelled_check}
         LET $slots = {members_lit};
         LET $groups = {groups_lit};
         {retired}
         LET $newest = (SELECT VALUE valid_from_us FROM claim_row WHERE source_path = {n} ORDER BY valid_from_us DESC LIMIT 1)[0];
         LET $stamp = $newest ?? time::micros(time::now());
         LET $sealed = SELECT VALUE cid FROM claim_row WHERE source_path = {o} AND superseded_us = NONE AND {o} INSIDE $retired;
         UPDATE array::map($sealed, |$c| type::record('claim_row', $c)) SET superseded_us = $stamp, via = 'surreal';
         DELETE array::map($sealed, |$c| type::record('claim', $c));
         {unseal}
         LET $force = NONE;
         {open}
         {bump}
         RETURN array::len($sealed);",
        retired = retired_lets(&slot_filters(members.iter().map(|(s, p)| (s.as_str(), p.as_str())))),
        unseal = unseal_groups(&groups),
        open = open_rows_to_claim(&slot_filters(members.iter().map(|(s, p)| (s.as_str(), p.as_str())))),
        bump = claim_dirty_bump("array::len($sealed)"),
        stale = text(SPLIT_STALE),
    )
}

/// What `note_sql` does for each slot group, one block per group so each block's slots are
/// literals and read off the `claim_row_slot` index (a loop over `$groups` had to test them with
/// `INSIDE`, a table scan).
fn unseal_groups(groups: &[SlotGroup]) -> String {
    let side = |pairs: &[(String, String)]| {
        slot_filters(pairs.iter().map(|(s, p)| (s.as_str(), p.as_str())))
    };
    groups
        .iter()
        .enumerate()
        .map(|(i, g)| {
            let (c, o) = (side(&g.canon), side(&g.other));
            // The newest `valid_from_us` of each side: the newest of each condition's newest.
            let newest = |fs: &[String]| {
                union_of(fs, |f| format!("SELECT VALUE valid_from_us FROM claim_row WHERE ({f}) AND !(source_path INSIDE $retired) ORDER BY valid_from_us DESC LIMIT 1"))
            };
            let unseal = |fs: &[String], lv: &str| {
                union_of(fs, |f| format!("SELECT VALUE id FROM claim_row WHERE ({f}) AND kind = 'fact' AND superseded_us != NONE AND valid_from_us = array::max({lv})"))
            };
            let (lc, lo) = (newest(&c), newest(&o));
            let (uc, uo) = (unseal(&c, &format!("$lc{i}")), unseal(&o, &format!("$lo{i}")));
            format!(
                "LET $lc{i} = {lc};
                 LET $lo{i} = {lo};
                 IF array::len($lc{i}) > 0 {{
                     LET $uc{i} = {uc};
                     UPDATE $uc{i} SET superseded_us = NONE, via = 'surreal';
                 }} ELSE IF array::len($lo{i}) > 0 {{
                     LET $uo{i} = {uo};
                     UPDATE $uo{i} SET superseded_us = NONE, via = 'surreal';
                 }};"
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `Store::seal_restated_slots` on Surreal: close the rows of `older` in the slots `newer`
/// re-states, stamped with `newer`'s latest `valid_from`. The slots (and so the guards) are the
/// ones `planned` names, read before the transaction and checked again inside it. Nothing is
/// handed on to a next-latest row, and the owner rule is `RETIRED_LETS`.
fn restated_sql(newer: &str, older: &str, planned: &[(String, String)]) -> String {
    let (n, o) = (text(newer), text(older));
    let guards = guards_let(planned.iter().map(|(s, p)| (s.as_str(), p.as_str())));
    format!(
        "{guards}
         LET $planned = {planned};
         LET $slots = array::distinct(SELECT VALUE [subject, predicate] FROM claim_row WHERE source_path = {n});
         {SLOTS_UNCHANGED}
         {BUMP_GUARDS}
         {retired}
         LET $newest = (SELECT VALUE valid_from_us FROM claim_row WHERE source_path = {n} ORDER BY valid_from_us DESC LIMIT 1)[0];
         LET $stamp = $newest ?? time::micros(time::now());
         LET $sealed = SELECT VALUE cid FROM claim_row WHERE source_path = {o} AND superseded_us = NONE AND {o} INSIDE $retired AND [subject, predicate] INSIDE $slots;
         UPDATE array::map($sealed, |$c| type::record('claim_row', $c)) SET superseded_us = $stamp, via = 'surreal';
         DELETE array::map($sealed, |$c| type::record('claim', $c));
         {bump}
         RETURN array::len($sealed);",
        retired = retired_lets(&slot_filters(planned.iter().map(|(s, p)| (s.as_str(), p.as_str())))),
        planned = pairs_literal(planned),
        bump = claim_dirty_bump("array::len($sealed)"),
    )
}

/// The `claim_row` and `claim` rows of one note leave with its `document` (`delete_sql`).
pub(super) fn delete_claims_sql(path: &str) -> String {
    let p = text(path);
    format!(
        "LET $claims_gone = (SELECT VALUE cid FROM claim WHERE source_path = {p});
         DELETE claim_row WHERE source_path = {p};
         DELETE claim WHERE source_path = {p};
         {bump}",
        bump = claim_dirty_bump("array::len($claims_gone)")
    )
}

fn split_sql(
    representative: &str,
    variants: &[String],
    notes: &[String],
    expected: &[String],
    planned: &[(String, String)],
    standing: SplitStanding,
) -> String {
    let key = text(&group_key(representative));
    let representative = text(representative);
    let guards = guards_let(planned.iter().map(|(s, p)| (s.as_str(), p.as_str())));
    let planned = pairs_literal(planned);
    let owner = match standing {
        SplitStanding::Owner => "LET $owner = [];".to_owned(),
        SplitStanding::NotOwner => format!(
            "LET $owner = array::sort(SELECT VALUE source_path FROM document WHERE author = 'owner' AND source_path INSIDE {});",
            texts(notes)
        ),
    };
    let v = texts(variants);
    format!(
        "{guards}
         LET $planned = {planned};
         LET $now = SELECT VALUE cid FROM claim_row WHERE subject INSIDE {v} AND superseded_us = NONE;
         LET $want = {want};
         IF array::len(array::complement($now, $want)) > 0 OR array::len(array::complement($want, $now)) > 0 {{ THROW {stale}; }};
         LET $slots = array::distinct(SELECT VALUE [subject, predicate] FROM claim_row WHERE subject INSIDE {v});
         {SLOTS_UNCHANGED}
         {BUMP_GUARDS}
         {owner}
         IF array::len($owner) = 0 {{ UPSERT type::record('subject_alias', {key}) SET group_key = {key}, representative = {representative}; }};
         LET $touched = array::complement({notes}, $owner);
         LET $gone = SELECT VALUE cid FROM claim_row WHERE subject INSIDE {v} AND source_path INSIDE $touched AND superseded_us = NONE;
         FOR $c IN $gone {{ UPSERT type::record('claim_gone', $c) SET cid = $c, via = 'surreal'; }};
         DELETE claim_row WHERE cid INSIDE $gone;
         DELETE claim WHERE cid INSIDE $gone;
         {bump}
         LET $blanked = UPDATE document SET sha = '', via = 'surreal' WHERE source_path INSIDE $touched RETURN source_path;
         RETURN {{deleted: array::len($gone), reread: array::len($blanked), owner_held: $owner}};",
        want = texts(expected),
        bump = claim_dirty_bump("array::len($gone)"),
        stale = text(SPLIT_STALE),
        notes = texts(notes),
    )
}

fn is_retryable(message: &str) -> bool {
    message.contains("conflict")
        || message.contains("can be retried")
        || message.contains(SPLIT_STALE)
        || message.contains(TABLES_STALE)
}

fn backoff(attempt: u32) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    Duration::from_millis(u64::from(attempt) * (3 + nanos % 7))
}

#[derive(Deserialize)]
struct KindRow {
    subject: String,
    predicate: String,
    kind: String,
}

#[derive(Deserialize)]
struct AliasRow {
    group_key: String,
    representative: String,
}

#[derive(Deserialize)]
struct PairRow {
    subject: String,
    predicate: String,
}

#[derive(Deserialize)]
struct SweepRow {
    subject: String,
    predicate: String,
    source_path: String,
    superseded_us: Option<i64>,
    valid_from_us: i64,
    kind: String,
    unmirrored: bool,
}

#[derive(Deserialize)]
struct AuthorRow {
    source_path: String,
    author: Option<String>,
}

/// The edges `seal_note` would write something for: `older` holds an open row, or a row of a slot
/// it reaches is missing from the vector table, or one of its fact slots is out of line
/// (`out_of_line`). A seal only ever narrows this set, so it is planned once for all edges.
fn edges_with_seal_work<'a>(
    edges: &'a [(String, String)],
    rows: &[SweepRow],
    authors: &[AuthorRow],
) -> Vec<(&'a str, &'a str)> {
    let owner_of: HashMap<&str, bool> = authors
        .iter()
        .map(|a| (a.source_path.as_str(), a.author.as_deref() == Some("owner")))
        .collect();
    let retired: HashSet<&str> = edges
        .iter()
        .filter(|(newer, older)| {
            owner_of.get(newer.as_str()).is_some_and(|newer_owner| {
                *newer_owner || !owner_of.get(older.as_str()).copied().unwrap_or(false)
            })
        })
        .map(|(_, older)| older.as_str())
        .collect();
    let mut of_note: HashMap<&str, Vec<&SweepRow>> = HashMap::new();
    let mut of_slot: HashMap<String, Vec<&SweepRow>> = HashMap::new();
    let mut unmirrored_pairs: HashSet<(&str, &str)> = HashSet::new();
    for row in rows {
        of_note.entry(&row.source_path).or_default().push(row);
        of_slot
            .entry(guard_key(&row.subject, &row.predicate))
            .or_default()
            .push(row);
        if row.unmirrored {
            unmirrored_pairs.insert((&row.subject, &row.predicate));
        }
    }
    let slot_has_work: HashMap<&str, bool> = of_slot
        .iter()
        .map(|(key, slot)| {
            (
                key.as_str(),
                slot.iter().any(|r| r.unmirrored) || out_of_line(slot, &retired),
            )
        })
        .collect();
    edges
        .iter()
        .filter(|(_, older)| {
            of_note.get(older.as_str()).is_some_and(|held| {
                held.iter().any(|r| {
                    r.superseded_us.is_none()
                        || unmirrored_pairs.contains(&(r.subject.as_str(), r.predicate.as_str()))
                        || (r.kind == "fact"
                            && slot_has_work
                                .get(guard_key(&r.subject, &r.predicate).as_str())
                                .copied()
                                .unwrap_or(false))
                })
            })
        })
        .map(|(newer, older)| (newer.as_str(), older.as_str()))
        .collect()
}

/// Whether `unseal_groups` would reopen a row of this canon slot: a sealed fact row at the latest
/// `valid_from` of the rows no edge retired, the canon-spelled ones ranking first.
fn out_of_line(slot: &[&SweepRow], retired: &HashSet<&str>) -> bool {
    let spelled =
        |r: &SweepRow| r.subject == canon(&r.subject) && r.predicate == canon(&r.predicate);
    let latest = |canon_spelled: bool| {
        slot.iter()
            .filter(|r| spelled(r) == canon_spelled && !retired.contains(r.source_path.as_str()))
            .map(|r| r.valid_from_us)
            .max()
    };
    let Some((side, at)) = latest(true)
        .map(|at| (true, at))
        .or_else(|| latest(false).map(|at| (false, at)))
    else {
        return false;
    };
    slot.iter().any(|r| {
        spelled(r) == side && r.kind == "fact" && r.superseded_us.is_some() && r.valid_from_us == at
    })
}

impl SurrealClient {
    /// `claim_row.via` marks a row a Surreal write made or moved (`'surreal'`); `claim_row_diff`
    /// (the Z4 compare against pg) skips marked rows. Since C0b1 bundle 3 no pass copies pg's
    /// rows over Surreal's, so the mark no longer protects a row from anything.
    /// A table laid down by `fill_from` has the field; one made before it gets it here, once per
    /// client (a DDL statement inside a racing transaction would itself conflict).
    pub(super) async fn ensure_via_field(&self) -> Result<()> {
        self.claim_via
            .get_or_try_init(|| async {
                self.run(
                    "DEFINE FIELD IF NOT EXISTS via ON claim_row TYPE option<string>;
                     DEFINE FIELD IF NOT EXISTS embedding ON claim_row TYPE option<array<float>>;
                     DEFINE FIELD IF NOT EXISTS via ON document TYPE option<string>;
                     DEFINE FIELD IF NOT EXISTS ingested_us ON document TYPE option<int>;
                     DEFINE TABLE IF NOT EXISTS claim_gone SCHEMALESS;
                     DEFINE TABLE IF NOT EXISTS subject_alias SCHEMALESS;",
                )
                .await
                .map(drop)
            })
            .await?;
        Ok(())
    }

    /// The server's plan for every read a claim write makes over these slots (the reads of
    /// `slot_sql`, `note_sql` and `restated_sql` that once scanned `claim_row`), each as the
    /// statement text and the plan as JSON. A test reads them for a table scan.
    ///
    /// # Errors
    /// A statement failed.
    pub async fn explain_slot_reads(
        &self,
        slots: &[(String, String)],
    ) -> Result<Vec<(String, String)>> {
        let filters = slot_filters(slots.iter().map(|(s, p)| (s.as_str(), p.as_str())));
        let mut done = String::from("LET $force = NONE;\n");
        let mut plans = Vec::new();
        let explain = |lets: &str, select: String| {
            let sql = format!("{lets}{select} EXPLAIN;");
            (sql, select)
        };
        for part in retired_parts(&filters) {
            for select in part.selects() {
                let (sql, select) = explain(&done, select.clone());
                let answers = self.run(&sql).await?;
                plans.push((
                    select,
                    answers.last().map_or_else(String::new, Value::to_string),
                ));
            }
            done.push_str(&part.statement());
            done.push('\n');
        }
        let mut tail: Vec<String> = filters.iter().map(|f| open_rows_select(f)).collect();
        for (s, p) in slots {
            tail.push(format!(
                "SELECT VALUE type::record('claim', cid) FROM claim_row WHERE subject = {} AND predicate = {} AND superseded_us != NONE",
                text(s),
                text(p)
            ));
        }
        for select in tail {
            let (sql, select) = explain(&done, select);
            let answers = self.run(&sql).await?;
            plans.push((
                select,
                answers.last().map_or_else(String::new, Value::to_string),
            ));
        }
        Ok(plans)
    }

    /// A client whose transactions are resent at most `n` times on a conflict (`TX_RETRIES` by
    /// default). 0 turns the retry off: the conflict goes up as the error it is.
    #[must_use]
    pub fn with_tx_retries(mut self, n: u32) -> Self {
        self.tx_retries = n;
        self
    }

    /// Tests only: stop the next transaction request, from whichever clone sends it, before it is
    /// sent. Its caller has read what it read by then; the test does its own writes and then
    /// releases it (`go`), so that the two overlap without a clock deciding.
    #[cfg(test)]
    pub(super) fn hold_next_tx(&self) -> std::sync::Arc<TxGate> {
        let gate = std::sync::Arc::new(TxGate::default());
        if let Ok(mut slot) = self.tx_stats.gate.lock() {
            *slot = Some(std::sync::Arc::clone(&gate));
        }
        gate
    }

    #[must_use]
    pub fn tx_count(&self, place: TxPlace) -> TxCount {
        let c = &self.tx_stats.cells[place.index()];
        TxCount {
            committed: c.committed.load(Ordering::Relaxed),
            conflicts: c.conflicts.load(Ordering::Relaxed),
            retries: c.retries.load(Ordering::Relaxed),
            exhausted: c.exhausted.load(Ordering::Relaxed),
        }
    }

    /// One `BEGIN; body COMMIT;` request. Every statement's answer comes back (BEGIN and COMMIT
    /// included); a conflict is `Attempt::Conflict`, any other failed statement an error.
    pub(super) async fn tx_once(&self, body: &str) -> Result<Attempt<Vec<Value>>> {
        #[cfg(test)]
        {
            let gate = self.tx_stats.gate.lock().ok().and_then(|mut g| g.take());
            if let Some(gate) = gate {
                gate.reached.notify_one();
                gate.go.notified().await;
            }
        }
        let sql = format!("BEGIN; {body} COMMIT;");
        let request = json!({"id": 1, "method": "query", "params": [sql]});
        let (status, answer) = self.send_authed(&request).await?;
        let reply: RpcReply = serde_json::from_str(&answer)
            .with_context(|| format!("surreal reply (http {status}) is not an rpc reply"))?;
        match (reply.error, reply.result) {
            (Some(e), _) => Err(rejection("surreal: ", &e.message)),
            (None, Some(statements)) => {
                let failed: Vec<String> = statements
                    .iter()
                    .filter(|s| s.status != "OK")
                    .filter(|s| {
                        // After the first failure the server answers every later statement with
                        // a sentence about the aborted transaction; only the first one says why.
                        let said = s.result.as_str().unwrap_or_default();
                        !said.contains("not executed due to a")
                            && !said.contains("Cannot COMMIT: the transaction was aborted")
                    })
                    .map(|s| {
                        s.result
                            .as_str()
                            .map_or_else(|| s.result.to_string(), str::to_owned)
                    })
                    .collect();
                if failed.is_empty() {
                    Ok(Attempt::Done(
                        statements.into_iter().map(|s| s.result).collect(),
                    ))
                } else if failed.iter().any(|m| is_retryable(m)) {
                    Ok(Attempt::Conflict(failed.join(" | ")))
                } else {
                    Err(anyhow!(
                        "surreal transaction failed: {}",
                        failed.join(" | ")
                    ))
                }
            }
            (None, None) => bail!("surreal reply (http {status}) has neither result nor error"),
        }
    }

    /// Run `attempt` until it commits; a conflict is counted and sent again whole, up to
    /// `tx_retries` times, then returned as an error naming the count.
    pub(super) async fn retrying<T, F, Fut>(&self, place: TxPlace, attempt: F) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<Attempt<T>>>,
    {
        let cell = &self.tx_stats.cells[place.index()];
        let mut resent = 0_u32;
        loop {
            match attempt().await? {
                Attempt::Done(v) => {
                    cell.committed.fetch_add(1, Ordering::Relaxed);
                    return Ok(v);
                }
                Attempt::Conflict(message) => {
                    cell.conflicts.fetch_add(1, Ordering::Relaxed);
                    if resent >= self.tx_retries {
                        cell.exhausted.fetch_add(1, Ordering::Relaxed);
                        bail!(
                            "surreal {} transaction still in conflict after {resent} resends: {message}",
                            place.name()
                        );
                    }
                    resent += 1;
                    cell.retries.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(backoff(resent)).await;
                }
            }
        }
    }

    /// Write one claim row and seal around it, as `upsert_claim_with_anchor_on` does in pg: the
    /// insert, then the seal of what the new row replaced and the unseal of the slot's latest.
    ///
    /// # Errors
    /// A statement failed, or the slot stayed in conflict for more than `tx_retries` resends.
    pub async fn claim_slot_upsert(&self, w: &ClaimWrite<'_>) -> Result<()> {
        self.ensure_via_field().await?;
        let sql = slot_sql(w);
        self.retrying(TxPlace::Slot, || async {
            Ok(match self.tx_once(&sql).await? {
                Attempt::Done(_) => Attempt::Done(()),
                Attempt::Conflict(m) => Attempt::Conflict(m),
            })
        })
        .await
    }

    /// `seal_note` over every `(newer, older)` of `edges` it can change anything for
    /// (`edges_with_seal_work`, planned from one read before the first seal). Returns the claims
    /// sealed.
    ///
    /// # Errors
    /// A read failed, or one edge's seal did; the seals before it stay.
    pub async fn seal_edges(&self, edges: &[(String, String)]) -> Result<usize> {
        if edges.is_empty() {
            return Ok(0);
        }
        self.ensure_via_field().await?;
        let query = "SELECT subject, predicate, source_path, superseded_us, valid_from_us, kind, \
                     (superseded_us = NONE AND embedding != NONE AND origin != NONE AND project != NONE \
                      AND !record::exists(type::record('claim', cid))) AS unmirrored FROM claim_row;";
        let rows: Vec<SweepRow> =
            super::first_statement(query, self.rows::<SweepRow>(query).await?)?;
        let query = "SELECT source_path, author FROM document;";
        let authors: Vec<AuthorRow> =
            super::first_statement(query, self.rows::<AuthorRow>(query).await?)?;
        let due = edges_with_seal_work(edges, &rows, &authors);
        eprintln!(
            "seal sweep: {} of {} supersedes edges have work",
            due.len(),
            edges.len()
        );
        let mut total = 0_usize;
        for (newer, older) in due {
            total += self.seal_note(newer, older).await?;
        }
        Ok(total)
    }

    /// Seal every current claim of `older` under the note `newer` that replaced it, and hand each
    /// fact slot `older` held to its latest live row (`seal_superseded_claims` in pg). Returns the
    /// claims sealed.
    ///
    /// # Errors
    /// A statement failed, or a slot stayed in conflict for more than `tx_retries` resends.
    pub async fn seal_note(&self, newer: &str, older: &str) -> Result<usize> {
        self.ensure_via_field().await?;
        self.retrying(TxPlace::Note, || async {
            let query = format!(
                "SELECT subject, predicate, kind FROM claim_row WHERE source_path = {};",
                text(older)
            );
            let held: Vec<KindRow> =
                super::first_statement(&query, self.rows::<KindRow>(&query).await?)?;
            let planned: Vec<(String, String)> = held
                .iter()
                .map(|r| (r.subject.clone(), r.predicate.clone()))
                .collect();
            let facts: Vec<(String, String)> = held
                .into_iter()
                .filter(|r| r.kind == "fact")
                .map(|r| (r.subject, r.predicate))
                .collect();
            let spelled: Vec<(String, String)> = if facts.is_empty() {
                Vec::new()
            } else {
                let query = format!("{};", spellings_read(&slot_keys(&facts)));
                let rows: Vec<PairRow> =
                    super::first_statement(&query, self.rows::<PairRow>(&query).await?)?;
                rows.into_iter().map(|r| (r.subject, r.predicate)).collect()
            };
            let sql = note_sql(
                newer,
                older,
                &NotePlan {
                    planned,
                    facts,
                    spelled,
                },
            );
            Ok(match self.tx_once(&sql).await? {
                Attempt::Done(answers) => {
                    let n = answers
                        .iter()
                        .rev()
                        .nth(1)
                        .and_then(Value::as_u64)
                        .context("seal answered no count")?;
                    Attempt::Done(usize::try_from(n)?)
                }
                Attempt::Conflict(m) => Attempt::Conflict(m),
            })
        })
        .await
    }

    /// `POST /repairs/split-subjects` on Surreal: delete the live claim rows of one group's other
    /// spellings and blank the affected notes' sha, in one transaction. `None` means `subject`
    /// names no live group. The group is read first and checked again inside the transaction: a
    /// row that moved in between throws, and the whole read-plan-write is done again.
    ///
    /// # Errors
    /// A statement failed, or the group stayed in conflict for more than `tx_retries` resends.
    pub async fn merge_split_subject(
        &self,
        subject: &str,
        standing: SplitStanding,
    ) -> Result<Option<Merged>> {
        self.ensure_via_field().await?;
        self.retrying(TxPlace::Split, || self.split_attempt(subject, standing))
            .await
    }

    async fn split_attempt(
        &self,
        subject: &str,
        standing: SplitStanding,
    ) -> Result<Attempt<Option<Merged>>> {
        let query = "SELECT subject, predicate, source_path, valid_from_us FROM claim_row \
                     WHERE superseded_us = NONE;";
        let live: Vec<LiveRow> = super::first_statement(query, self.rows::<LiveRow>(query).await?)?;
        let pairs: Vec<(String, String)> = live
            .iter()
            .map(|r| (r.subject.clone(), r.source_path.clone()))
            .collect();
        match find_group(&pairs, subject) {
            None => Ok(Attempt::Done(None)),
            Some(Found {
                representative,
                variants,
                notes,
            }) => {
                let expected: Vec<String> = live
                    .iter()
                    .filter(|r| variants.contains(&r.subject))
                    .map(|r| claim_key(&r.subject, &r.predicate, r.valid_from_us))
                    .collect();
                let query = format!(
                    "SELECT subject, predicate FROM claim_row WHERE subject INSIDE {};",
                    texts(&variants)
                );
                let planned: Vec<PairRow> =
                    super::first_statement(&query, self.rows::<PairRow>(&query).await?)?;
                let planned: Vec<(String, String)> = planned
                    .into_iter()
                    .map(|r| (r.subject, r.predicate))
                    .collect();
                let sql = split_sql(
                    &representative,
                    &variants,
                    &notes,
                    &expected,
                    &planned,
                    standing,
                );
                Ok(match self.tx_once(&sql).await? {
                    Attempt::Done(answers) => {
                        let answer: SplitAnswer = serde_json::from_value(
                            answers
                                .into_iter()
                                .rev()
                                .nth(1)
                                .context("split answered nothing")?,
                        )
                        .context("split answer")?;
                        Attempt::Done(Some(Merged {
                            subject: subject.to_owned(),
                            deleted_rows: answer.deleted,
                            reread_notes: answer.reread,
                            owner_held: answer.owner_held,
                        }))
                    }
                    Attempt::Conflict(m) => Attempt::Conflict(m),
                })
            }
        }
    }

    /// `DocLookup::subject_aliases`: the spelling each of the group `keys` was merged into
    /// (`subject_alias`, written by `split_sql`); a key with no merge behind it is absent.
    ///
    /// # Errors
    /// The read failed.
    pub async fn subject_aliases(&self, keys: &[String]) -> Result<crate::ingest::SubjectAliases> {
        self.ensure_via_field().await?;
        let query = format!(
            "SELECT group_key, representative FROM subject_alias WHERE group_key INSIDE {};",
            texts(keys)
        );
        let rows: Vec<AliasRow> =
            super::first_statement(&query, self.rows::<AliasRow>(&query).await?)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.group_key, r.representative))
            .collect())
    }

    /// `Store::claim_is_unchanged_on`: does the note's own latest row of this slot already say
    /// exactly this? Read on `claim_row`, sealed rows included, as pg reads `claim`.
    ///
    /// # Errors
    /// The read failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn claim_is_unchanged(
        &self,
        subject: &str,
        predicate: &str,
        value: &str,
        source_path: &str,
        kind: &str,
        confidence: &str,
        anchor: Option<&str>,
    ) -> Result<bool> {
        let query = format!(
            "SELECT * FROM claim_row \
             WHERE subject = {} AND predicate = {} AND source_path = {} \
             ORDER BY valid_from_us DESC LIMIT 1;",
            text(subject),
            text(predicate),
            text(source_path)
        );
        let latest: Vec<LatestClaim> =
            super::first_statement(&query, self.rows::<LatestClaim>(&query).await?)?;
        Ok(latest.first().is_some_and(|l| {
            l.value == value
                && l.kind == kind
                && l.confidence == confidence
                && l.anchor.as_deref() == anchor
        }))
    }

    /// `Store::mirror_claim_said_by_on`: the note's `said_by` on its own latest row of the slot,
    /// changed only when it differs. Inside the slot's guard, so it cannot meet a newer row of
    /// the same note being written.
    ///
    /// # Errors
    /// A statement failed, or the slot stayed in conflict for more than `tx_retries` resends.
    pub async fn claim_said_by(
        &self,
        subject: &str,
        predicate: &str,
        source_path: &str,
        said_by: Option<&str>,
    ) -> Result<()> {
        self.ensure_via_field().await?;
        let (s, p, sp, by) = (
            text(subject),
            text(predicate),
            text(source_path),
            opt(said_by),
        );
        let sql = format!(
            "{guards}
             {BUMP_GUARDS}
             LET $mx = (SELECT VALUE valid_from_us FROM claim_row WHERE subject = {s} AND predicate = {p} AND source_path = {sp} ORDER BY valid_from_us DESC LIMIT 1)[0];
             UPDATE claim_row SET said_by = {by}, via = 'surreal' WHERE subject = {s} AND predicate = {p} AND source_path = {sp} AND valid_from_us = $mx AND said_by != {by};",
            guards = guards_let([(subject, predicate)]),
        );
        self.write_retrying(TxPlace::Slot, &sql).await
    }

    /// `Store::repin_claim`: move the anchor of one live row (not stale) in `claim_row` and in
    /// the vector `claim` table.
    ///
    /// # Errors
    /// A statement failed, or the rows stayed in conflict for more than `tx_retries` resends.
    pub async fn repin_claim(
        &self,
        subject: &str,
        predicate: &str,
        valid_from: SystemTime,
        anchor: &str,
    ) -> Result<()> {
        self.ensure_via_field().await?;
        let cid = text(&claim_key(subject, predicate, epoch_micros(valid_from)?));
        let anchor = text(anchor);
        let sql = format!(
            "UPDATE type::record('claim_row', {cid}) SET anchor = {anchor}, via = 'surreal' WHERE stale_us = NONE;
             UPDATE type::record('claim', {cid}) SET anchor = {anchor} WHERE stale_us = NONE;"
        );
        self.write_retrying(TxPlace::Slot, &sql).await
    }

    /// `Store::pin_anchor_hash`: fill the hash and symbol of one open, live `claim_row` that has
    /// none. The vector `claim` table carries neither column (its DDL has `anchor` only), so
    /// there is nothing to mirror there, unlike `repin_claim`.
    ///
    /// # Errors
    /// A statement failed, or the rows stayed in conflict for more than `tx_retries` resends.
    pub async fn pin_anchor_hash(
        &self,
        subject: &str,
        predicate: &str,
        valid_from: SystemTime,
        anchor_hash: &str,
        anchor_symbol: &str,
    ) -> Result<u64> {
        self.ensure_via_field().await?;
        let cid = text(&claim_key(subject, predicate, epoch_micros(valid_from)?));
        let (hash, symbol) = (text(anchor_hash), text(anchor_symbol));
        let sql = format!(
            "UPDATE type::record('claim_row', {cid}) SET anchor_hash = {hash}, anchor_symbol = {symbol}, via = 'surreal' \
             WHERE stale_us = NONE AND superseded_us = NONE AND anchor_hash = NONE \
             RETURN cid;"
        );
        self.retrying(TxPlace::Slot, || async {
            Ok(match self.tx_once(&sql).await? {
                Attempt::Done(answers) => {
                    let updated = answers
                        .iter()
                        .rev()
                        .find_map(Value::as_array)
                        .context("pin answered no row list")?;
                    Attempt::Done(u64::try_from(updated.len())?)
                }
                Attempt::Conflict(m) => Attempt::Conflict(m),
            })
        })
        .await
    }

    /// `Store::mark_claim_stale`: stamp one live row stale, now, in `claim_row` and in the vector
    /// `claim` table (the embedding stays, so the HNSW index is untouched).
    ///
    /// # Errors
    /// A statement failed, or the rows stayed in conflict for more than `tx_retries` resends.
    pub async fn mark_claim_stale(
        &self,
        subject: &str,
        predicate: &str,
        valid_from: SystemTime,
        reason: &str,
    ) -> Result<()> {
        self.ensure_via_field().await?;
        let cid = text(&claim_key(subject, predicate, epoch_micros(valid_from)?));
        let reason = text(reason);
        let sql = format!(
            "LET $at = time::micros(time::now());
             UPDATE type::record('claim_row', {cid}) SET stale_us = $at, stale_reason = {reason}, via = 'surreal' WHERE stale_us = NONE;
             UPDATE type::record('claim', {cid}) SET stale_us = $at WHERE stale_us = NONE;"
        );
        self.write_retrying(TxPlace::Slot, &sql).await
    }

    /// `Store::seal_restated_slots`: close `older`'s rows in the slots `newer` re-states and hand
    /// nothing on. Returns the rows closed.
    ///
    /// # Errors
    /// A statement failed, or a slot stayed in conflict for more than `tx_retries` resends.
    pub async fn seal_restated(&self, newer: &str, older: &str) -> Result<usize> {
        self.ensure_via_field().await?;
        self.retrying(TxPlace::Note, || async {
            let query = format!(
                "SELECT subject, predicate FROM claim_row WHERE source_path = {};",
                text(newer)
            );
            let held: Vec<PairRow> =
                super::first_statement(&query, self.rows::<PairRow>(&query).await?)?;
            let planned: Vec<(String, String)> =
                held.into_iter().map(|r| (r.subject, r.predicate)).collect();
            let sql = restated_sql(newer, older, &planned);
            Ok(match self.tx_once(&sql).await? {
                Attempt::Done(answers) => {
                    let n = answers
                        .iter()
                        .rev()
                        .nth(1)
                        .and_then(Value::as_u64)
                        .context("restated seal answered no count")?;
                    Attempt::Done(usize::try_from(n)?)
                }
                Attempt::Conflict(m) => Attempt::Conflict(m),
            })
        })
        .await
    }

    /// `Store::note_retired_slots`: the slots of `older` that carry `newer`'s latest `valid_from`
    /// as their seal, in subject, predicate order. A `newer` with no row seals nothing, so the
    /// answer is empty.
    ///
    /// # Errors
    /// A read failed.
    pub async fn retired_slots(&self, newer: &str, older: &str) -> Result<Vec<(String, String)>> {
        let query = format!(
            "SELECT VALUE valid_from_us FROM claim_row WHERE source_path = {} \
             ORDER BY valid_from_us DESC LIMIT 1;",
            text(newer)
        );
        let newest: Vec<i64> = super::first_statement(&query, self.rows::<i64>(&query).await?)?;
        let Some(stamp) = newest.first() else {
            return Ok(Vec::new());
        };
        let query = format!(
            "SELECT subject, predicate FROM claim_row WHERE source_path = {} AND superseded_us = {stamp};",
            text(older)
        );
        let mut rows: Vec<PairRow> =
            super::first_statement(&query, self.rows::<PairRow>(&query).await?)?;
        rows.sort_by(|a, b| {
            en_us_order(&a.subject, &b.subject)
                .then_with(|| en_us_order(&a.predicate, &b.predicate))
        });
        Ok(rows.into_iter().map(|r| (r.subject, r.predicate)).collect())
    }

    /// `run`, sent again whole on a conflict: `RocksDB` refuses a lone writer too (`Resource
    /// busy`, a fill's table definitions). The statements before the refused one have committed,
    /// so `sql` must come out the same when it runs twice.
    pub(super) async fn run_retrying(&self, sql: &str) -> Result<()> {
        self.retrying(TxPlace::Doc, || async {
            match self.run(sql).await {
                Ok(_) => Ok(Attempt::Done(())),
                Err(e) if is_retryable(&e.to_string()) => Ok(Attempt::Conflict(e.to_string())),
                Err(e) => Err(e),
            }
        })
        .await
    }

    /// One write transaction made of `sql` alone, sent again on a conflict. Public for tests that
    /// write rows of their own: `RocksDB` can refuse even a lone writer, and `run` sends once.
    ///
    /// # Errors
    /// A statement failed, or the conflict lasted for more than `tx_retries` resends.
    pub async fn write_retrying(&self, place: TxPlace, sql: &str) -> Result<()> {
        self.retrying(place, || async {
            Ok(match self.tx_once(sql).await? {
                Attempt::Done(_) => Attempt::Done(()),
                Attempt::Conflict(m) => Attempt::Conflict(m),
            })
        })
        .await
    }
}

#[derive(Deserialize)]
struct LatestClaim {
    value: String,
    kind: String,
    confidence: String,
    anchor: Option<String>,
}

/// C-SUR-SAVE1: the statement forms that made one claim write 44 seconds on 166,802 `claim_row`
/// rows. v3.3.5 reads none of them off an index: a tuple `INSIDE`, and a `DELETE`/`UPDATE` whose
/// `WHERE` has an `OR` or an `INSIDE` (the older executor scans the table for those). The live
/// check is `tests/surreal_save_plans.rs`; this one needs no server and catches the text coming
/// back.
#[cfg(test)]
mod slow_forms {
    use super::*;

    fn slots() -> Vec<(String, String)> {
        vec![
            ("subject one".to_owned(), "pred".to_owned()),
            ("Subject-One".to_owned(), "pred".to_owned()),
        ]
    }

    fn write<'a>() -> ClaimWrite<'a> {
        ClaimWrite {
            subject: "s",
            predicate: "p",
            value: "v",
            source_path: "/w/a.md",
            valid_from_us: 1,
            embedding: &[0.5],
            kind: "fact",
            confidence: "high",
            anchor: None,
            anchor_hash: None,
            anchor_symbol: None,
        }
    }

    /// Every statement of `sql` that writes with a `WHERE` the older executor cannot answer from
    /// an index.
    fn slow_writes(sql: &str) -> Vec<String> {
        sql.split(';')
            .map(str::trim)
            .filter(|s| {
                s.starts_with("DELETE ") || s.starts_with("UPDATE ") || s.contains(" UPDATE ")
            })
            .filter(|s| s.contains(" WHERE "))
            .filter(|s| {
                let cond = s.split(" WHERE ").nth(1).unwrap_or_default();
                cond.contains(" OR ") || cond.contains("INSIDE")
            })
            // `source_path = <note>` is the claim_row_path index, with one `INSIDE` on a constant.
            .filter(|s| !s.contains("source_path = ") || !s.contains("INSIDE $retired"))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn no_claim_write_reads_a_tuple_inside() {
        let planned = slots();
        let plan = NotePlan {
            planned: planned.clone(),
            facts: planned.clone(),
            spelled: planned.clone(),
        };
        for (what, sql) in [
            ("slot", slot_sql(&write())),
            ("note", note_sql("/w/new.md", "/w/old.md", &plan)),
            ("restated", restated_sql("/w/new.md", "/w/old.md", &planned)),
        ] {
            assert!(
                !sql.contains("claim_row WHERE [subject, predicate] INSIDE"),
                "{what}: {sql}"
            );
            assert!(!sql.contains("] INSIDE $g."), "{what}: {sql}");
            assert!(!sql.contains("] INSIDE [["), "{what}: {sql}");
            assert!(
                slow_writes(&sql).is_empty(),
                "{what}: {:?}",
                slow_writes(&sql)
            );
        }
    }

    #[test]
    fn the_check_sees_the_old_forms() {
        let old = [
            "UPDATE claim_row SET superseded_us = 1 WHERE subject = 's' AND (!(source_path INSIDE $owners) OR $latest_owner)",
            "DELETE claim WHERE subject = 's' AND predicate = 'p' AND cid INSIDE (SELECT VALUE cid FROM claim_row)",
            "DELETE chunk WHERE source_path = 'x' AND !(cid INSIDE $keep)",
        ];
        for sql in old {
            assert_eq!(slow_writes(sql).len(), 1, "{sql}");
        }
    }

    #[test]
    fn a_slot_filter_names_each_slot_once_and_none_is_false() {
        assert_eq!(slot_filters(std::iter::empty()), ["false"]);
        let pairs = slots();
        let f = slot_filters(pairs.iter().map(|(s, p)| (s.as_str(), p.as_str())));
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].matches(" OR ").count(), 1, "{f:?}");
        let twice = slot_filters([("a", "b"), ("a", "b")]);
        assert_eq!(twice, ["(subject = \"a\" AND predicate = \"b\")"]);
    }

    /// The server stops an expression nested past its limit and an `OR` chain is as deep as it is
    /// long (118 slots failed), so no condition names more than `SLOTS_PER_READ` slots, whatever
    /// the note holds; the reads over all of them are a flat list.
    #[test]
    fn no_condition_is_longer_than_a_read_may_be_however_many_slots_there_are() {
        let many: Vec<(String, String)> = (0..1000)
            .map(|i| (format!("subject {i}"), "state".to_owned()))
            .collect();
        let pairs = many.iter().map(|(s, p)| (s.as_str(), p.as_str()));
        let filters = slot_filters(pairs);
        assert_eq!(filters.len(), 1000_usize.div_ceil(SLOTS_PER_READ));
        for f in &filters {
            assert!(f.matches(" OR ").count() < SLOTS_PER_READ, "{f}");
        }
        let sql = restated_sql("/n.md", "/o.md", &many);
        assert!(sql.contains("array::flatten(["), "{sql}");
        let longest = sql
            .split("SELECT")
            .map(|read| read.matches(" OR ").count())
            .max()
            .unwrap_or(0);
        assert!(longest < 2 * SLOTS_PER_READ, "a read chains {longest} ORs");
    }
}

/// The seal finds a slot's spellings on the server by `canon_sql` and groups them by `canon`; if
/// the two ever disagree on a string the seal's check would throw for ever or let a spelling by.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod canon_agrees {
    use super::*;

    #[tokio::test]
    #[ignore = "needs a throwaway surreal: BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
    async fn the_server_and_rust_name_the_same_slot_for_every_spelling() {
        let url = std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL");
        let name = format!("canon_{}", std::process::id());
        let config: crate::config::SurrealConfig = serde_json::from_value(
            serde_json::json!({"url": url, "namespace": name, "database": name}),
        )
        .expect("config");
        let client = SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).expect("set"))
            .expect("client");
        client.define_database().await.expect("database");
        client.run("DEFINE TABLE claim_row;").await.expect("table");
        let spellings = [
            "Foo Bar",
            "foo_bar",
            "FOO--BAR",
            "  foo\tbar ",
            "foo\u{a0}bar",
            "foo\u{3000}bar",
            "foo\u{2028}bar",
            "foo\u{85}bar",
            "foo\u{200b}bar",
            "ΟΔΟΣ",
            "οδος",
            "ΟΔΟΣ ΑΒ",
            "İstanbul",
            "i\u{307}stanbul",
            "STRASSE",
            "Straße",
            "_foo_",
            "-",
            "---",
            "_",
            "",
            "a.b",
            "a-b",
            "한글 주제",
            "한글_주제",
            "line\nbreak",
            "line break",
            "q\"uo'te\\ `b`",
        ];
        for s in spellings {
            let row = json!({"subject": s, "predicate": "state"});
            client
                .run(&format!("CREATE claim_row CONTENT {row};"))
                .await
                .expect("row");
        }
        for s in spellings {
            let keys = slot_keys(&[(s.to_owned(), "state".to_owned())]);
            let answer = client
                .run(&format!("{};", spellings_read(&keys)))
                .await
                .expect("read");
            let mut got: Vec<String> = answer[0]
                .as_array()
                .expect("rows")
                .iter()
                .map(|r| r["subject"].as_str().expect("subject").to_owned())
                .collect();
            got.sort();
            let mut want: Vec<String> = spellings
                .iter()
                .filter(|t| canon(t) == canon(s))
                .map(|t| (*t).to_owned())
                .collect();
            want.sort();
            assert_eq!(got, want, "slot of {s:?}");
        }
    }
}
