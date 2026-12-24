//! Ingest pipeline — source walk → frontmatter parse → chunking → embedding → upsert (idempotent, prune).
//!
//! Cross-reference: ENFORCEMENT.md §B (one-way flow) · design decision D2 (deterministic graph).
//!   - Excludes tool-output dump (noise) paths.
//!   - sha tracking re-embeds only changed files. Vanished files keep their rows during the
//!     migration (`prune_skipped` event).
//!   - **Graph is deterministic** (kernel A): semantic nodes/edges (tool·concept·claim) come from the
//!     note's frontmatter — agent-curated — NOT from an LLM extraction pass. drudge only embeds (bge-m3)
//!     and links. `ingest_steps` is the SSOT per-file pipeline shared by `run` (walk) and `remember` (one file).
use anyhow::{Context, Result};
use deadpool_postgres::Transaction;
use futures_util::stream::{self, StreamExt, TryStreamExt};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use walkdir::WalkDir;

use crate::config;
use crate::frontmatter::{self, FrontMatter};
use crate::llm::Llm;
use crate::store::{DocLookup, EdgeChange, Store};

/// Max embedding requests in flight per file. Caps load on a local single-GPU LLM server
/// (Ollama/LM Studio) — going wider stops helping once the server serializes internally, and
/// risks OOM/queueing. Small constant > env knob (Karpathy: simplest thing that works).
const EMBED_CONCURRENCY: usize = 8;
const NOISE_SUBSTR: [&str; 1] = ["tool-results"]; // exclude general noise (tool-output dumps)
const EXTS: [&str; 3] = ["md", "markdown", "txt"];
const PRUNE_SKIPPED_SAMPLE: usize = 20;

/// The moment a note's claims count from. A session note says when its conversation slice ended;
/// every other note has only the time its file was written.
enum ClaimTime {
    /// `secs`: epoch seconds, at most `frontmatter::MAX_SESSION_UNTIL_SECS` (parsed at the
    /// boundary). A note cannot describe a conversation that ends after the note was written, so
    /// a later `secs` is cut to `written`: a caller-supplied future time would otherwise pin the
    /// claim at the top of its slot.
    SliceEnd {
        secs: u64,
        written: SystemTime,
    },
    NoteWritten(SystemTime),
}

