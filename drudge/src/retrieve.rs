//! Retrieval pipeline — vector + BM25 full-text → RRF merge → consumption feedback → top-k / budget-aware. origin filter.
//!
//! Cross-reference: design decision D3 (read door open) · ENFORCEMENT.md §B (one-way flow).
//!   - No rewriting/reranker (personal scale = simplest thing that works).
//!   - Verdicts feed back into ranking: a document's net `used − contested` nudges every one
//!     of its chunks' RRF scores, so what the owner already judged 👍/👎 moves the next answer.
use std::cmp::{Ordering, Reverse};
use std::collections::HashMap;
use std::time::SystemTime;

use anyhow::{Context, Result};

use crate::llm::Llm;
use crate::pg_detail::{Staged, stage};
use crate::store::{Authorship, ConsumptionCounts, Hit, RankFacts, Store};
use crate::vector::VectorIndex;
use crate::wiki_recall::WikiHit;

const RRF_K: f64 = 60.0; // RRF denominator constant (de facto standard)

/// One 👍 = one rank step up: the exact score gap between rank 1 and rank 2 in a single list.
/// Written against RRF_K so the step and the RRF terms can never drift apart.
const FEEDBACK_STEP: f64 = 1.0 / (RRF_K + 1.0) - 1.0 / (RRF_K + 2.0);

/// Cap on a document's net verdict: three 👍 at most. A pile of reactions must not flip ranking
/// wholesale — ±FEEDBACK_NET_MAX steps against ≈ 2·rrf_term(1) for a both-lists topper.
const FEEDBACK_NET_MAX: i64 = 3;

/// Compute an RRF term. rank is 1-based (0 not allowed). Err if usize → f64 conversion fails.
pub(crate) fn rrf_term(rank: usize) -> Result<f64> {
    // pool is at most a few hundred — exceeding u32 range is practically impossible, but the type must be the evidence.
    let r = f64::from(u32::try_from(rank).context("rrf rank to u32")?);
    Ok(1.0 / (RRF_K + r))
}

/// Net verdict for one document: `used − contested`, clamped to ±FEEDBACK_NET_MAX.
fn net_feedback(used: i64, contested: i64) -> i64 {
    (used - contested).clamp(-FEEDBACK_NET_MAX, FEEDBACK_NET_MAX)
}

/// Add one document's net verdict to every chunk score of that document. The verdict is
/// document-level (consumption edges point at the note), the score is chunk-level — all chunks
/// of the same note move together.
fn apply_net(fused: &mut HashMap<String, f64>, byid: &HashMap<String, Hit>, path: &str, net: i64) {
    if net == 0 {
        return;
    }
    for (id, hit) in byid {
        if hit.source_path == path
            && let Some(score) = fused.get_mut(id)
        {
            // |net| ≤ FEEDBACK_NET_MAX = 3 — the i64→f64 cast loses nothing at this magnitude.
            #[allow(clippy::cast_precision_loss)]
            let delta = net as f64 * FEEDBACK_STEP;
            *score += delta;
        }
    }
}

/// What a failed verdict-count read does to a retrieval. The caller picks: the door's `/search`
/// answers 502 `feedback: …`; every other caller keeps ranking without feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedbackRead {
    Lenient,
    Strict,
}

/// Fold document-level consumption verdicts (`used`/`contested` edges) into the fused RRF
/// scores: `score += clamp(used − contested, ±FEEDBACK_NET_MAX) × FEEDBACK_STEP`. Runs once per
/// retrieval, before the single sort. A failed count read follows `read`: `Lenient` is a
/// one-line log and a plain ranking, `Strict` is the failure.
async fn apply_feedback(
    store: &Store,
    fused: &mut HashMap<String, f64>,
    byid: &HashMap<String, Hit>,
    read: FeedbackRead,
) -> Result<HashMap<String, i64>> {
    let mut paths: Vec<String> = byid.values().map(|h| h.source_path.clone()).collect();
    paths.sort_unstable();
    paths.dedup();
    let counts = store.ranking_feedback_counts(&paths).await;
    fold_feedback(counts, read, fused, byid)
}

