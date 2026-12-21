//! Background sync/compact scheduler and the deterministic re-ingest cycle.
//!
//! Cross-reference: design decision D7 (vault/wiki SSOT, DB rebuildable).
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use anyhow::{Context, Result};

use super::CompactFailure;
use crate::ask;
use crate::audit;
use crate::config;
use crate::ingest;
use crate::llm::Llm;
use crate::store::{CompactSummary, Store};
use crate::vault;

pub(crate) struct SyncOutcome {
    pub(crate) ingest: ingest::Stats,
    /// Full-corpus totals from the post-sync audit. `None` when audit::stats was unavailable (we do
    /// not synthesize a zero-filled AuditStats — that would report "0 files / clean" as if measured).
    pub(crate) total_chunks: Option<usize>,
    pub(crate) total_edges: Option<usize>,
}

/// One sync stage's start and end lines, with UTC wall-clock time and elapsed seconds. A sync that
/// hit its deadline (c4, 11-05: 75 min, last line "gc orphans") could not say which stage held it.
/// An error inside the stage leaves no end line; the stage's own error says what failed.
struct StageClock {
    name: &'static str,
    started: Instant,
}

impl StageClock {
    fn start(name: &'static str) -> Self {
        eprintln!("[sync-stage] {name} start {}", utc_now());
        Self {
            name,
            started: Instant::now(),
        }
    }

    fn end(self) {
        eprintln!(
            "[sync-stage] {} end {} ({:.1}s)",
            self.name,
            utc_now(),
            self.started.elapsed().as_secs_f64()
        );
    }
}

fn utc_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Deterministic re-ingest: walk notes → embed → pgvector upsert → graph (from frontmatter) → GC →
/// recompute relations. When `store=None` (BORING_VECTOR=off), the wiki files are first-class memory
/// (wiki_recall reads them directly) — nothing to embed/graph. Shared by HTTP `/sync` + the scheduler (SSOT).
pub(crate) async fn do_sync(
    store: Option<&Store>,
    llm: &Llm,
    vault_dir: Option<&PathBuf>,
    cfg: &config::BoringConfig,
) -> Result<SyncOutcome> {
    let Some(store) = store else {
        // vector off → no pgvector store exists, so the totals are a true, measured 0 (not an
        // error fallback): there are no chunks/edges because the backend is intentionally absent.
        return Ok(SyncOutcome {
            ingest: ingest::Stats::default(),
            total_chunks: Some(0),
            total_edges: Some(0),
        });
    };
    // Kernel A corpus = the vault's wiki dir (where remember writes). No vault → nothing to re-ingest
    // (remember ingests each note live; this walk only catches manual edits/deletes).
    let dirs: Vec<String> =
        vault_dir.map_or_default(|v| vec![v.join("wiki").to_string_lossy().into_owned()]);
    let clock = StageClock::start("ingest");
    let ingest = ingest::run(store, llm, cfg, &dirs).await?;
    clock.end();
    // GC orphan semantic nodes (edges are rebuilt per-doc on re-ingest) — keeps the graph lean.
    let clock = StageClock::start("gc_orphans");
    match store.gc_orphans().await {
        Ok(g) => eprintln!("[scheduler] gc orphans: {}", g.total()),
        Err(e) => eprintln!("[scheduler] gc warning (ignored): {e:#}"),
    }
    clock.end();
    // 「비슷함」 선: derived from the concepts as they stand after the gc, replaced whole each run
    // (C-CONCEPT-SIMILAR1). Auxiliary — on failure the old set stays and the sync goes on.
    let clock = StageClock::start("concept_similar");
    match store.rebuild_concept_similar().await {
        Ok(n) => eprintln!("[scheduler] concept similar: {n} links"),
        Err(e) => eprintln!("[scheduler] concept_similar warning (ignored): {e:#}"),
    }
    clock.end();
    // graph → Obsidian projection: doc↔doc relations as wiki relates_to wikilinks (only when vault exists).
    // Auxiliary stage — on failure it does not break the core ingest, just logs.
    if let Some(vd) = vault_dir {
        let clock = StageClock::start("project_links");
        match vault::project_links(store, vd, 6, false).await {
            Ok(n) => eprintln!("[scheduler] graph→obsidian: updated {n} wiki relates_to"),
            Err(e) => eprintln!("[scheduler] project_links warning (ignored): {e:#}"),
        }
        clock.end();
    }
    let clock = StageClock::start("audit");
    let (total_chunks, total_edges) = log_corpus_audit(store, cfg, &ingest).await;
    clock.end();

    let clock = StageClock::start("anchors");
    match crate::anchor_hash::check_stale_anchors(store, &cfg.code_index.sources).await {
        Ok(stats) => eprintln!(
            "[scheduler] anchors checked={} repinned={} stale={} unreadable={}",
            stats.checked, stats.repinned, stats.stale, stats.unreadable
        ),
        Err(e) => eprintln!("[scheduler] anchor staleness warning (ignored): {e:#}"),
    }
    clock.end();

    let clock = StageClock::start("surreal_catch_up");
    surreal_catch_up(store).await?;
    clock.end();
    let clock = StageClock::start("surreal_last_stage");
    surreal_last_stage(store).await?;
    clock.end();

    Ok(SyncOutcome {
        ingest,
        total_chunks,
        total_edges,
    })
}