impl ClaimTime {
    /// A claim row's key is (subject, predicate, valid_from) and an equal key overwrites the other
    /// note's row. A slice end is whole seconds, so the microseconds come from the note's path:
    /// stable across re-ingests and arrival order, and still inside the slice-end second.
    fn valid_from(&self, path: &str) -> SystemTime {
        match self {
            Self::NoteWritten(written) => *written,
            Self::SliceEnd { secs, written } => {
                let digest = Sha256::digest(path.as_bytes());
                let mut head = [0_u8; 8];
                head.copy_from_slice(&digest[..8]);
                let micros = u64::from_be_bytes(head) % 1_000_000;
                let slice_end = SystemTime::UNIX_EPOCH
                    + Duration::from_secs(*secs)
                    + Duration::from_micros(micros);
                slice_end.min(*written)
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────
// Chunker trait + default character-based chunker
// ─────────────────────────────────────────────────────────────

/// Strategy for splitting a document body into embedding-sized pieces.
pub trait Chunker: Send + Sync + Default {
    fn chunk(&self, text: &str) -> Vec<String>;
}

/// Character-based chunking (with overlap). One chunk if short.
#[derive(Debug, Clone, Copy)]
pub struct DefaultChunker {
    size: usize,
    overlap: usize,
}

impl Default for DefaultChunker {
    /// Default chunker used by the pipeline. `DefaultChunker::new()` is the SSOT for the values.
    fn default() -> Self {
        Self::new()
    }
}

impl DefaultChunker {
    /// Create a chunker with the default size/overlap used by the project.
    #[must_use]
    pub fn new() -> Self {
        Self {
            size: 1500,
            overlap: 200,
        }
    }

    /// Create a chunker with custom size and overlap.
    #[must_use]
    pub fn with_size(size: usize, overlap: usize) -> Self {
        Self { size, overlap }
    }
}

impl Chunker for DefaultChunker {
    fn chunk(&self, text: &str) -> Vec<String> {
        // Defensive guard: a degenerate config (size == 0 or overlap >= size) would make step 0
        // and loop forever. Treat the whole text as one chunk rather than OOM.
        if self.size == 0 || self.overlap >= self.size {
            return vec![text.to_owned()];
        }
        let chars: Vec<char> = text.chars().collect();
        if chars.len() <= self.size {
            return vec![text.to_owned()];
        }
        let step = self.size - self.overlap;
        let mut out = Vec::new();
        let mut start = 0;
        while start < chars.len() {
            let end = (start + self.size).min(chars.len());
            out.push(chars[start..end].iter().collect());
            if end == chars.len() {
                break;
            }
            start += step;
        }
        out
    }
}

// ─────────────────────────────────────────────────────────────
// Embed trait — the embedding boundary behind the ingest pipeline
// ─────────────────────────────────────────────────────────────

/// The embedding boundary behind the ingest pipeline.
pub trait Embed: Send + Sync {
    fn embed(&self, text: &str) -> impl std::future::Future<Output = Result<Vec<f32>>> + Send;
}

impl Embed for Llm {
    async fn embed(&self, text: &str) -> Result<Vec<f32>> {
        Llm::embed(self, text).await
    }
}

// ─────────────────────────────────────────────────────────────
// GraphExtractor trait + default frontmatter extractor
// ─────────────────────────────────────────────────────────────

/// Strategy for extracting the semantic graph (tools/concepts/claims) from a parsed note.
/// Writes go through `tx`, the file's transaction — `store` only lends its dimension guard.
pub trait GraphExtractor: Send + Sync + Default {
    #[allow(clippy::too_many_arguments)]
    fn extract<'a, E: Embed>(
        &'a self,
        store: &'a Store,
        tx: &'a Transaction<'_>,
        llm: &'a E,
        cfg: &'a config::BoringConfig,
        front: &'a FrontMatter,
        body: &'a str,
        stats: &'a mut Stats,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'a;
}

/// Deterministic semantic graph from the agent-curated frontmatter.
///
/// tool/concept nodes + edges, and temporal-fact claims. Idempotent: clears the doc's prior semantic
/// edges first. Embedding (bge-m3) is the ONLY LLM call — no generation.
#[derive(Debug, Clone, Copy)]
pub struct FrontmatterGraphExtractor {
    /// Cap on graph items per note (matches the agent-curation guidance: short canonical lists, no hairball).
    cap: usize,
}

impl Default for FrontmatterGraphExtractor {
    /// Default extractor used by the pipeline. `FrontmatterGraphExtractor::new()` is the SSOT.
    fn default() -> Self {
        Self::new()
    }
}

impl FrontmatterGraphExtractor {
    /// Create the extractor with the default project cap.
    #[must_use]
    pub fn new() -> Self {
        Self { cap: 6 }
    }

    /// Create the extractor with a custom item cap.
    #[must_use]
    pub fn with_cap(cap: usize) -> Self {
        Self { cap }
    }
}

impl GraphExtractor for FrontmatterGraphExtractor {
    async fn extract<E: Embed>(
        &self,
        store: &Store,
        tx: &Transaction<'_>,
        llm: &E,
        cfg: &config::BoringConfig,
        front: &FrontMatter,
        body: &str,
        stats: &mut Stats,
    ) -> Result<()> {
        let path = &front.source_path;
        let lookup = store.doc_lookup();
        let aliases = claim_aliases(lookup, tx, front).await?;
        // Surreal: the delete below and the writes after it commit apart, and a Surreal write
        // does not say whether it inserted, so a note whose edges move is marked first.
        lookup
            .bump_ingested_if_edges_changed(
                path,
                &semantic_edge_keys(front, self.cap, &aliases),
                EdgeChange::Replaced,
            )
            .await?;
        Store::clear_semantic_edges_on(lookup, tx, path).await?;

        // Rows shared between notes (tool, concept, claim and speaker nodes) are locked in one
        // order for every file — tools, concepts, speaker, then claims by slot, each sorted — so
        // two files in flight wait on each other instead of deadlocking.
        // tool nodes + uses edges (Han drift filter + slug dedup + cap)
        for (slug, t) in named_slugs(&front.tools, self.cap) {
            Store::upsert_tool_on(lookup, tx, &slug, t).await?;
            Store::relate_doc_tool_on(lookup, tx, path, &slug).await?;
            stats.tools += 1;
            stats.edges += 1;
        }

        // concept nodes + about edges
        for (slug, c) in named_slugs(&front.concepts, self.cap) {
            Store::upsert_concept_on(lookup, tx, &slug, c).await?;
            Store::relate_doc_concept_on(lookup, tx, path, &slug).await?;
            stats.concepts += 1;
            stats.edges += 1;
        }

        write_mention_edges(lookup, tx, path, body, stats).await?;

        // temporal-fact claims — (subject,predicate)→value, a new value supersedes the old.
        // valid_from = when the claim became true (chronological ordering). value embedding via bge-m3 (no generation).
        if !front.claims.is_empty() {
            let written = store.doc_lookup().updated_at(tx, path).await?;
            let claim_time = match front.omb_session_until {
                Some(secs) => ClaimTime::SliceEnd { secs, written },
                None => ClaimTime::NoteWritten(written),
            };
            let valid_from = claim_time.valid_from(path);
            let note_anchors = if front.project.is_empty() {
                Vec::new()
            } else {
                crate::anchor::from_note_body(&front.project, body)
            };
            lock_speaker_node(lookup, tx, front, &aliases).await?;
            for ((subject, predicate), cl) in sorted_claims(front, &aliases) {
                let value = cl.value.trim();
                let anchor = crate::anchor::anchor_for_claim(&note_anchors, &subject, value);
                let anchor_db = anchor.as_ref().map(crate::anchor::Anchor::to_db_string);
                // Nothing changed for this axis, so there is nothing to embed and nothing to
                // seal. The probe asks what this note's own latest row says — an exact match
                // means re-opening the slot would just ping-pong it against the other note's
                // row. Leaving the existing row alone also keeps its `valid_from`, which is
                // the first time this value was true rather than the last time the note was
                // touched — the more honest of the two.
                if lookup
                    .claim_is_unchanged(
                        tx,
                        &subject,
                        &predicate,
                        value,
                        path,
                        cl.kind(),
                        cl.confidence(),
                        anchor_db.as_deref(),
                    )
                    .await?
                {
                    stats.claims_unchanged += 1;
                } else {
                    let emb = llm.embed(&format!("{subject} {predicate} {value}")).await?;
                    let anchor_hash = anchor.as_ref().and_then(|a| {
                        crate::anchor_hash::hash_for_anchor(a, &cfg.code_index.sources)
                    });
                    store
                        .upsert_claim_with_anchor_on(
                            tx,
                            &subject,
                            &predicate,
                            value,
                            path,
                            valid_from,
                            &emb,
                            cl.kind(),
                            cl.confidence(),
                            anchor_db.as_deref(),
                            anchor_hash.as_ref().map(|h| h.hash.as_str()),
                            anchor_hash.as_ref().map(|h| h.symbol.as_str()),
                        )
                        .await?;
                    stats.claims += 1;
                }
                lookup
                    .claim_said_by(tx, &subject, &predicate, path, cl.said_by)
                    .await?;
                stats.edges += Store::upsert_claim_node_on(
                    lookup,
                    tx,
                    path,
                    &front.project,
                    &subject,
                    &predicate,
                    cl,
                )
                .await?;
            }
        }
        Ok(())
    }
}

/// Group spelling → the spelling an owner-approved name merge settled on (`claim_subject_alias`).
pub(crate) type SubjectAliases = std::collections::HashMap<String, String>;

/// The aliases the note's claim subjects fall under: one read per note, none when no claim names
/// a group. A merge writes its alias in the same transaction as its delete, so a reread that
/// follows the merge always finds it.
async fn claim_aliases(
    lookup: DocLookup<'_>,
    tx: &Transaction<'_>,
    front: &FrontMatter,
) -> Result<SubjectAliases> {
    let keys: std::collections::BTreeSet<String> = front
        .claims
        .iter()
        .map(|cl| group_key(&cl.subject))
        .filter(|key| !key.is_empty())
        .collect();
    if keys.is_empty() {
        return Ok(SubjectAliases::new());
    }
    lookup
        .subject_aliases(tx, &keys.into_iter().collect::<Vec<_>>())
        .await
}

/// The notes a note names by number in its body: `wiki-` + exactly 11 digits (not followed by
/// another digit), the note's own number left out, each target once in first-seen order. Shorter
/// forms and bare numbers are not mentions. `body` is read as given: the caller has already
/// removed the front matter. Code blocks inside the body count like any other text.
fn mentioned_note_stems(body: &str, own_stem: &str) -> Vec<String> {
    const DIGITS: usize = 11;
    let mut stems: Vec<String> = Vec::new();
    for (at, _) in body.match_indices("wiki-") {
        let digits = &body.as_bytes()[at + 5..];
        let run = digits.iter().take_while(|b| b.is_ascii_digit()).count();
        if run != DIGITS {
            continue;
        }
        let stem = &body[at..at + 5 + DIGITS];
        if stem != own_stem && !stems.iter().any(|s| s == stem) {
            stems.push(stem.to_owned());
        }
    }
    stems
}

/// The numbers a note's body names, as note stems: its own number left out.
fn named_stems(path: &str, body: &str) -> Vec<String> {
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    mentioned_note_stems(body, name.strip_suffix(".md").unwrap_or(name))
}

/// The paths among `stems` that have a `document` row, sorted (a mention of a note that is not
/// here is prose, not a link). One read for all of them: every width spelling of each number is
/// asked at once and the first that exists wins, as `DocLookup::resolve_path` does. A note that
/// is the note itself under another width (a four-digit old note naming its own eleven-digit
/// number) is left out.
async fn resolve_mentions(
    lookup: DocLookup<'_>,
    tx: &Transaction<'_>,
    path: &str,
    stems: &[String],
) -> Result<Vec<String>> {
    if stems.is_empty() {
        return Ok(Vec::new());
    }
    let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let spelled: Vec<Vec<String>> = stems
        .iter()
        .map(|stem| {
            let target = if dir.is_empty() {
                format!("{stem}.md")
            } else {
                format!("{dir}/{stem}.md")
            };
            crate::store::wiki_path_spellings(&target)
        })
        .collect();
    let asked: Vec<String> = spelled.iter().flatten().cloned().collect();
    let known = lookup.known(tx, &asked).await?;
    let mut found: Vec<String> = spelled
        .into_iter()
        .filter_map(|options| options.into_iter().find(|p| known.contains(p)))
        .filter(|p| p != path)
        .collect();
    found.sort();
    found.dedup();
    Ok(found)
}

/// The `doc —mentions→ doc` edges of a changed note, regenerated whole (judge `None`, like
/// `in_project`/`tagged`): a number the body no longer names loses its edge.
async fn write_mention_edges(
    lookup: DocLookup<'_>,
    tx: &Transaction<'_>,
    path: &str,
    body: &str,
    stats: &mut Stats,
) -> Result<()> {
    let targets = resolve_mentions(lookup, tx, path, &named_stems(path, body)).await?;
    put_mention_edges(lookup, tx, path, &targets, stats).await
}

async fn put_mention_edges(
    lookup: DocLookup<'_>,
    tx: &Transaction<'_>,
    path: &str,
    targets: &[String],
    stats: &mut Stats,
) -> Result<()> {
    Store::replace_mentions_on(lookup, tx, path, targets).await?;
    stats.mentions += targets.len();
    stats.edges += targets.len();
    Ok(())
}

/// Heal for an unchanged note: the same edges, written only when the ones held differ from what
/// the body and the notes that exist now say — a target that arrived after this note was
/// ingested, or one whose `document` row is gone. A note whose body names no number is not read
/// at all: its edges can only be stale after a content change, which takes the full path above.
/// No embedding, no model: this is how the notes ingested before `mentions` existed get theirs.
async fn heal_mention_edges(
    lookup: DocLookup<'_>,
    tx: &Transaction<'_>,
    path: &str,
    body: &str,
    stats: &mut Stats,
) -> Result<()> {
    let stems = named_stems(path, body);
    if stems.is_empty() {
        return Ok(());
    }
    let targets = resolve_mentions(lookup, tx, path, &stems).await?;
    if targets.is_empty() {
        // Every number it names is prose now: the edges held to a target that went were removed
        // with it, and a body that changed takes the full path. No second read to ask.
        return Ok(());
    }
    if lookup.mention_targets(tx, path).await? == targets {
        return Ok(());
    }
    put_mention_edges(lookup, tx, path, &targets, stats).await
}

/// The `(kind, dst)` of the `doc —claims→ claim` edges `sorted_claims(front, aliases)` writes.
fn claim_edge_keys(front: &FrontMatter, aliases: &SubjectAliases) -> Vec<(String, String)> {
    sorted_claims(front, aliases)
        .into_iter()
        .map(|((subject, predicate), _)| {
            ("claims".to_owned(), format!("claim:{subject}:{predicate}"))
        })
        .collect()
}

/// The `(kind, dst)` of every semantic edge (`uses`, `about`, `claims`) `extract` writes for
/// `front`: what `SEMANTIC_EDGE_KINDS` holds for the note afterwards.
fn semantic_edge_keys(
    front: &FrontMatter,
    cap: usize,
    aliases: &SubjectAliases,
) -> Vec<(String, String)> {
    let tools = named_slugs(&front.tools, cap)
        .into_iter()
        .map(|(slug, _)| ("uses".to_owned(), format!("tool:{slug}")));
    let concepts = named_slugs(&front.concepts, cap)
        .into_iter()
        .map(|(slug, _)| ("about".to_owned(), format!("concept:{slug}")));
    tools
        .chain(concepts)
        .chain(claim_edge_keys(front, aliases))
        .collect()
}

/// `(subject, predicate)` a claim the graph may hold is written under; `None` for one it skips.
/// The subject is its `canon` spelling, unless an approved name merge settled its group on
/// another spelling (`aliases`, keyed by [`group_key`]) — then the note keeps saying what it
/// says and the row still lands under the merged spelling.
fn claim_key(cl: &frontmatter::Claim, aliases: &SubjectAliases) -> Option<(String, String)> {
    let folded = canon(&cl.subject);
    let predicate = canon(&cl.predicate);
    let value = cl.value.trim();
    let skip = folded.is_empty()
        || predicate.is_empty()
        || value.is_empty()
        || has_han(&folded)
        || has_han(value);
    if skip {
        return None;
    }
    let subject = aliases
        .get(&group_key(&cl.subject))
        .cloned()
        .unwrap_or(folded);
    Some((subject, predicate))
}

/// The claims the graph holds, as `((subject, predicate), claim)`, in slot order — the order
/// every file takes its claim rows in. A slot is the `canon` of the stored subject (the lock
/// queries order by `canon_sql`), so a merged spelling sorts by its own fold.
fn sorted_claims<'a>(
    front: &'a FrontMatter,
    aliases: &SubjectAliases,
) -> Vec<((String, String), &'a frontmatter::Claim)> {
    let mut keyed: Vec<_> = front
        .claims
        .iter()
        .filter_map(|cl| claim_key(cl, aliases).map(|key| (key, cl)))
        .collect();
    keyed.sort_by_cached_key(|((subject, predicate), _)| {
        (
            canon(subject),
            canon(predicate),
            subject.clone(),
            predicate.clone(),
        )
    });
    keyed
}

/// Up to `cap` names with a usable slug, one per slug (the first spelling wins), in slug order.
/// Han-script names are drift the graph drops.
fn named_slugs(names: &[String], cap: usize) -> Vec<(String, &str)> {
    let mut seen = HashSet::new();
    let mut picked = Vec::new();
    for name in names.iter().take(cap) {
        let name = name.trim();
        if name.is_empty() || has_han(name) {
            continue;
        }
        let slug = slugify(name);
        if slug.is_empty() || !seen.insert(slug.clone()) {
            continue;
        }
        picked.push((slug, name));
    }
    picked.sort_by(|a, b| a.0.cmp(&b.0));
    picked
}

/// Take the speaker node before the first claim, not at whichever claim names a speaker: the node
/// is shared by every note with a `said_by`, so its place in the lock order must be the same in all.
async fn lock_speaker_node(
    lookup: DocLookup<'_>,
    tx: &Transaction<'_>,
    front: &FrontMatter,
    aliases: &SubjectAliases,
) -> Result<()> {
    let speaker = sorted_claims(front, aliases)
        .into_iter()
        .find_map(|(_, cl)| cl.said_by);
    match speaker {
        Some(said_by) => Store::upsert_speaker_on(lookup, tx, said_by)
            .await
            .map(|_| ()),
        None => Ok(()),
    }
}

/// Heal for an unchanged note: write only the claim nodes/edges that are missing (#360).
/// Insert-only (`ON CONFLICT DO NOTHING`) — existing edges are never deleted, so their
/// `first_seen_at` survives; no embedding, no claim-row write.
async fn heal_claim_edges(
    lookup: DocLookup<'_>,
    tx: &Transaction<'_>,
    front: &FrontMatter,
    stats: &mut Stats,
) -> Result<()> {
    let path = &front.source_path;
    let aliases = claim_aliases(lookup, tx, front).await?;
    lock_speaker_node(lookup, tx, front, &aliases).await?;
    // Surreal says nothing about what an insert added (below), so a claim edge the note lacks is
    // read first and the note marked before it is written. pg keeps its own count.
    lookup
        .bump_ingested_if_edges_changed(path, &claim_edge_keys(front, &aliases), EdgeChange::Added)
        .await?;
    let mut claim_edges = 0;
    let mut newly_inserted = 0;
    for ((subject, predicate), cl) in sorted_claims(front, &aliases) {
        let (edges, inserted) = Store::upsert_claim_node_counted_on(
            lookup,
            tx,
            path,
            &front.project,
            &subject,
            &predicate,
            cl,
        )
        .await?;
        claim_edges += edges;
        newly_inserted += inserted;
    }
    stats.edges += claim_edges;
    // New edges can change which notes share nodes with this one, while `updated_at` (file mtime)
    // stays put; the relates_to projection keys on `ingested_at`. Only edges that were not there
    // count: an unchanged note re-running its claims inserts none, and touching it anyway made
    // every document dirty on every sync. Surreal marks the note above, before the insert.
    if newly_inserted > 0 && matches!(lookup, DocLookup::Pg) {
        Store::touch_ingested_at_on(tx, path).await?;
    }
    Ok(())
}

#[derive(Debug, Default)]
pub struct Stats {
    pub scanned: usize,
    pub new: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub deleted: usize,
    pub kept_vanished: usize,
    pub skipped: usize,
    pub failed: usize, // notes that errored on parse/ingest and were skipped (resilient sync, not aborted)
    pub repaired: usize, // notes auto-repaired (unsafe frontmatter re-quoted) then re-ingested
    pub chunks: usize,
    // deterministic graph (from frontmatter)
    pub tools: usize,
    pub concepts: usize,
    pub claims: usize,
    /// Claims re-asserted with no change — no embedding, no new row. Reported, not hidden.
    pub claims_unchanged: usize,
    /// `mentions` edges written (also counted in `edges`).
    pub mentions: usize,
    pub edges: usize,
}

impl Stats {
    /// Fold one file's counts into the run total. Every field is destructured so a new counter
    /// that is not summed here fails to compile instead of silently reading 0.
    pub fn absorb(&mut self, other: &Self) {
        let Self {
            scanned,
            new,
            updated,
            unchanged,
            deleted,
            kept_vanished,
            skipped,
            failed,
            repaired,
            chunks,
            tools,
            concepts,
            claims,
            claims_unchanged,
            mentions,
            edges,
        } = *other;
        self.scanned += scanned;
        self.new += new;
        self.updated += updated;
        self.unchanged += unchanged;
        self.deleted += deleted;
        self.kept_vanished += kept_vanished;
        self.skipped += skipped;
        self.failed += failed;
        self.repaired += repaired;
        self.chunks += chunks;
        self.tools += tools;
        self.concepts += concepts;
        self.claims += claims;
        self.claims_unchanged += claims_unchanged;
        self.mentions += mentions;
        self.edges += edges;
    }
}

/// Per-file ingest verdict — what `ingest_steps` did with one note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOutcome {
    New,
    Updated,
    Unchanged,
    /// Content unchanged, only the stored `document.sha` moved (old whole-file sha → content hash).
    ShaMoved,
    Skipped,
}

fn sha256(data: &str) -> String {
    hex::encode(Sha256::digest(data.as_bytes()))
}

/// Frontmatter keys the engine rewrites itself (`project_links`), so they are not a content change.
/// Same set as the Python sync (`src/ohmyboring/sync/hash.py` DERIVED_KEYS).
const DERIVED_KEYS: [&str; 1] = ["relates_to:"];

/// Drop the derived keys (key line plus the `-` list lines right after it) from the frontmatter.
/// Same bytes as Python `strip_derived`; text without a frontmatter block is returned as is.
fn strip_derived(text: &str) -> String {
    let (bom, rest) = text
        .strip_prefix('\u{feff}')
        .map_or(("", text), |r| ("\u{feff}", r));
    let Some((yaml, body)) = crate::vault::split_frontmatter(rest) else {
        return text.to_owned();
    };
    let mut out = format!("{bom}---\n");
    let mut skipping_list = false;
    for line in yaml.split('\n') {
        if skipping_list && line.trim_start().starts_with('-') {
            continue;
        }
        skipping_list = DERIVED_KEYS.iter().any(|k| line.starts_with(k));
        if !skipping_list {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("---\n");
    out.push_str(body);
    out
}

/// Change-detection hash: sha256 of the text without the derived frontmatter keys.
fn content_sha(data: &str) -> String {
    sha256(&strip_derived(data))
}

/// How the stored `document.sha` relates to the file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ShaVerdict {
    /// No document row yet.
    NoRow,
    /// Stored sha equals the content hash — nothing changed.
    Same,
    /// Stored sha is the old whole-file sha and the file is unchanged: only the sha column moves.
    LegacySame(String),
    /// Content changed.
    Different,
}

fn judge_sha(stored: Option<&str>, data: &str) -> ShaVerdict {
    let Some(stored) = stored else {
        return ShaVerdict::NoRow;
    };
    if stored == content_sha(data) {
        return ShaVerdict::Same;
    }
    if stored == sha256(data) {
        return ShaVerdict::LegacySame(content_sha(data));
    }
    ShaVerdict::Different
}

/// Detect whether the string contains CJK Unified Ideographs (U+4E00..=U+9FFF) — filters model drift
/// into Chinese in agent-curated tags/tools/concepts. Korean uses Hangul, not Han ideographs.
fn has_han(s: &str) -> bool {
    s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))
}

/// Slug: lowercase + keep only `[a-z0-9]` (remove all separators) → prevents variant-spelling collisions.
/// Alias map: `c++`→`cpp`, `c#`→`csharp`, `.net`→`dotnet` (left as-is they would collapse and collide).
pub fn slugify(s: &str) -> String {
    let lower = s.to_lowercase();
    let normalized = lower
        .replace("c++", "cpp")
        .replace("c#", "csharp")
        .replace(".net", "dotnet");
    normalized
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

/// claim subject/predicate normalization — lowercase, collapse whitespace/`_`/`-` runs into one
/// `-` (matches repo-slug convention), trim leading/trailing `-`. Prevents "foo bar" and "foo-bar"
/// from landing as distinct claim subjects.
pub(crate) fn canon(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut prev_sep = false;
    for c in lower.chars() {
        if c.is_whitespace() || c == '_' || c == '-' {
            prev_sep = true;
        } else {
            if prev_sep && !out.is_empty() {
                out.push('-');
            }
            prev_sep = false;
            out.push(c);
        }
    }
    out
}

/// What an 이름 맞추기 group is keyed by: `canon` after a dot counts like `-`, `_` and a space, so
/// `claude.md`, `claude-md` and `claude md` are one group. Only grouping uses it — the claim
/// slot (lock order, supersede) stays keyed by plain `canon`.
pub(crate) fn group_key(s: &str) -> String {
    canon(&s.replace('.', "-"))
}

/// Strip NUL (0x00) — Postgres `text` cannot store NUL. Strip once at the IO boundary (lossless,
/// parse-don't-validate input normalization; root cause = source NUL, outside our control). Pure.
fn strip_nul(s: &str) -> String {
    if s.contains('\u{0}') {
        s.replace('\u{0}', "")
    } else {
        s.to_owned()
    }
}

/// Ingest target = extension OK + does not contain an exclude token.
fn is_target(path: &Path, exclude: &[String]) -> bool {
    let ext_ok = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTS.contains(&e.to_lowercase().as_str()));
    let pstr = path.to_string_lossy();
    ext_ok && !exclude.iter().any(|s| pstr.contains(s))
}

/// Ingest one note file into the vector store + deterministic graph, in its own transaction.
/// The SSOT per-file pipeline. Reads `path` from disk, parses frontmatter, chunks, embeds,
/// upserts, and rebuilds the semantic graph from the frontmatter. Returns the verdict with the
/// counts this one file contributed; the caller folds them with [`Stats::absorb`]. The chunker,
/// graph extractor and embedder are injectable; `remember` uses [`ingest_file_in_tx`].
pub async fn ingest_file_with<C: Chunker, G: GraphExtractor, E: Embed>(
    store: &Store,
    llm: &E,
    cfg: &config::BoringConfig,
    path: &str,
) -> Result<(FileOutcome, Stats)> {
    let (stats, outcome) = ingest_file_counted::<C, G, E>(store, llm, cfg, path).await;
    outcome.map(|o| (o, stats))
}

/// What [`ingest_file_with`] did, plus the counters this one file raised. After a failure they
/// describe rolled-back rows; the run total folds them in only when the attempt succeeded.
/// `stats` is owned here and handed out by value; the `&mut` below never leaves this module.
///
/// One transaction per file: a failure at any step rolls back every row the file wrote, its
/// document row (and the sha it carries) included, so the next sync ingests it from scratch.
async fn ingest_file_counted<C: Chunker, G: GraphExtractor, E: Embed>(
    store: &Store,
    llm: &E,
    cfg: &config::BoringConfig,
    path: &str,
) -> (Stats, Result<FileOutcome>) {
    let mut stats = Stats::default();
    let outcome = ingest_in_own_tx::<C, G, E>(store, llm, cfg, path, &mut stats).await;
    (stats, outcome)
}

async fn ingest_in_own_tx<C: Chunker, G: GraphExtractor, E: Embed>(
    store: &Store,
    llm: &E,
    cfg: &config::BoringConfig,
    path: &str,
    stats: &mut Stats,
) -> Result<FileOutcome> {
    let mut conn = store.conn().await?;
    let tx = conn
        .transaction()
        .await
        .context("begin ingest transaction")?;
    let outcome = ingest_steps::<C, G, E>(store, &tx, llm, cfg, path, stats).await?;
    tx.commit().await.context("commit ingest transaction")?;
    Ok(outcome)
}

/// The default pipeline on the caller's transaction: `remember` ingests the note and writes its
/// `supersedes` edges in one request transaction, so the caller opens and commits it.
pub async fn ingest_file_in_tx(
    store: &Store,
    tx: &Transaction<'_>,
    llm: &Llm,
    cfg: &config::BoringConfig,
    path: &str,
) -> Result<(FileOutcome, Stats)> {
    let mut stats = Stats::default();
    let outcome = ingest_steps::<DefaultChunker, FrontmatterGraphExtractor, Llm>(
        store, tx, llm, cfg, path, &mut stats,
    )
    .await?;
    Ok((outcome, stats))
}

async fn ingest_steps<C: Chunker, G: GraphExtractor, E: Embed>(
    store: &Store,
    tx: &Transaction<'_>,
    llm: &E,
    cfg: &config::BoringConfig,
    path: &str,
    stats: &mut Stats,
) -> Result<FileOutcome> {
    // IO boundary: non-UTF8 etc. are gracefully skipped (not a domain fallback).
    let data = match std::fs::read_to_string(path) {
        Ok(data) => data,
        Err(e) => {
            // Say which note and why. A silent skip here is indistinguishable from "the file was
            // never there": `new/updated/deleted` stay consistent while the note goes missing.
            eprintln!("[ingest] skipped unreadable note {path}: {e}");
            stats.skipped += 1;
            return Ok(FileOutcome::Skipped);
        }
    };
    let data = strip_nul(&data);

    // Recency signal = file mtime. IO boundary: if unreadable, now() (treated as just-seen, graceful).
    let mtime = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .unwrap_or_else(SystemTime::now);

    let (front, body) = frontmatter::parse(&data, path, cfg)?;

    let sha = content_sha(&data);
    let prev = store.doc_lookup().sha(tx, path).await?;
    let verdict = judge_sha(prev.as_deref(), &data);
    if let ShaVerdict::LegacySame(new_sha) = &verdict {
        // Transition: the stored sha is the old whole-file one and the file did not change.
        // Move the sha column only — no re-embed, no edge rewrite.
        store.set_doc_sha_via(tx, path, new_sha).await?;
        stats.unchanged += 1;
        return Ok(FileOutcome::ShaMoved);
    }
    if verdict == ShaVerdict::Same {
        // Content identical — no `updated_at` write and no `clear_semantic_edges` (it deletes and
        // reinserts every edge, resetting each edge's `first_seen_at` on every sync). Edges are
        // cleared only for changed notes (below); here only missing claim edges are inserted.
        heal_claim_edges(store.doc_lookup(), tx, &front, stats).await?;
        heal_mention_edges(store.doc_lookup(), tx, path, &body, stats).await?;
        stats.unchanged += 1;
        return Ok(FileOutcome::Unchanged);
    }
    let pieces = C::default().chunk(body.trim());
    if pieces.iter().all(|p| p.trim().is_empty()) {
        // Expected for placeholder notes (empty daily-briefs), but it must still be named —
        // otherwise a note that lost its body is indistinguishable from one that never had one.
        eprintln!("[ingest] skipped note with no chunkable body {path}");
        stats.skipped += 1;
        return Ok(FileOutcome::Skipped);
    }

    // Pre-compute embeddings BEFORE any DB write — keep the slow LLM round-trips out of the
    // update window so the upsert/prune below is a tight back-to-back sequence. Chunks embed
    // independently, so they run with bounded concurrency (`buffered` preserves order, keeping
    // chunk_idx aligned) instead of one blocking await per chunk. First error short-circuits (ROP).
    let embedded: Vec<(String, Vec<f32>)> = stream::iter(pieces.clone())
        .map(|piece| async move {
            let embedding = llm.embed(&piece).await?;
            Ok::<_, anyhow::Error>((piece, embedding))
        })
        .buffered(EMBED_CONCURRENCY)
        .try_collect()
        .await?;

    // Upsert-then-prune (NOT delete-then-insert): chunks are keyed by `path#idx` with ON CONFLICT
    // DO UPDATE, so overwriting them in place keeps the document with a full chunk set throughout —
    // a concurrent ask/recall never sees an empty/half-deleted window during a re-ingest. The stale
    // tail (when the new version has fewer chunks) is pruned only AFTER the new chunks are in place.
    let sha_waits = store.surreal_client().is_some();
    store
        .write_note_on(
            tx,
            &front,
            if sha_waits { "" } else { &sha },
            mtime,
            embedded,
        )
        .await?;
    stats.chunks += pieces.len();

    // deterministic semantic graph from frontmatter (no LLM extraction).
    G::default()
        .extract(store, tx, llm, cfg, &front, &body, stats)
        .await?;
    if sha_waits {
        store.set_doc_sha_via(tx, path, &sha).await?;
    }

    if prev.is_some() {
        stats.updated += 1;
        Ok(FileOutcome::Updated)
    } else {
        stats.new += 1;
        Ok(FileOutcome::New)
    }
}

/// Walk `dirs`, ingesting every target note. Kernel A: the scheduler/sync feeds `<vault>/wiki` (the
/// agent-written corpus) — drudge does NOT bulk-ingest raw transcripts (that is the agent's job).
/// `dirs` is explicit (not read from cfg) so the caller owns the source-of-truth boundary.
///
/// Uses the default chunker and frontmatter graph extractor. For custom strategies see [`run_with`].
pub async fn run(
    store: &Store,
    llm: &Llm,
    cfg: &config::BoringConfig,
    dirs: &[String],
) -> Result<Stats> {
    run_with::<DefaultChunker, FrontmatterGraphExtractor, Llm>(store, llm, cfg, dirs).await
}

/// Same as [`run`], but with injectable `Chunker`, `GraphExtractor`, and `Embed` strategies.
pub async fn run_with<C: Chunker, G: GraphExtractor, E: Embed>(
    store: &Store,
    llm: &E,
    cfg: &config::BoringConfig,
    dirs: &[String],
) -> Result<Stats> {
    let mut stats = Stats::default();
    let mut seen: HashSet<String> = HashSet::new();

    let exclude: Vec<String> = NOISE_SUBSTR.iter().map(|s| (*s).to_owned()).collect();
    let target_paths = collect_target_paths(dirs, &exclude)?;
    let managed_dirs: Vec<PathBuf> = dirs.iter().map(PathBuf::from).collect();

    for pstr in target_paths {
        stats.scanned += 1;
        seen.insert(pstr.clone());
        // Resilient-by-default: a malformed note must NEVER abort the whole re-ingest. First try an
        // autonomous repair (quote unsafe scalar frontmatter, e.g. an unquoted `title: [FEDEV-97] …`
        // that YAML reads as a sequence) and re-ingest; only if THAT still fails do we skip + log.
        // Either way the rest of the corpus keeps syncing.
        let (file_stats, outcome) = ingest_file_counted::<C, G, E>(store, llm, cfg, &pstr).await;
        match outcome {
            Ok(_) => stats.absorb(&file_stats),
            Err(e) => {
                // A failed attempt was rolled back whole, so its counters describe rows that
                // do not exist; only an attempt that committed adds to the total.
                let (retry_stats, repaired) =
                    repair_and_reingest::<C, G, E>(store, llm, cfg, &pstr).await;
                if repaired {
                    stats.absorb(&retry_stats);
                    eprintln!("[ingest] auto-repaired malformed frontmatter + re-ingested {pstr}");
                    stats.repaired += 1;
                } else {
                    eprintln!("[ingest] skipped malformed note {pstr}: {e:#}");
                    stats.failed += 1;
                }
            }
        }
    }

    let mut vanished: Vec<String> = store
        .all_doc_paths()
        .await?
        .into_iter()
        .filter(|p| is_managed_path(Path::new(p), &managed_dirs) && !seen.contains(p))
        .collect();
    vanished.sort();
    stats.kept_vanished = vanished.len();
    if !vanished.is_empty() {
        record_prune_skipped(store, &vanished).await?;
    }
    Ok(stats)
}

/// Quote unsafe frontmatter in place and ingest again. Returns the retry's counters (even if the
/// retry failed) and whether the note now ingested.
async fn repair_and_reingest<C: Chunker, G: GraphExtractor, E: Embed>(
    store: &Store,
    llm: &E,
    cfg: &config::BoringConfig,
    path: &str,
) -> (Stats, bool) {
    if let Some(fixed) = std::fs::read_to_string(path)
        .ok()
        .and_then(|c| crate::vault::repair_note_frontmatter(&c))
        && frontmatter::parse(&fixed, path, cfg).is_ok()
        && std::fs::write(path, &fixed).is_ok()
    {
        let (stats, outcome) = ingest_file_counted::<C, G, E>(store, llm, cfg, path).await;
        (stats, outcome.is_ok())
    } else {
        (Stats::default(), false)
    }
}

/// Owner decision 2026-09-24 (「적어도 마이그레이션 시점인 지금은 아니라는거임」): prune deletes
/// nothing while the migration runs. A vanished file keeps its rows and is named here instead;
/// a restored file re-ingests onto them. Reopened after the migration, like `forget`.
async fn record_prune_skipped(store: &Store, vanished: &[String]) -> Result<()> {
    let sample: Vec<&String> = vanished.iter().take(PRUNE_SKIPPED_SAMPLE).collect();
    eprintln!(
        "[ingest] prune_skipped: {} vanished note(s) kept (migration) — {:?}",
        vanished.len(),
        sample
    );
    store
        .log_event(&serde_json::json!({
            "component": "drudge.ingest",
            "event": "prune_skipped",
            "status": "warn",
            "count": vanished.len(),
            "paths": sample,
        }))
        .await
}

fn collect_target_paths(dirs: &[String], exclude: &[String]) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    for dir in dirs {
        for entry in WalkDir::new(dir) {
            let entry = entry?;
            if entry.file_type().is_file() && is_target(entry.path(), exclude) {
                paths.push(entry.path().to_string_lossy().into_owned());
            }
        }
    }
    Ok(paths)
}