fn fold_feedback(
    counts: Result<HashMap<String, ConsumptionCounts>>,
    read: FeedbackRead,
    fused: &mut HashMap<String, f64>,
    byid: &HashMap<String, Hit>,
) -> Result<HashMap<String, i64>> {
    let mut nets: HashMap<String, i64> = HashMap::new();
    let counts = match (counts, read) {
        (Ok(counts), _) => counts,
        (Err(e), FeedbackRead::Strict) => return Err(e),
        (Err(e), FeedbackRead::Lenient) => {
            eprintln!(
                "apply_feedback: ranking_feedback_counts failed ({e:#}); ranking without verdict feedback"
            );
            return Ok(nets);
        }
    };
    for (path, net) in nets_of(&counts) {
        apply_net(fused, byid, &path, net);
        nets.insert(path, net);
    }
    Ok(nets)
}

/// Shared RRF merge. Fuses both hit lists, folds in consumption feedback, then sorts once —
/// origin-filtered, but not yet truncated.
async fn merge_hits(
    store: &Store,
    lists: Vec<Vec<Hit>>,
    exclude_origins: &[String],
    read: FeedbackRead,
) -> Result<Vec<Scored>> {
    let (mut fused, byid) = fuse_rrf(lists)?;
    let nets = apply_feedback(store, &mut fused, &byid, read).await?;

    let mut merged: Vec<Scored> = byid
        .into_values()
        .filter(|h| !exclude_origins.iter().any(|o| o == &h.origin))
        .map(|hit| Scored {
            score: fused[&hit.id],
            hit,
        })
        .collect();
    merged.sort_by(|a, b| order_merged(a, b, &nets));
    Ok(merged)
}

fn fuse_rrf(lists: Vec<Vec<Hit>>) -> Result<(HashMap<String, f64>, HashMap<String, Hit>)> {
    let mut fused: HashMap<String, f64> = HashMap::new();
    let mut byid: HashMap<String, Hit> = HashMap::new();
    for list in lists {
        for (rank, h) in list.into_iter().enumerate() {
            *fused.entry(h.id.clone()).or_insert(0.0) += rrf_term(rank + 1)?;
            byid.entry(h.id.clone()).or_insert(h);
        }
    }
    Ok((fused, byid))
}

fn order_merged(a: &Scored, b: &Scored, nets: &HashMap<String, i64>) -> Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| {
            // A score tie is by construction a verdict tie: one 👍 moves exactly one rank gap.
            let net = |s: &Scored| nets.get(&s.hit.source_path).copied().unwrap_or(0);
            net(b).cmp(&net(a))
        })
        .then_with(|| a.hit.id.cmp(&b.hit.id))
}

/// A hit with its fused score, carried past the cut so the in-set order can still read it.
struct Scored {
    hit: Hit,
    score: f64,
}

/// The one order inside a returned set: superseded last, owner notes first and newest first
/// among themselves, then score.
fn rank_key(facts: Option<&RankFacts>) -> (bool, bool, Reverse<Option<SystemTime>>) {
    match facts.copied() {
        Some(RankFacts {
            superseded,
            authorship: Authorship::Owner { updated_at },
        }) => (superseded, false, Reverse(Some(updated_at))),
        Some(RankFacts {
            superseded,
            authorship: Authorship::Other,
        }) => (superseded, true, Reverse(None)),
        None => (false, true, Reverse(None)),
    }
}

/// What `order_within_set` reads from a member of an already-cut set.
trait InSet {
    fn path(&self) -> &str;
    fn score(&self) -> f64;
}

impl InSet for Scored {
    fn path(&self) -> &str {
        &self.hit.source_path
    }
    fn score(&self) -> f64 {
        self.score
    }
}

impl InSet for WikiHit {
    fn path(&self) -> &str {
        &self.source_path
    }
    fn score(&self) -> f64 {
        f64::from(self.score)
    }
}