/// Corpus totals `(chunks, edges)` from the post-sync audit, logging the hygiene lines on the way.
async fn log_corpus_audit(
    store: &Store,
    cfg: &config::BoringConfig,
    ingest: &ingest::Stats,
) -> (Option<usize>, Option<usize>) {
    // Post-sync corpus audit + report-only hygiene sweep (every sync surfaces corpus rot in the logs
    // without a manual `make steward`; detection only, never mutates the vault). If audit::stats
    // fails we do NOT fabricate a zero-filled AuditStats — reporting "0 files / clean" as a measured
    // fact would be a lie (Layer 1). Instead we report the corpus totals as unavailable (None) and
    // log the failure with the real this-sync delta for context. Deep checks (placeholder tags,
    // project variants/typos) stay in `scripts/data-steward.py`, which the verdict points operators to.
    match audit::stats(store, cfg.allow_company_origin).await {
        Ok(audit) => {
            let generic_projects: usize = audit
                .by_project
                .iter()
                .filter(|(p, _)| matches!(p.as_str(), "Development" | "wiki" | ""))
                .map(|(_, n)| n)
                .sum();
            if audit.clean && generic_projects == 0 {
                eprintln!(
                    "[hygiene] ✅ clean — {} notes, origin/project complete{}",
                    audit.total_files,
                    if audit.company_allowed && audit.company_contamination > 0 {
                        format!(" ({} company-origin, allowed)", audit.company_contamination)
                    } else {
                        String::new()
                    }
                );
            } else {
                eprintln!(
                    "[hygiene] ⚠️ needs review — missing_origin {} · missing_project {} · generic_project {} · company {}{} — run `make steward` to inspect",
                    audit.missing_origin,
                    audit.missing_project,
                    generic_projects,
                    audit.company_contamination,
                    if audit.company_allowed {
                        " (allowed)"
                    } else {
                        ""
                    }
                );
            }
            // Ordering hides this; counting keeps it in the log. A claim that only labels
            // something still answers a register, just last — and a corpus drifting that way
            // would otherwise look identical to a healthy one from here.
            let current_claims =
                audit.claims_anchored + audit.claims_unanchored + audit.claims_pre_anchor;
            if current_claims > 0 {
                eprintln!(
                    "[hygiene] claims that only label: {} of {} current ({}%) — registers sort them last",
                    audit.claims_label_only,
                    current_claims,
                    audit.claims_label_only.saturating_mul(100) / current_claims
                );
            }
            (Some(audit.total_chunks), Some(audit.graph_edges))
        }
        Err(e) => {
            eprintln!(
                "[hygiene] unavailable — audit::stats failed: {e:#}; this sync added +{} chunks / +{} edges (corpus totals not measured)",
                ingest.chunks, ingest.edges
            );
            (None, None)
        }
    }
}

/// Last stage, no-ops on pgvector: swap in a rebuilt HNSW index when this or an earlier write
/// changed rows (a failed swap fails the sync, the old index still answering), and the log
/// tables' copy pass. The copy runs before the swap's `?` so a swap error cannot starve it; its
/// own error is raised after the swap's, and the next sync converges either way.
async fn surreal_last_stage(store: &Store) -> Result<()> {
    let log_copy = store
        .copy_logs_surreal()
        .await
        .context("surreal 로그 4표 사본 패스 실패 — pg 는 그대로, 다음 패스가 이어 맞춤");
    for copied in log_copy.iter().flatten() {
        eprintln!("[scheduler] log-copy: {}", copied.line());
    }
    let swaps = store.swap_surreal_if_changed().await?;
    for swap in swaps
        .iter()
        .filter(|s| !matches!(s, crate::store::Swap::Skipped { .. }))
    {
        eprintln!("[scheduler] vector-swap: {}", swap.line());
    }
    anyhow::ensure!(
        !swaps.iter().any(crate::store::Swap::failed),
        "vector-swap 실패 — 실패한 테이블은 위 [scheduler] vector-swap 줄 (drudge vector-swap 으로 다시 확인)"
    );
    log_copy.map(|_| ())
}