fn is_managed_path(path: &Path, managed_dirs: &[PathBuf]) -> bool {
    managed_dirs.iter().any(|dir| path.starts_with(dir))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::{
        ShaVerdict, SubjectAliases, canon, claim_key, collect_target_paths, content_sha, group_key,
        has_han, is_managed_path, judge_sha, mentioned_note_stems, sha256, slugify, sorted_claims,
        strip_nul,
    };
    use crate::frontmatter::{self, FrontMatter};
    use std::path::{Path, PathBuf};

    fn note(relates_to: &str) -> String {
        format!("---\ntitle: t\nkind: note\nrelates_to:\n- \"[[{relates_to}]]\"\n---\n본문\n")
    }

    #[test]
    fn mentions_name_other_notes_by_eleven_digit_number() {
        let body = "see wiki-00000037040 and wiki-00000000099, again wiki-00000037040, \
            self wiki-00000000042, short wiki-00037041, bare 37037, long wiki-000000370400.\n";
        assert_eq!(
            mentioned_note_stems(body, "wiki-00000000042"),
            vec!["wiki-00000037040", "wiki-00000000099"]
        );
        let ruled = "---\nsee wiki-00000000007\n---\nafter\n```\nwiki-00000000008\n```\n";
        assert_eq!(
            mentioned_note_stems(ruled, "wiki-00000000042"),
            vec!["wiki-00000000007", "wiki-00000000008"],
            "the body is read as given, rules and code fences included"
        );
    }

    #[test]
    fn relates_to_only_change_is_not_a_change() {
        let stored = content_sha(&note("wiki-0002"));
        let rewritten = note("wiki-0009");
        assert_eq!(judge_sha(Some(&stored), &rewritten), ShaVerdict::Same);
    }

    #[test]
    fn stored_whole_file_sha_only_moves_the_sha_column() {
        let file = note("wiki-0002");
        let stored = sha256(&file);
        assert_eq!(
            judge_sha(Some(&stored), &file),
            ShaVerdict::LegacySame(content_sha(&file))
        );
    }

    #[test]
    fn strip_nul_removes_null_bytes() {
        assert_eq!(strip_nul("a\u{0}b\u{0}c"), "abc");
        assert_eq!(strip_nul("\u{0}\u{0}"), "");
    }

    #[test]
    fn strip_nul_preserves_clean_text() {
        assert_eq!(strip_nul("정상 텍스트\n탭\t유지"), "정상 텍스트\n탭\t유지");
    }

    #[test]
    fn slugify_collapses_separators() {
        assert_eq!(slugify("macos keychain"), "macoskeychain");
        assert_eq!(slugify("macos_keychain"), "macoskeychain");
        assert_eq!(slugify("c++"), "cpp");
    }

    #[test]
    fn has_han_detects_cjk() {
        assert!(has_han("漢字"));
        assert!(!has_han("rust 한글"));
    }

    #[test]
    fn canon_normalizes() {
        assert_eq!(canon("  OH-my  Boring  DB "), "oh-my-boring-db");
        assert_eq!(canon("foodspring front"), "foodspring-front");
        assert_eq!(canon("a_b--c"), "a-b-c");
        // the claim slot stays keyed by plain canon: a dot is not a separator there
        assert_eq!(canon("claude.md"), "claude.md");
    }

    #[test]
    fn a_dot_counts_like_the_other_separators_only_for_grouping() {
        for spelling in [
            "claude.md",
            "claude-md",
            "claude md",
            "Claude_MD",
            "claude. md",
        ] {
            assert_eq!(group_key(spelling), "claude-md", "{spelling}");
        }
        assert_eq!(group_key("v1.2"), group_key("v1 2"));
        assert_ne!(group_key("claude.md"), group_key("claudemd"));
    }

    fn claim(subject: &str, predicate: &str) -> frontmatter::Claim {
        frontmatter::Claim {
            subject: subject.to_owned(),
            predicate: predicate.to_owned(),
            value: "v".to_owned(),
            ..frontmatter::Claim::default()
        }
    }

    #[test]
    fn a_merged_group_is_written_under_its_alias_and_the_rest_stays_canon() {
        let aliases = SubjectAliases::from([("claude-md".to_owned(), "claude.md".to_owned())]);
        for spelling in ["claude.md", "claude-md", "Claude MD", "claude_md"] {
            assert_eq!(
                claim_key(&claim(spelling, "Some Pred"), &aliases),
                Some(("claude.md".to_owned(), "some-pred".to_owned())),
                "{spelling}"
            );
        }
        assert_eq!(
            claim_key(&claim("Other Name", "p"), &aliases),
            Some(("other-name".to_owned(), "p".to_owned()))
        );
        assert_eq!(
            claim_key(&claim("Claude MD", "p"), &SubjectAliases::new()),
            Some(("claude-md".to_owned(), "p".to_owned())),
            "no merge, no alias: as before"
        );
        assert_eq!(claim_key(&claim("---", "p"), &aliases), None);
    }

    #[test]
    fn claims_sort_by_the_fold_of_the_subject_they_are_written_under() {
        let aliases = SubjectAliases::from([("a-b".to_owned(), "A_B".to_owned())]);
        let front = FrontMatter {
            claims: vec![claim("zed", "p"), claim("a b", "p"), claim("ab", "p")],
            ..FrontMatter::default()
        };
        let order: Vec<String> = sorted_claims(&front, &aliases)
            .into_iter()
            .map(|((subject, _), _)| subject)
            .collect();
        assert_eq!(order, ["A_B", "ab", "zed"]);
    }

    #[test]
    fn missing_source_returns_walk_error() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing").to_string_lossy().into_owned();

        assert!(collect_target_paths(&[missing], &[]).is_err());
    }

    #[test]
    fn managed_path_ownership_excludes_sibling_prefixes() {
        let managed = vec![PathBuf::from("/foo/bar")];

        assert!(is_managed_path(Path::new("/foo/bar/note.md"), &managed));
        assert!(!is_managed_path(Path::new("/foo/barley/note.md"), &managed));
    }
}