/// Membership is decided by score first; only then is the returned set ordered by `rank_key`.
/// A note outside the cut is never pulled in, and a superseded note is demoted, never cut.
async fn order_within_set<T, F, Fut>(set: Vec<T>, lookup: F) -> Result<Vec<T>>
where
    T: InSet,
    F: FnOnce(Vec<String>) -> Fut,
    Fut: Future<Output = Result<HashMap<String, RankFacts>>>,
{
    Ok(order_with_facts(set, lookup).await?.0)
}

/// `order_within_set`, also returning the facts it read so a caller needs no second lookup.
async fn order_with_facts<T, F, Fut>(
    mut set: Vec<T>,
    lookup: F,
) -> Result<(Vec<T>, HashMap<String, RankFacts>)>
where
    T: InSet,
    F: FnOnce(Vec<String>) -> Fut,
    Fut: Future<Output = Result<HashMap<String, RankFacts>>>,
{
    let mut paths: Vec<String> = set.iter().map(|s| s.path().to_owned()).collect();
    paths.sort_unstable();
    paths.dedup();
    let facts = lookup(paths).await.context("rank: rank facts lookup")?;
    set.sort_by(|a, b| {
        rank_key(facts.get(a.path()))
            .cmp(&rank_key(facts.get(b.path())))
            .then_with(|| b.score().total_cmp(&a.score()))
    });
    Ok((set, facts))
}

/// The MCP recall's wiki list with the same verdict nets `/search` ranks by: the same count
/// read (`ranking_feedback_counts`) and the same `net_feedback` clamp, every judge weighted
/// alike. Applied to the uncut list, before the pool is chosen.
pub async fn net_ranked_wiki(store: &Store, ranked: Vec<WikiHit>) -> Result<Vec<WikiHit>> {
    lift_with_counts(ranked, |paths| async move {
        store.ranking_feedback_counts(&paths).await
    })
    .await
}

async fn lift_with_counts<F, Fut>(ranked: Vec<WikiHit>, lookup: F) -> Result<Vec<WikiHit>>
where
    F: FnOnce(Vec<String>) -> Fut,
    Fut: Future<Output = Result<HashMap<String, ConsumptionCounts>>>,
{
    let mut paths: Vec<String> = ranked.iter().map(|h| h.source_path.clone()).collect();
    paths.sort_unstable();
    paths.dedup();
    let counts = lookup(paths).await.context("wiki recall: verdict counts")?;
    Ok(crate::wiki_recall::lift_by_nets(ranked, &nets_of(&counts)))
}

/// Per-document nets from raw counts — the one place counts become a net, for both paths.
fn nets_of(counts: &HashMap<String, ConsumptionCounts>) -> HashMap<String, i64> {
    counts
        .iter()
        .map(|(path, c)| (path.clone(), net_feedback(c.used, c.contested)))
        .collect()
}

/// The wiki recall set, already cut by word overlap, in the same in-set order as `retrieve`,
/// with the rank facts it read.
pub async fn order_wiki_hits(
    store: &Store,
    hits: Vec<WikiHit>,
) -> Result<(Vec<WikiHit>, HashMap<String, RankFacts>)> {
    order_with_facts(hits, |paths| async move { store.rank_facts(&paths).await }).await
}

async fn top_k_ranked<F, Fut>(mut merged: Vec<Scored>, top_k: usize, lookup: F) -> Result<Vec<Hit>>
where
    F: FnOnce(Vec<String>) -> Fut,
    Fut: Future<Output = Result<HashMap<String, RankFacts>>>,
{
    merged.truncate(top_k);
    Ok(hits_of(order_within_set(merged, lookup).await?))
}

fn hits_of(set: Vec<Scored>) -> Vec<Hit> {
    set.into_iter().map(|s| s.hit).collect()
}

async fn budget_ranked<F, Fut>(
    merged: Vec<Scored>,
    max_results: usize,
    max_chars: usize,
    lookup: F,
) -> Result<Vec<Hit>>
where
    F: FnOnce(Vec<String>) -> Fut,
    Fut: Future<Output = Result<HashMap<String, RankFacts>>>,
{
    Ok(hits_of(
        order_within_set(within_budget(merged, max_results, max_chars), lookup).await?,
    ))
}