/// Define the HNSW index of any Surreal vector table that lacks one; no row is copied from pg
/// (C0b1: the engine writes every table into Surreal). No-op on pgvector. A failure fails the sync.
async fn surreal_catch_up(store: &Store) -> Result<()> {
    let (written, deleted) = store.catch_up_surreal().await?;
    if written + deleted > 0 {
        eprintln!("[scheduler] surreal catch-up: wrote {written}, deleted {deleted}");
    }
    Ok(())
}

/// One compact cycle. Vector-off is a no-op.
pub(crate) async fn do_compact(store: Option<&Store>) -> Result<CompactSummary> {
    match store {
        Some(store) => store.compact().await,
        None => Ok(CompactSummary::default()),
    }
}

async fn run_sync(
    store: Option<&Store>,
    llm: &Llm,
    vault_dir: Option<&PathBuf>,
    cfg: &config::BoringConfig,
) {
    match do_sync(store, llm, vault_dir, cfg).await {
        Ok(o) => eprintln!(
            "[scheduler] sync done — ingest(new={} updated={} deleted={} kept_vanished={} chunks={}) graph(tools={} concepts={} claims={} claims_unchanged={} mentions={} edges={})",
            o.ingest.new,
            o.ingest.updated,
            o.ingest.deleted,
            o.ingest.kept_vanished,
            o.ingest.chunks,
            o.ingest.tools,
            o.ingest.concepts,
            o.ingest.claims,
            o.ingest.claims_unchanged,
            o.ingest.mentions,
            o.ingest.edges
        ),
        Err(e) => eprintln!("[scheduler] sync error: {e:#}"),
    }
}

/// Returns whether the run finished, and records a failure where something can read it.
async fn run_compact(store: Option<&Store>, failure: &Mutex<Option<CompactFailure>>) -> bool {
    match do_compact(store).await {
        Ok(s) => {
            eprintln!(
                "[scheduler] compact done — vacuum {}ms reindex {}ms prune_query_log {} gc(tool {} concept {} claim nodes {} claim edges {}) sealed_superseded {} skipped_lock_timeout {:?} total {}ms",
                s.report.vacuum_ms,
                s.report.reindex_ms,
                s.report.prune_query_log,
                s.report.gc_tool,
                s.report.gc_concept,
                s.report.gc_claim_nodes,
                s.report.gc_claim_edges,
                s.report.sealed_superseded_claims,
                s.report.skipped_lock_timeout,
                s.total_ms
            );
            *failure.lock().await = None;
            true
        }
        Err(e) => {
            eprintln!("[scheduler] compact error: {e:#}");
            let mut slot = failure.lock().await;
            *slot = Some(CompactFailure::next(
                slot.as_ref(),
                super::http::system_time_rfc3339(std::time::SystemTime::now()),
                format!("{e:#}"),
            ));
            false
        }
    }
}

async fn run_brief(
    store: Option<&Store>,
    llm: &Llm,
    vault_dir: Option<&PathBuf>,
    cfg: &config::BoringConfig,
) {
    let Some(store) = store else {
        return;
    };
    let Some(vd) = vault_dir else {
        return;
    };
    let brief_dir = vd.join("wiki");
    if let Err(e) = std::fs::create_dir_all(&brief_dir) {
        eprintln!("[scheduler] brief: cannot create wiki dir: {e:#}");
        return;
    }
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let path = brief_dir.join(format!("daily-brief-{today}.md"));
    if path.exists() {
        eprintln!("[scheduler] daily brief already exists: {}", path.display());
        return;
    }
    let (out, _injected) = match ask::brief(store, llm, &[], cfg.note_lang.as_str()).await {
        Ok(o) => o,
        Err(e) => {
            eprintln!("[scheduler] brief generation error: {e:#}");
            return;
        }
    };
    // The sources ride along in the frontmatter because `/brief` serves this note back to the cron
    // instead of generating a second time (see `http::handle_brief`). Without them the Slack
    // message would lose its evidence line on every day the note already exists -- which is every
    // day -- and a briefing that cannot say what it read is worth less than one that can.
    //
    // Under its own key, not `sources:`. That one is a governed axis -- `vault/.rules/schema.yaml`
    // restricts it to `raw/`, `meta/` and `.rules/` evidence -- and these are wiki paths. The
    // linter never sees them today only because a brief note fails the filename pattern first and
    // audit returns there; borrowing the axis would turn a rename of these files into 60 errors.
    let sources = out
        .sources
        .iter()
        .map(|s| format!("  - {}", s.replace('"', "'")))
        .collect::<Vec<_>>()
        .join("\n");
    let sources_block = if sources.is_empty() {
        String::new()
    } else {
        format!("brief_sources:\n{sources}\n")
    };
    let frontmatter = format!(
        "---\ntitle: \"Daily Brief — {today}\"\norigin: personal\ndate: {today}\nkind: note\ntags: [daily-brief]\n{sources_block}---\n\n"
    );
    let content = format!("{frontmatter}{}\n", out.answer);
    match std::fs::write(&path, content) {
        Ok(()) => eprintln!("[scheduler] daily brief written: {}", path.display()),
        Err(e) => eprintln!("[scheduler] brief write error: {e:#}"),
    }
}