fn within_budget(merged: Vec<Scored>, max_results: usize, max_chars: usize) -> Vec<Scored> {
    let per_hit_cap = max_chars / max_results;
    let mut budget = max_chars;
    let mut out = Vec::new();
    for mut s in merged {
        if out.len() >= max_results {
            break;
        }
        let take = per_hit_cap.min(budget);
        if take == 0 {
            break;
        }
        let cut = s.hit.content.chars().take(take).collect::<String>();
        if cut.is_empty() {
            continue;
        }
        budget = budget.saturating_sub(cut.chars().count());
        s.hit.content = cut;
        out.push(s);
    }
    out
}

/// Vector top-N + BM25 top-N → RRF position-based merge → exclude origin → top-k.
/// Optional `project`/`since_hours` narrow the pool before ranking.
pub async fn retrieve(
    store: &Store,
    llm: &Llm,
    query: &str,
    top_k: usize,
    exclude_origins: &[String],
    project: Option<&str>,
    since_hours: Option<i32>,
) -> Result<Vec<Hit>> {
    let pool = (top_k * 4).max(20);
    let qe = llm.embed(query).await?;
    let vec_hits = store
        .vector_search_filtered(&qe, pool, project, since_hours)
        .await?;
    let txt_hits = store
        .text_search_filtered(query, pool, project, since_hours)
        .await?;
    let merged = merge_hits(
        store,
        vec![vec_hits, txt_hits],
        exclude_origins,
        FeedbackRead::Lenient,
    )
    .await?;
    top_k_ranked(merged, top_k, |paths| async move {
        store.rank_facts(&paths).await
    })
    .await
}

/// Token-/character-budget aware retrieval.
///
/// Returns up to `max_results` hits whose total `content` length does not exceed `max_chars`.
/// Each hit is individually capped to `max_chars / max_results` so a single huge chunk cannot
/// consume the whole budget. This lets agents call `recall` with a safe token ceiling.
#[allow(clippy::too_many_arguments)] // filtering flags grow the surface; a struct is overkill at 2 flags.
pub async fn retrieve_budget(
    store: &Store,
    llm: &Llm,
    query: &str,
    max_results: usize,
    max_chars: usize,
    exclude_origins: &[String],
    project: Option<&str>,
    since_hours: Option<i32>,
) -> Result<Vec<Hit>> {
    retrieve_budget_staged(
        store,
        llm,
        query,
        max_results,
        max_chars,
        exclude_origins,
        project,
        since_hours,
        FeedbackRead::Lenient,
        Ranking::Current,
    )
    .await
    .map_err(|staged| staged.error)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ranking<'a> {
    Current,
    AnyWordAndRepo(&'a str),
}

#[allow(clippy::too_many_arguments)] // same surface as `retrieve_budget`.
/// `retrieve_budget` whose failure says which stage failed — the door's `/search` 502 names it.
pub async fn retrieve_budget_staged(
    store: &Store,
    llm: &Llm,
    query: &str,
    max_results: usize,
    max_chars: usize,
    exclude_origins: &[String],
    project: Option<&str>,
    since_hours: Option<i32>,
    read: FeedbackRead,
    ranking: Ranking<'_>,
) -> Result<Vec<Hit>, Staged> {
    if max_results == 0 || max_chars == 0 {
        return Ok(Vec::new());
    }
    let pool = (max_results * 4).max(20);
    let qe = llm.embed(query).await.map_err(stage("embed"))?;
    let vec_hits = store
        .vector_search_filtered(&qe, pool, project, since_hours)
        .await
        .map_err(stage("vector"))?;
    let lists = match ranking {
        Ranking::Current => {
            let txt_hits = store
                .text_search_filtered(query, pool, project, since_hours)
                .await
                .map_err(stage("text"))?;
            vec![vec_hits, txt_hits]
        }
        Ranking::AnyWordAndRepo(repo) => {
            let txt_hits = store
                .text_search_any_word(query, pool, project, since_hours)
                .await
                .map_err(stage("text"))?;
            let repo_hits = if project.is_none_or(|p| p == repo) {
                store
                    .vector_search_filtered(&qe, pool, Some(repo), since_hours)
                    .await
                    .map_err(stage("repo_vector"))?
            } else {
                Vec::new()
            };
            vec![vec_hits, txt_hits, repo_hits]
        }
    };
    let merged = merge_hits(store, lists, exclude_origins, read)
        .await
        .map_err(stage("feedback"))?;
    budget_ranked(merged, max_results, max_chars, |paths| async move {
        store.rank_facts(&paths).await
    })
    .await
    .map_err(stage("rank_facts"))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::float_cmp // the assertions are exactness checks — same computation path, same bits
    )]

    use super::*;
    use crate::store::DistKind;

    fn hit(id: &str, path: &str) -> Hit {
        Hit {
            id: id.to_owned(),
            content: String::new(),
            origin: "personal".to_owned(),
            project: "test".to_owned(),
            source_path: path.to_owned(),
            dist: 0.0,
            dist_kind: DistKind::VectorCosine,
        }
    }

    #[test]
    fn failed_count_read_follows_the_callers_mode() {
        let byid = HashMap::new();
        let down = || Err(anyhow::anyhow!("db down"));
        let strict = fold_feedback(down(), FeedbackRead::Strict, &mut HashMap::new(), &byid);
        assert_eq!(strict.unwrap_err().to_string(), "db down");
        let lenient = fold_feedback(down(), FeedbackRead::Lenient, &mut HashMap::new(), &byid);
        assert!(lenient.unwrap().is_empty());
    }

    #[test]
    fn net_feedback_clamps_used_minus_contested() {
        assert_eq!(net_feedback(0, 0), 0);
        assert_eq!(net_feedback(1, 0), 1);
        assert_eq!(net_feedback(0, 1), -1);
        assert_eq!(net_feedback(10, 0), 3, "the cap is FEEDBACK_NET_MAX");
        assert_eq!(net_feedback(0, 10), -3);
        assert_eq!(net_feedback(5, 5), 0, "a wash reads as no verdict");
    }

    #[test]
    fn feedback_step_is_exactly_one_rrf_rank() {
        let step = rrf_term(1).unwrap() - rrf_term(2).unwrap();
        assert_eq!(
            FEEDBACK_STEP, step,
            "one 👍 = one rank step in a single list"
        );
    }

    fn wiki(n: usize, exact: bool) -> WikiHit {
        WikiHit {
            id: format!("wiki-{n}"),
            title: format!("t{n}"),
            source_path: format!("/vault/wiki/wiki-{n}.md"),
            snippet: String::new(),
            score: f32::from(u8::try_from(10 - n).unwrap()),
            exact_title: exact,
        }
    }

    #[tokio::test]
    async fn mcp_wiki_recall_reads_the_same_nets_as_search_and_a_used_note_just_outside_k_enters() {
        let counts = || -> HashMap<String, ConsumptionCounts> {
            HashMap::from([
                (
                    "/vault/wiki/wiki-2.md".to_owned(),
                    ConsumptionCounts {
                        used: 9,
                        contested: 0,
                    },
                ),
                (
                    "/vault/wiki/wiki-1.md".to_owned(),
                    ConsumptionCounts {
                        used: 0,
                        contested: 1,
                    },
                ),
            ])
        };
        let search_nets = fold_feedback(
            Ok(counts()),
            FeedbackRead::Strict,
            &mut HashMap::new(),
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(nets_of(&counts()), search_nets, "one count-to-net function");
        assert_eq!(
            search_nets["/vault/wiki/wiki-2.md"], 3,
            "clamped like /search"
        );

        // exact-title note 0 pinned; 1, 2, 3 by score; k = 2 cuts after the pinned note + one.
        let ranked = vec![
            wiki(0, true),
            wiki(1, false),
            wiki(2, false),
            wiki(3, false),
        ];
        let plain = crate::wiki_recall::select_for_order(&ranked, 2);
        assert_eq!(plain[1].id, "wiki-1");
        let lifted = lift_with_counts(ranked, |_| async { Ok(counts()) })
            .await
            .unwrap();
        let picked = crate::wiki_recall::select_for_order(&lifted, 2);
        let got: Vec<&str> = picked.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(
            got,
            ["wiki-0", "wiki-2"],
            "pin stays first; net +3 note enters the cut"
        );
    }

    #[test]
    fn net_plus_one_ranks_above_net_minus_one() {
        let mut fused: HashMap<String, f64> = HashMap::from([
            ("a#0".to_owned(), 0.5),
            ("a#1".to_owned(), 0.5), // two chunks of the same document
            ("b#0".to_owned(), 0.5),
        ]);
        let byid: HashMap<String, Hit> = HashMap::from([
            ("a#0".to_owned(), hit("a#0", "/a.md")),
            ("a#1".to_owned(), hit("a#1", "/a.md")),
            ("b#0".to_owned(), hit("b#0", "/b.md")),
        ]);

        apply_net(&mut fused, &byid, "/a.md", 1);
        apply_net(&mut fused, &byid, "/b.md", -1);

        assert!(fused["a#0"] > fused["b#0"], "net +1 ranks above net −1");
        assert_eq!(
            fused["a#0"], fused["a#1"],
            "a document's net moves every chunk of that document by the same amount"
        );

        // A net of 0 is a no-op — golden corpora with no consumption edges rank byte-identical.
        let before = fused["b#0"];
        apply_net(&mut fused, &byid, "/b.md", 0);
        assert_eq!(fused["b#0"], before);
    }

    fn merged_ids(
        vec_hits: Vec<Hit>,
        txt_hits: Vec<Hit>,
        nets: &HashMap<String, i64>,
    ) -> Vec<String> {
        let (mut fused, byid) = fuse_rrf(vec![vec_hits, txt_hits]).unwrap();
        for (path, net) in nets {
            apply_net(&mut fused, &byid, path, *net);
        }
        let mut merged: Vec<Scored> = byid
            .into_values()
            .map(|hit| Scored {
                score: fused[&hit.id],
                hit,
            })
            .collect();
        merged.sort_by(|a, b| order_merged(a, b, nets));
        merged.into_iter().map(|s| s.hit.id).collect()
    }

    #[test]
    fn one_verdict_breaks_the_exact_tie_toward_the_verdict() {
        let fixture = || vec![hit("a#0", "/a.md"), hit("b#0", "/b.md")];
        let (mut fused, byid) = fuse_rrf(vec![fixture(), Vec::new()]).unwrap();
        let nets = HashMap::from([("/b.md".to_owned(), net_feedback(1, 0))]);
        for (path, net) in &nets {
            apply_net(&mut fused, &byid, path, *net);
        }
        assert_eq!(
            fused["a#0"], fused["b#0"],
            "rank-2 with one 👍 must land exactly on rank-1's score"
        );
        assert_eq!(
            merged_ids(fixture(), Vec::new(), &nets),
            ["b#0", "a#0"],
            "the verdict wins its own tie"
        );
    }

    #[test]
    fn merged_order_is_identical_across_fresh_maps() {
        let nets = HashMap::from([("/b.md".to_owned(), net_feedback(1, 0))]);
        let build = || {
            merged_ids(
                vec![hit("a#0", "/a.md"), hit("b#0", "/b.md")],
                Vec::new(),
                &nets,
            )
        };
        let want = build();
        assert_eq!(want, ["b#0", "a#0"]);
        for _ in 0..50 {
            assert_eq!(build(), want, "fresh HashMaps must not change the order");
        }
    }

    #[test]
    fn distinct_scores_without_verdicts_keep_score_order() {
        let vec_hits = vec![
            hit("c#0", "/c.md"),
            hit("a#0", "/a.md"),
            hit("b#0", "/b.md"),
        ];
        assert_eq!(
            merged_ids(vec_hits, Vec::new(), &HashMap::new()),
            ["c#0", "a#0", "b#0"],
            "control: no verdicts, distinct scores — score order stands"
        );
    }

    fn score_ordered_pool() -> Vec<Scored> {
        ["old", "new", "b", "c", "d"]
            .into_iter()
            .enumerate()
            .map(|(rank, n)| Scored {
                hit: Hit {
                    content: "x".to_owned(),
                    ..hit(&format!("{n}#0"), &format!("/{n}.md"))
                },
                score: rrf_term(rank + 1).unwrap(),
            })
            .collect()
    }

    fn ids(hits: Vec<Hit>) -> Vec<String> {
        hits.into_iter().map(|h| h.id).collect()
    }

    fn other(superseded: bool) -> RankFacts {
        RankFacts {
            superseded,
            authorship: Authorship::Other,
        }
    }

    fn owner(superseded: bool, secs: u64) -> RankFacts {
        RankFacts {
            superseded,
            authorship: Authorship::Owner {
                updated_at: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs),
            },
        }
    }

    fn facts<const N: usize>(rows: [(&str, RankFacts); N]) -> HashMap<String, RankFacts> {
        rows.into_iter().map(|(p, f)| (p.to_owned(), f)).collect()
    }

    #[tokio::test]
    async fn superseded_top_scorer_is_returned_after_the_live_notes() {
        let superseded = facts([("/old.md", other(true)), ("/new.md", other(false))]);
        let found = |_| async { Ok(superseded.clone()) };
        let none = |_| async { Ok(HashMap::new()) };

        let top = top_k_ranked(score_ordered_pool(), 3, none).await.unwrap();
        assert_eq!(ids(top), ["old#0", "new#0", "b#0"], "control: score order");

        let top = top_k_ranked(score_ordered_pool(), 3, found).await.unwrap();
        assert_eq!(ids(top), ["new#0", "b#0", "old#0"], "demoted, not cut");

        let budget = budget_ranked(score_ordered_pool(), 3, 300, found)
            .await
            .unwrap();
        assert_eq!(ids(budget), ["new#0", "b#0", "old#0"], "budget path too");
    }

    #[tokio::test]
    async fn owner_notes_lead_the_returned_set_newest_first_and_nothing_is_pulled_in() {
        let rank = |rows: HashMap<String, RankFacts>| async move {
            let top = top_k_ranked(score_ordered_pool(), 3, |_| async { Ok(rows.clone()) })
                .await
                .unwrap();
            let budget =
                budget_ranked(score_ordered_pool(), 3, 300, |_| async { Ok(rows.clone()) })
                    .await
                    .unwrap();
            let (top, budget) = (ids(top), ids(budget));
            assert_eq!(top, budget, "top-k and budget paths share one order");
            top
        };

        assert_eq!(
            rank(facts([("/b.md", owner(false, 10))])).await,
            ["b#0", "old#0", "new#0"],
            "the owner note sits above higher-scoring notes of the set"
        );
        assert_eq!(
            rank(facts([
                ("/new.md", owner(false, 10)),
                ("/b.md", owner(false, 20))
            ]))
            .await,
            ["b#0", "new#0", "old#0"],
            "owner notes newest first, whatever their score"
        );
        assert_eq!(
            rank(facts([
                ("/old.md", owner(true, 30)),
                ("/b.md", owner(false, 10))
            ]))
            .await,
            ["b#0", "new#0", "old#0"],
            "a superseded owner note is still last"
        );
        assert_eq!(
            rank(facts([("/d.md", owner(false, 10))])).await,
            ["old#0", "new#0", "b#0"],
            "an owner note outside the score cut is not pulled in"
        );
    }

    #[tokio::test]
    async fn failed_rank_facts_lookup_fails_the_retrieval() {
        let failing = |_| async { Err(anyhow::anyhow!("db down")) };
        let err = top_k_ranked(score_ordered_pool(), 3, failing)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("rank facts lookup"));
    }
}