fn sleep_until_next_local_hour(hour: u32) -> tokio::time::Sleep {
    let now = chrono::Local::now();
    let mut target = now
        .date_naive()
        .and_hms_opt(hour, 0, 0)
        .unwrap_or_else(|| now.naive_local());
    if target <= now.naive_local() {
        target += chrono::Duration::days(1);
    }
    let dur = (target - now.naive_local())
        .to_std()
        .unwrap_or_else(|_| Duration::from_mins(1));
    tokio::time::sleep(dur)
}

pub(crate) fn spawn_scheduler(
    store: Option<Arc<Store>>,
    llm: Arc<Llm>,
    vault_dir: Arc<Option<PathBuf>>,
    cfg: Arc<config::BoringConfig>,
    sync_lock: Arc<Mutex<()>>,
    last_compact: Arc<Mutex<Option<Instant>>>,
    compact_failure: Arc<Mutex<Option<CompactFailure>>>,
) {
    // boring.json `schedule` with env on top (config.rs: the ≥1h clamp lives there — a zero
    // Duration panics tokio::time::interval).
    let effective = cfg.schedule_effective();
    if let Some(reason) = &effective.brief_hour_error {
        eprintln!("[scheduler] daily brief not started: {reason}");
    }
    let schedule = effective.value;
    let sync_hours = schedule.sync_hours;
    let sync_interval = Duration::from_secs(sync_hours * 3600);

    // Explicit sync-off: only the vault sync is skipped; compact and the brief keep running.
    let sync_disabled = config::env_set("BORING_SYNC_DISABLED").as_deref() == Some("1");

    let compact_hours = schedule.compact_hours;
    let compact_interval = Duration::from_secs(compact_hours * 3600);

    // Explicit compact-off: only the tick loop's compact is skipped; sync and the brief keep running.
    let compact_disabled = config::env_set("BORING_COMPACT_DISABLED").as_deref() == Some("1");

    tokio::spawn(async move {
        let store_ref = store.as_deref();
        // run once immediately at startup (compile only if vector off — refreshes wiki).
        // Lock serializes with HTTP /sync so callers wait for the startup baseline.
        if sync_disabled {
            eprintln!("[scheduler] sync off (BORING_SYNC_DISABLED=1)");
        } else {
            eprintln!(
                "[scheduler] startup sync (interval={sync_hours}h, compact={compact_hours}h, vector={})",
                store.is_some()
            );
            let _guard = sync_lock.lock().await;
            run_sync(store_ref, &llm, (*vault_dir).as_ref(), &cfg).await;
        }

        if compact_disabled {
            eprintln!("[scheduler] compact off (BORING_COMPACT_DISABLED=1)");
        }

        // Daily briefing scheduler: runs once at schedule.brief_hour local time (None = off).
        // The generated note is tagged `daily-brief` so future briefs do not ingest themselves.
        if let Some(hour) = schedule.brief_hour.map(u32::from) {
            let store2 = store.clone();
            let llm2 = Arc::clone(&llm);
            let vault_dir2 = Arc::clone(&vault_dir);
            let cfg2 = Arc::clone(&cfg);
            tokio::spawn(async move {
                loop {
                    sleep_until_next_local_hour(hour).await;
                    eprintln!("[scheduler] generating daily brief");
                    run_brief(store2.as_deref(), &llm2, (*vault_dir2).as_ref(), &cfg2).await;
                }
            });
        }

        let mut sync_ticker = tokio::time::interval(sync_interval);
        sync_ticker.tick().await; // the first tick is immediate — discard it (already ran above)
        loop {
            sync_ticker.tick().await;
            {
                let _guard = sync_lock.lock().await;
                if !sync_disabled {
                    eprintln!("[scheduler] periodic sync");
                    run_sync(store_ref, &llm, (*vault_dir).as_ref(), &cfg).await;
                }

                // Auto-compact at the next sync after the compact interval has passed.
                // This keeps maintenance aligned with write load rather than running on a fixed clock.
                let mut last = last_compact.lock().await;
                if !compact_disabled && last.is_none_or(|t| t.elapsed() >= compact_interval) {
                    // Only a run that finished resets the window. Stamping the clock on failure
                    // made a compact that never once succeeded look like one on schedule.
                    if run_compact(store_ref, &compact_failure).await {
                        *last = Some(Instant::now());
                    }
                }
            }
        }
    });
}
