//! HTTP handlers for the ohmyboring axum API.
//!
//! Cross-reference: design decision D3 (write door gated / read door open).
use std::sync::Arc;
use std::time::Instant;
use std::time::SystemTime;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::serve::owner;
use crate::serve::search_route;
use crate::serve::split_settle;

use crate::ask;
use crate::audit;
use crate::graph;
use std::path::PathBuf;

use crate::config::RecallRanking;
use crate::llm::Llm;
use crate::pg_detail::{Staged, stage};
use crate::retrieve::{self, Ranking};
use crate::serve::{
    AppError, AppState, AskReq, AskResp, CompactResp, EventIngestResp, EventLogEntry, EventLogReq,
    EventLogResp, GraphReq, GraphResp, HealthResp, MCP_MAX_RESULTS, MCP_MAX_TOKENS, ProjectsResp,
    QueryLogEntry, QueryLogReq, QueryLogResp, RecallLabelEntry, RecallLabelJudgeStats,
    RecallLabelReq, RecallLabelStatsResp, RecallLabelsReq, RecallLabelsResp, RecurrencesReq,
    RecurrencesResp, RelatedNote, SearchHit, StalledReq, SyncResp, SyncState, count_wiki_notes,
    recurrences_days, recurrences_limit, register_limit, spawn_query_log, vector_disabled,
};
use crate::store::{EventLogFilter, Hit, LoggedHit, Store};
use crate::vector::VectorIndex;
use std::collections::HashSet;

const EVENT_LOG_MAX_LIMIT: i64 = 1000;
const EVENT_INGEST_MAX_BATCH: usize = 100;
/// Same cap `ask` uses for graph context — enough of an older note to recognise the thread.
const RELATED_SNIPPET_CHARS: usize = 1200;
/// /search is 2: score-1 related were used 1/1,300 (C-RELATED0, 10-27). The briefing keeps 1 for its old reason.
const SEARCH_RELATED_MIN_SHARED: i64 = 2;
const EVENT_QUERY_CHARS: usize = 200;
static RECORD_SLOT: Semaphore = Semaphore::const_new(1);

pub(crate) async fn health(State(state): State<AppState>) -> Json<HealthResp> {
    // Non-blocking: try_lock reveals whether a sync is mid-flight without ever waiting on it. The
    // momentary guard is dropped at the end of the expression, so this never blocks a real sync.
    let sync = if state.sync_lock.try_lock().is_ok() {
        SyncState::Idle
    } else {
        SyncState::Running
    };
    let (db_healthy, status) = state.check_db_health().await;
    Json(HealthResp {
        status,
        vector: state.store.is_some(),
        sync,
        corpus_count: state.wiki_dir().as_deref().and_then(count_wiki_notes),
        db_healthy,
        build_sha: crate::serve::build_sha(),
        compact_failure: state.compact_failure.lock().await.clone(),
    })
}

pub(crate) async fn handle_ask(
    State(s): State<AppState>,
    Json(req): Json<AskReq>,
) -> Result<Json<AskResp>, AppError> {
    let started = Instant::now();
    // vector on → synthesize from vector+graph retrieval. off → synthesize from direct vault/wiki reads.
    let project = req.project.as_deref();
    let since_hours = req.since_hours;
    let out = if let Some(store) = s.store.as_ref() {
        ask::answer(store, &s.llm, &req.question, &[], project, since_hours).await?
    } else {
        ask::answer_wiki(
            &s.llm,
            s.wiki_dir().as_deref(),
            &req.question,
            project,
            since_hours,
        )
        .await?
    };
    spawn_query_log(
        s.store.clone(),
        "ask",
        req.question,
        LoggedHit::without_distances(out.sources.clone()),
        out.sources.clone(),
        out.answer.chars().take(280).collect(),
        started.elapsed(),
    );
    Ok(Json(AskResp {
        answer: out.answer,
        sources: out.sources,
        injected_claims: Vec::new(),
    }))
}

/// Today's brief note, split back into answer and sources, when the scheduler has already written
/// it. Returns None whenever anything is missing or unreadable -- a brief that cannot be read is
/// not an empty brief, and the caller generates one instead of serving nothing.
pub(crate) fn todays_brief_note(vault_dir: Option<&PathBuf>) -> Option<(String, Vec<String>)> {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let path = vault_dir?
        .join("wiki")
        .join(format!("daily-brief-{today}.md"));
    let raw = std::fs::read_to_string(path).ok()?;
    let body = raw.split("\n---\n").nth(1)?.trim().to_owned();
    if body.is_empty() {
        return None;
    }
    let head = raw.split("\n---\n").next().unwrap_or_default();
    let mut sources = Vec::new();
    let mut in_sources = false;
    for line in head.lines() {
        if line.starts_with("brief_sources:") {
            in_sources = true;
        } else if let Some(item) = line.strip_prefix("  - ") {
            if in_sources {
                sources.push(item.trim().to_owned());
            }
        } else if !line.starts_with(' ') {
            in_sources = false;
        }
    }
    Some((body, sources))
}

/// Recency-first briefing — no question (recency retrieval). Called by the cron morning briefing.
/// Recency (updated_at) ordering depends on pgvector → rejected if `BORING_VECTOR=off`.
pub(crate) async fn handle_brief(State(s): State<AppState>) -> Result<Json<AskResp>, AppError> {
    let started = Instant::now();
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    // The scheduler writes today's brief into the vault at BORING_BRIEF_HOUR and the cron asks for
    // one a minute later, so the same input was being sent through the model twice every morning
    // (vault note 08:00, cron output 08:01, both from `ask::brief`). The note is the day's brief;
    // serve it rather than paying to write it again. A day with no note still generates, which is
    // what happens when the engine was down at that hour or when someone asks off-schedule.
    if let Some((answer, sources)) = todays_brief_note(s.vault_dir.as_ref().as_ref()) {
        // Logged like any other brief. `query_log` records that the endpoint was called and what
        // came back, not that a model ran -- and it is the only trace this channel leaves, so
        // skipping it here would have flattened a 163-row series to nothing from the first day
        // the cache started working, which reads as a channel nobody uses.
        spawn_query_log(
            s.store.clone(),
            "brief",
            String::new(),
            LoggedHit::without_distances(sources.clone()),
            sources.clone(),
            answer.chars().take(280).collect(),
            started.elapsed(),
        );
        return Ok(Json(AskResp {
            answer,
            sources,
            injected_claims: Vec::new(),
        }));
    }
    let (out, injected_claims) = ask::brief(store, &s.llm, &[], s.cfg.note_lang.as_str()).await?;
    spawn_query_log(
        s.store.clone(),
        "brief",
        String::new(),
        LoggedHit::without_distances(out.sources.clone()),
        out.sources.clone(),
        out.answer.chars().take(280).collect(),
        started.elapsed(),
    );
    Ok(Json(AskResp {
        answer: out.answer,
        sources: out.sources,
        injected_claims,
    }))
}

/// Weekly briefing — last 7 days, grouped by project.
pub(crate) async fn handle_weekly(
    State(s): State<AppState>,
    Json(_req): Json<crate::serve::WeeklyReq>,
) -> Result<Json<AskResp>, AppError> {
    let started = Instant::now();
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let out = ask::weekly_brief(store, &s.llm, &[], s.cfg.note_lang.as_str()).await?;
    spawn_query_log(
        s.store.clone(),
        "weekly",
        String::new(),
        LoggedHit::without_distances(out.sources.clone()),
        out.sources.clone(),
        out.answer.chars().take(280).collect(),
        started.elapsed(),
    );
    Ok(Json(AskResp {
        answer: out.answer,
        sources: out.sources,
        injected_claims: Vec::new(),
    }))
}

/// Project status — last 30 days for a single project.
pub(crate) async fn handle_project_status(
    State(s): State<AppState>,
    crate::serve::RegisterJson(req): crate::serve::RegisterJson<crate::serve::StatusReq>,
) -> Result<Json<AskResp>, AppError> {
    let started = Instant::now();
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let out =
        ask::project_status(store, &s.llm, &req.project, &[], s.cfg.note_lang.as_str()).await?;
    spawn_query_log(
        s.store.clone(),
        "status",
        req.project.clone(),
        LoggedHit::without_distances(out.sources.clone()),
        out.sources.clone(),
        out.answer.chars().take(280).collect(),
        started.elapsed(),
    );
    Ok(Json(AskResp {
        answer: out.answer,
        sources: out.sources,
        injected_claims: Vec::new(),
    }))
}

/// Decision register — recent decision claims.
pub(crate) async fn handle_decisions(
    State(s): State<AppState>,
    crate::serve::RegisterJson(req): crate::serve::RegisterJson<crate::serve::DecisionsReq>,
) -> Result<Json<Value>, AppError> {
    let started = Instant::now();
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let limit = register_limit(req.limit.as_ref()).map_err(AppError::bad_request)?;
    let out = ask::decision_register(
        store,
        req.project.as_deref(),
        &s.cfg.origins_excluded_by_policy(),
        limit,
    )
    .await?;
    spawn_query_log(
        s.store.clone(),
        "decisions",
        req.project.clone().unwrap_or_default(),
        LoggedHit::without_distances(out.sources.clone()),
        out.sources.clone(),
        out.answer.chars().take(280).collect(),
        started.elapsed(),
    );
    Ok(Json(crate::serve::mcp::register_json(&out)))
}

/// Risk register — recent risk/assumption/blocked claims.
pub(crate) async fn handle_risks(
    State(s): State<AppState>,
    crate::serve::RegisterJson(req): crate::serve::RegisterJson<crate::serve::RisksReq>,
) -> Result<Json<Value>, AppError> {
    let started = Instant::now();
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let limit = register_limit(req.limit.as_ref()).map_err(AppError::bad_request)?;
    let out = ask::risk_register(
        store,
        req.project.as_deref(),
        &s.cfg.origins_excluded_by_policy(),
        limit,
    )
    .await?;
    spawn_query_log(
        s.store.clone(),
        "risks",
        req.project.clone().unwrap_or_default(),
        LoggedHit::without_distances(out.sources.clone()),
        out.sources.clone(),
        out.answer.chars().take(280).collect(),
        started.elapsed(),
    );
    Ok(Json(crate::serve::mcp::register_json(&out)))
}

/// Next-action register — recent `next` claims plus active `blocked` claims.
pub(crate) async fn handle_next_actions(
    State(s): State<AppState>,
    crate::serve::RegisterJson(req): crate::serve::RegisterJson<crate::serve::NextActionsReq>,
) -> Result<Json<Value>, AppError> {
    let started = Instant::now();
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let limit = register_limit(req.limit.as_ref()).map_err(AppError::bad_request)?;
    let out = ask::next_action_register(
        store,
        req.project.as_deref(),
        &s.cfg.origins_excluded_by_policy(),
        limit,
    )
    .await?;
    spawn_query_log(
        s.store.clone(),
        "next_actions",
        req.project.clone().unwrap_or_default(),
        LoggedHit::without_distances(out.sources.clone()),
        out.sources.clone(),
        out.answer.chars().take(280).collect(),
        started.elapsed(),
    );
    Ok(Json(crate::serve::mcp::register_json(&out)))
}

/// Stalled register — `next`/`blocked` claims older than N days (default 7).
pub(crate) async fn handle_stalled(
    State(s): State<AppState>,
    crate::serve::RegisterJson(req): crate::serve::RegisterJson<StalledReq>,
) -> Result<Json<AskResp>, AppError> {
    let started = Instant::now();
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let limit = register_limit(req.limit.as_ref()).map_err(AppError::bad_request)?;
    let out = ask::stalled_register(
        store,
        req.project.as_deref(),
        &s.cfg.origins_excluded_by_policy(),
        req.older_than_days.unwrap_or(7),
        limit,
    )
    .await?;
    spawn_query_log(
        s.store.clone(),
        "stalled",
        req.project.clone().unwrap_or_default(),
        LoggedHit::without_distances(out.sources.clone()),
        out.sources.clone(),
        out.answer.chars().take(280).collect(),
        started.elapsed(),
    );
    Ok(Json(AskResp {
        answer: out.answer,
        sources: out.sources,
        injected_claims: Vec::new(),
    }))
}

/// Recurrence register — recent risk/blocked claims whose value restates an older one's
/// from a different note ("the same mistake again"). Rows only, no LLM.
pub(crate) async fn handle_recurrences(
    State(s): State<AppState>,
    crate::serve::RegisterJson(req): crate::serve::RegisterJson<RecurrencesReq>,
) -> Result<Json<RecurrencesResp>, AppError> {
    let started = Instant::now();
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let days = recurrences_days(req.days);
    let limit = recurrences_limit(req.limit);
    let rows = store
        .recurrences(days, req.project.as_deref(), limit)
        .await?;
    spawn_query_log(
        s.store.clone(),
        "recurrences",
        req.project.clone().unwrap_or_default(),
        Vec::new(),
        Vec::new(),
        format!("{} recurrence rows", rows.len()),
        started.elapsed(),
    );
    Ok(Json(RecurrencesResp {
        rows,
        days,
        max_distance: crate::store::RECURRENCE_MAX_DISTANCE,
        min_days_apart: crate::store::RECURRENCE_MIN_DAYS_APART,
    }))
}

/// Structured context card for agent session start — decisions/risks/facts/glossary as claim lists.
/// Uses recency ordering (no vector search), so it works when BORING_VECTOR=off.
pub(crate) async fn handle_context(
    State(s): State<AppState>,
    crate::serve::RegisterJson(req): crate::serve::RegisterJson<crate::serve::ContextReq>,
) -> Result<Json<ask::ContextCard>, AppError> {
    // Context can be served from the vault even when the vector backend is off, because it only
    // needs current claims by recency. Fall back to an empty card if no store is available.
    let card = if let Some(store) = s.store.as_ref() {
        ask::context_card(
            store,
            req.project.as_deref(),
            &req.exclude_origins,
            req.max_items.clamp(1, 20),
            s.cfg.note_lang.as_str(),
        )
        .await?
    } else {
        ask::ContextCard {
            decisions: vec![],
            risks: vec![],
            facts: vec![],
            glossary: vec![],
            language: s.cfg.note_lang.as_str().to_owned(),
        }
    };
    Ok(Json(card))
}

/// Consumption counts beside every hit — `used`/`contested` edges and `superseded_by` (the newer
/// docs that declared themselves the replacement) and `said_by_owner`, three grouped queries for
/// the whole response, never one per hit.
async fn attach_consumption(store: &Store, hits: &mut [SearchHit]) -> Result<(), Staged> {
    let paths: Vec<String> = hits.iter().map(|h| h.source_path.clone()).collect();
    let counts = store
        .consumption_counts(&paths)
        .await
        .map_err(stage("consumption"))?;
    let said = store
        .said_by_owner_counts(&paths)
        .await
        .map_err(stage("said_by_owner"))?;
    let superseded = store
        .superseded_by(&paths)
        .await
        .map_err(stage("superseded_by"))?;
    for hit in hits.iter_mut() {
        let c = counts.get(&hit.source_path).copied().unwrap_or_default();
        hit.used_count = c.used;
        hit.contested_count = c.contested;
        hit.said_by_owner = said.get(&hit.source_path).copied().unwrap_or_default();
        hit.superseded_by = superseded
            .get(&hit.source_path)
            .cloned()
            .unwrap_or_default();
    }
    Ok(())
}

/// The claims behind each hit, when the caller asked for them (`claims` > 0). One grouped query
/// for the whole response, never one per hit. At `0` — absent or explicit — nothing is attached
/// and no query runs: the response stays byte-identical to what the freeze window measures.
/// No store (wiki-recall fallback): hits keep empty `claims`, no error — same contract as `related`.
async fn attach_claims(
    store: &Store,
    hits: &mut [SearchHit],
    per_hit: u32,
    exclude_origins: &[String],
) -> Result<(), Staged> {
    if per_hit == 0 {
        return Ok(());
    }
    let paths: Vec<String> = hits.iter().map(|h| h.source_path.clone()).collect();
    // /search 도 fact 포함: fact 전용 노트 105개가 claim 줄 0 이던 것(C-DSHAPE2-1, 10-27), wiki-5375 와 같은 이유
    let declared = store
        .declared_claims(&paths, i64::from(per_hit), exclude_origins)
        .await
        .map_err(stage("claims"))?;
    for hit in hits.iter_mut() {
        let rows = declared.get(&hit.source_path);
        hit.claims_total = Some(rows.map_or(0, |r| r.total_matching));
        if let Some(r) = rows {
            hit.claims = r.rows.clone();
        }
    }
    Ok(())
}

/// Everything between "the body parsed and the store exists" and the response rows: retrieval,
/// the per-hit enrichments and the opt-in related walk. Any failure here is a search failure.
async fn search_hits(
    store: &Store,
    s: &AppState,
    req: &crate::serve::SearchReq,
    ranking: Ranking<'_>,
    ranked: &mut Option<Ranked>,
) -> Result<Vec<SearchHit>, String> {
    let failed = |staged| store.door_staged(&staged);
    let (hits, list) = rank_hits(store, &s.llm, req, ranking)
        .await
        .map_err(failed)?;
    *ranked = Some(list);
    enrich_hits(store, s, req, hits).await.map_err(failed)
}

struct Ranked {
    paths: Vec<String>,
    ms: u128,
}

async fn rank_hits(
    store: &Store,
    llm: &Llm,
    req: &crate::serve::SearchReq,
    ranking: Ranking<'_>,
) -> Result<(Vec<Hit>, Ranked), Staged> {
    let max_tokens = req.max_tokens.clamp(1, MCP_MAX_TOKENS);
    let max_chars = max_tokens.saturating_mul(4);
    let started = Instant::now();
    // vector-first: /search is the external accuracy contract (eval gate).
    let hits = retrieve::retrieve_budget_staged(
        store,
        llm,
        &req.query,
        req.max_results.clamp(1, MCP_MAX_RESULTS),
        max_chars,
        &[],
        req.project.as_deref(),
        req.since_hours,
        // /search is the one caller that fails (502 `feedback: …`) when the verdict-count read fails.
        retrieve::FeedbackRead::Strict,
        ranking,
    )
    .await?;
    let ranked = Ranked {
        paths: hits.iter().map(|h| h.source_path.clone()).collect(),
        ms: started.elapsed().as_millis(),
    };
    Ok((hits, ranked))
}

struct Comparison {
    mode: RecallRanking,
    repo: String,
    candidate_served: bool,
}

impl Comparison {
    fn of(mode: RecallRanking, req: &crate::serve::SearchReq) -> Option<Self> {
        let repo = req.repo()?.to_owned();
        let candidate_served = match mode {
            RecallRanking::Record => false,
            RecallRanking::Split => Sha256::digest(req.query.as_bytes())[0].is_multiple_of(2),
            RecallRanking::On => true,
        };
        Some(Self {
            mode,
            repo,
            candidate_served,
        })
    }

    fn served_ranking(&self) -> Ranking<'_> {
        if self.candidate_served {
            Ranking::AnyWordAndRepo(&self.repo)
        } else {
            Ranking::Current
        }
    }

    fn other_ranking(&self) -> Ranking<'_> {
        if self.candidate_served {
            Ranking::Current
        } else {
            Ranking::AnyWordAndRepo(&self.repo)
        }
    }

    fn event(&self, store: &Store, req: &crate::serve::SearchReq, event: &str) -> Value {
        let query = crate::redact::build_secret_re().map_or_else(
            |e| format!("redaction unavailable: {e:#}"),
            |re| crate::redact::redact(re, &req.query),
        );
        json!({
            "component": "recall-ranking",
            "event": event,
            "status": if event == "failed" { "error" } else { "ok" },
            "mode": self.mode.as_str(),
            "served": if self.candidate_served { "candidate" } else { "now" },
            "backend": if store.surreal_client().is_some() { "surreal" } else { "pgvector" },
            "repo": self.repo,
            "max_results": req.max_results.clamp(1, MCP_MAX_RESULTS),
            "query": query.chars().take(EVENT_QUERY_CHARS).collect::<String>(),
        })
    }
}

async fn record_comparison(
    store: Arc<Store>,
    llm: Arc<Llm>,
    req: crate::serve::SearchReq,
    comparison: Comparison,
    served: Ranked,
    slot: Option<SemaphorePermit<'static>>,
) {
    let ranked = rank_hits(&store, &llm, &req, comparison.other_ranking()).await;
    drop(slot);
    let event = match ranked {
        Ok((_, other)) => {
            let (now, candidate) = if comparison.candidate_served {
                (other, served)
            } else {
                (served, other)
            };
            let mut event = comparison.event(&store, &req, "compared");
            event["now"] = json!(now.paths);
            event["candidate"] = json!(candidate.paths);
            event["candidate_ms"] = json!(candidate.ms);
            event
        }
        Err(staged) => {
            let mut event = comparison.event(&store, &req, "failed");
            event["error"] = json!(store.door_staged(&staged));
            let served_key = if comparison.candidate_served {
                "candidate"
            } else {
                "now"
            };
            event[served_key] = json!(served.paths);
            event
        }
    };
    log_comparison(&store, &event).await;
}

async fn log_comparison(store: &Store, event: &Value) {
    if let Err(e) = store.log_event(event).await {
        eprintln!("[recall-ranking] {e:#}");
    }
}

async fn enrich_hits(
    store: &Store,
    s: &AppState,
    req: &crate::serve::SearchReq,
    hits: Vec<Hit>,
) -> Result<Vec<SearchHit>, Staged> {
    let max_results = req.max_results.clamp(1, MCP_MAX_RESULTS);
    let mut mapped: Vec<SearchHit> = hits
        .into_iter()
        .map(|h| SearchHit {
            id: h.id,
            origin: h.origin,
            project: h.project,
            source_path: h.source_path,
            snippet: h.content,
            dist: Some(h.dist),
            dist_kind: Some(h.dist_kind),
            related: Vec::new(),
            superseded_by: Vec::new(),
            used_count: 0,
            contested_count: 0,
            said_by_owner: 0,
            claims: Vec::new(),
            claims_total: None,
            over_ceiling: false,
        })
        .collect();
    // Graph-backed enrichments beside every hit — one grouped query each (consumption counts,
    // and the opt-in claims handover). `claims=0` is the §5-R6 frozen shape: no query runs.
    attach_consumption(store, &mut mapped).await?;
    attach_claims(
        store,
        &mut mapped,
        req.claims(),
        &s.cfg.origins_excluded_by_policy(),
    )
    .await?;
    // Opt-in graph read: beside each of the first `related_heads` hits, the older notes that
    // share a concept with it. The concept walk, not the shared-node walk — measured 2026-09-10,
    // shared nodes between recent notes are almost all `tool:*`, so the node walk links everything
    // to everything.
    let related = req.related();
    if related > 0 {
        let mut seen: HashSet<String> = mapped.iter().map(|h| h.source_path.clone()).collect();
        // `related()` clamps to 0..=3, so the conversion cannot wrap.
        let per_head = i64::try_from(related).unwrap_or(3);
        for hit in mapped.iter_mut().take(req.related_heads(max_results)) {
            for older in store
                .related_by_shared_ground(&hit.source_path, per_head, SEARCH_RELATED_MIN_SHARED)
                .await
                .map_err(stage("related"))?
            {
                if !seen.insert(older.source_path.clone()) {
                    continue;
                }
                hit.related.push(RelatedNote {
                    snippet: older.content.chars().take(RELATED_SNIPPET_CHARS).collect(),
                    source_path: older.source_path,
                });
            }
        }
    }
    Ok(mapped)
}

/// 502 body of the read routes. Field order is the wire order (`error` then `detail`, the door's
/// JSONResponse); `json!` sorts keys, so the order lives in this struct.
#[derive(serde::Serialize)]
struct StoreUnreachable {
    error: &'static str,
    detail: String,
}

impl StoreUnreachable {
    fn of(store: &Store, e: &anyhow::Error) -> Self {
        Self {
            error: "store unreachable",
            detail: store.door_detail(e),
        }
    }
}

/// POST /search — answers like the Python door (`_search`): the body is parsed once at the
/// boundary (400), no store is 503, a failed search or handover is 502, and the query_log row is
/// written before the response and only for a search that fully succeeded.
pub(crate) async fn handle_search(State(s): State<AppState>, body: axum::body::Bytes) -> Response {
    match search_route::parse_search_body(&body) {
        Err(message) => search_route::error_response(StatusCode::BAD_REQUEST, &message),
        Ok(req) => match s.store.as_ref() {
            None => search_route::error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "store not configured",
            ),
            Some(store) => run_search(&s, store, &req).await,
        },
    }
}

async fn run_search(s: &AppState, store: &Arc<Store>, req: &crate::serve::SearchReq) -> Response {
    let started = Instant::now();
    let comparison = Comparison::of(s.cfg.recall_ranking, req);
    let ranking = comparison
        .as_ref()
        .map_or(Ranking::Current, Comparison::served_ranking);
    let mut ranked = None;
    let outcome = search_route::search_flow(
        req.session_id(),
        search_hits(store, s, req, ranking, &mut ranked),
        // Opt-in handover: everything /search just showed is recorded as handed to the session —
        // the write side of the feedback door. A failure fails the request (the door's 502).
        |session, paths| async move {
            let observed_at = chrono::Utc::now().to_rfc3339();
            store
                .handover_in_tx(&session, &observed_at, &paths)
                .await
                .map(|_| ())
                .map_err(|e| store.door_detail(&e))
        },
        |row| write_search_log(store, req, row, started),
    )
    .await;
    match (comparison, ranked, &outcome) {
        (Some(comparison), Some(served), Ok(_)) => {
            let slot = (comparison.mode == RecallRanking::Record)
                .then(|| RECORD_SLOT.try_acquire())
                .transpose();
            if let Ok(slot) = slot {
                tokio::spawn(record_comparison(
                    Arc::clone(store),
                    Arc::clone(&s.llm),
                    req.clone(),
                    comparison,
                    served,
                    slot,
                ));
            } else {
                let event = comparison.event(store, req, "skipped");
                let store = Arc::clone(store);
                tokio::spawn(async move { log_comparison(&store, &event).await });
            }
        }
        (Some(comparison), None, Err(failure)) if comparison.candidate_served => {
            let mut event = comparison.event(store, req, "failed");
            event["error"] = json!(failure.message());
            let store = Arc::clone(store);
            tokio::spawn(async move { log_comparison(&store, &event).await });
        }
        _ => {}
    }
    match outcome {
        Ok(mut hits) => {
            if let Some(max_dist) = req.max_dist {
                search_route::mark_over_ceiling(&mut hits, max_dist);
            }
            search_route::search_ok_response(hits)
        }
        Err(failure) => search_route::error_response(StatusCode::BAD_GATEWAY, &failure.message()),
    }
}

/// The query_log row, awaited before the response. A logging failure is reported on stderr and
/// does not fail the search, the way the door's `_search_log_query` does.
async fn write_search_log(
    store: &Store,
    req: &crate::serve::SearchReq,
    row: search_route::LogRow,
    started: Instant,
) {
    let latency_ms = i32::try_from(started.elapsed().as_millis()).ok();
    if let Err(e) = store
        .log_query(
            "search",
            &req.query,
            &row.hits,
            &[],
            &row.answer_snippet,
            latency_ms,
        )
        .await
    {
        eprintln!("[query_log] {e:#}");
    }
}

/// One `/consumption` request = one transaction: the owner-authored lookup, the bare-verdict
/// `handed_paths` read and the verdict write all run on the same handle. `refused` is filled as
/// soon as it is read so the caller can record the refusal after the handle is released, whether
/// the transaction commits or rolls back. Returns the report and the pairs that were kept.
async fn consume_in_tx(
    store: &crate::store::Store,
    req: &crate::serve::ConsumptionReq,
    standing: owner::Standing,
    judge: Option<&str>,
    refused: &mut Vec<String>,
) -> anyhow::Result<(crate::store::ConsumptionReport, Vec<[String; 2]>)> {
    use crate::store::Store;
    let mut conn = store.conn().await?;
    let tx = conn.transaction().await?;
    let old_paths: Vec<String> = req.supersedes.iter().map(|[_, old]| old.clone()).collect();
    *refused = owner::refused_supersedes(store, &tx, standing, &old_paths).await?;
    let kept_pairs: Vec<[String; 2]> = req
        .supersedes
        .iter()
        .filter(|[_, old]| !refused.contains(old))
        .cloned()
        .collect();
    // A bare verdict applies to everything handed to the session — the engine already knows
    // what was handed; the caller only brings the thumbs-up/down. An unknown session handed
    // nothing: empty verdict list, normal response — not an error.
    let report = match req.verdict() {
        Some(verdict) => {
            let handed = Store::handed_paths(store.doc_lookup(), &tx, &req.session_id).await?;
            let empty: Vec<String> = Vec::new();
            let (used, contested) = if verdict == "used" {
                (&handed, &empty)
            } else {
                (&empty, &handed)
            };
            Store::record_consumption_with(
                store.doc_lookup(),
                &tx,
                &req.session_id,
                &req.observed_at,
                used,
                contested,
                &kept_pairs,
                judge,
            )
            .await?
        }
        None => {
            Store::record_consumption_with(
                store.doc_lookup(),
                &tx,
                &req.session_id,
                &req.observed_at,
                &req.used,
                &req.contested,
                &kept_pairs,
                judge,
            )
            .await?
        }
    };
    tx.commit().await?;
    Ok((report, kept_pairs))
}

pub(crate) async fn handle_consumption(
    State(s): State<AppState>,
    headers: HeaderMap,
    crate::serve::RegisterJson(req): crate::serve::RegisterJson<crate::serve::ConsumptionReq>,
) -> Result<Json<crate::serve::ConsumptionResp>, AppError> {
    let judge = crate::serve::validate_consumption_req(&req)?;
    let caller = owner::Caller::from_headers((*s.owner_token).as_deref(), &headers);
    let standing = owner::standing(caller, judge == Some(crate::frontmatter::Author::Owner))
        .map_err(AppError::bad_request)?;
    let judge = judge.and_then(|j| j.to_judge());
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let mut refused: Vec<String> = Vec::new();
    let outcome = consume_in_tx(store, &req, standing, judge.as_deref(), &mut refused).await;
    // The transaction handle is gone here, committed or rolled back: the refusal event is its
    // own fact and stands either way.
    owner::record_supersede_refusals(Some(store), &refused, "consumption").await;
    let (report, kept_pairs) = outcome?;
    Ok(Json(crate::serve::ConsumptionResp {
        session: format!("session:{}", req.session_id),
        used: report.used,
        contested: report.contested,
        supersedes: report.supersedes,
        unknown: report.unknown,
        refused: req.supersedes.len() - kept_pairs.len(),
    }))
}

pub(crate) async fn handle_handover(
    State(s): State<AppState>,
    crate::serve::RegisterJson(req): crate::serve::RegisterJson<crate::serve::HandoverReq>,
) -> Result<Json<crate::serve::HandoverResp>, AppError> {
    crate::serve::validate_handover_req(&req)?;
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let report = store
        .handover_in_tx(&req.session_id, &req.observed_at, &req.paths)
        .await?;
    Ok(Json(crate::serve::HandoverResp {
        session: format!("session:{}", req.session_id),
        handed: report.handed,
        unknown: report.unknown,
    }))
}

/// The correction door: `remember` over HTTP — same parser, same write path as MCP `remember`
/// (the body JSON is handed over as-is). A note that corrects earlier ones names them in
/// `supersedes`; after the note is written and ingested, each pair becomes a `supersedes` edge
/// from the new note, and the next recall sinks the old note below the new one. Parse errors
/// (-32602) are 400; a failure past the parse is 500.
pub(crate) async fn handle_remember(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Result<Json<crate::serve::RememberResp>, AppError> {
    let caller = owner::Caller::from_headers((*s.owner_token).as_deref(), &headers);
    let remembered = crate::serve::mcp::remember_note(&s, caller, Some(&req))
        .await
        .map_err(|e| {
            if e.code == -32602 {
                AppError::bad_request(e.message)
            } else {
                AppError::from(anyhow::anyhow!(e.message))
            }
        })?;
    Ok(Json(crate::serve::RememberResp {
        source_path: remembered.source_path,
        wiki_id: remembered.wiki_id,
        duplicate: remembered.duplicate,
        supersedes: remembered.supersedes,
        unknown: remembered.unknown,
    }))
}

pub(crate) async fn handle_graph(
    State(s): State<AppState>,
    Json(req): Json<GraphReq>,
) -> Result<Json<GraphResp>, AppError> {
    let started = Instant::now();
    let store = s.store.as_ref().ok_or_else(vector_disabled)?; // graph is pgvector-only
    let out = graph::query(store, &*s.llm, s.wiki_dir().as_deref(), &req.query).await?;
    let hit = if out.hit.is_empty() {
        vec![]
    } else {
        vec![out.hit.clone()]
    };
    spawn_query_log(
        s.store.clone(),
        "graph",
        req.query.clone(),
        LoggedHit::without_distances(hit),
        vec![],
        out.hit.chars().take(200).collect(),
        started.elapsed(),
    );
    let linked_truncated = out.linked_truncated();
    Ok(Json(GraphResp {
        hit: out.hit,
        graph_neighbors: out.graph_neighbors,
        semantic_neighbors: out.semantic_neighbors,
        linked: out.linked,
        linked_total: out.linked_total,
        linked_truncated,
        named_not_found: out.named_not_found,
    }))
}

pub(crate) async fn handle_audit(
    State(s): State<AppState>,
) -> Result<Json<audit::AuditStats>, AppError> {
    let store = s.store.as_ref().ok_or_else(vector_disabled)?; // ingest stats are pgvector-only
    let stats = audit::stats(store, s.cfg.allow_company_origin).await?;
    Ok(Json(stats))
}

/// Recent query/retrieval log — for memory-utility analytics.
pub(crate) async fn handle_query_log(
    State(s): State<AppState>,
    Query(params): Query<QueryLogReq>,
) -> Result<Json<QueryLogResp>, AppError> {
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let limit = params.limit.clamp(1, 1000);
    let rows = store.recent_queries(limit).await?;
    let entries = rows
        .into_iter()
        .map(|r| QueryLogEntry {
            id: r.id,
            created_at: format!("{:?}", r.created_at),
            endpoint: r.endpoint,
            query: r.query,
            hit_paths: r.hit_paths,
            hit_dists: r.hit_dists,
            hit_dist_kinds: r.hit_dist_kinds,
            sources: r.sources,
            answer_snippet: r.answer_snippet,
            latency_ms: r.latency_ms,
        })
        .collect();
    Ok(Json(QueryLogResp { entries }))
}

/// Recent adapter/workflow events stored in Postgres. The payload is OpenTelemetry-shaped
/// (`otel`) while keeping legacy top-level keys for filtering and readability.
pub(crate) async fn handle_events(
    State(s): State<AppState>,
    Query(params): Query<EventLogReq>,
) -> Result<Json<EventLogResp>, AppError> {
    validate_event_since_hours(params.since_hours)?;
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let limit = params.limit.clamp(1, EVENT_LOG_MAX_LIMIT);
    let rows = store
        .recent_events(EventLogFilter {
            limit,
            component: params.component.as_deref(),
            event_name: params.event_name.as_deref(),
            status: params.status.as_deref(),
            run_id: params.run_id.as_deref(),
            workflow: params.workflow.as_deref(),
            since_hours: params.since_hours,
            before_id: params.before_id,
        })
        .await?;
    let entries: Vec<EventLogEntry> = rows
        .into_iter()
        .map(|r| {
            let observed_at = system_time_rfc3339(r.observed_at);
            let severity_text = r.severity_text;
            let event_name = r.event_name;
            let trace_id = r.trace_id;
            let span_id = r.span_id;
            let body = r.body;
            let attributes = r.attributes;
            let resource = r.resource;
            let otel = json!({
                "observed_timestamp": observed_at.clone(),
                "time_unix_nano": r.time_unix_nano,
                "severity_text": severity_text.clone(),
                "severity_number": r.severity_number,
                "body": body.clone(),
                "attributes": attributes.clone(),
                "resource": resource.clone(),
                "trace_id": trace_id.clone(),
                "span_id": span_id.clone(),
                "event_name": event_name.clone(),
            });
            EventLogEntry {
                id: r.id,
                observed_at,
                time_unix_nano: r.time_unix_nano,
                severity_text,
                severity_number: r.severity_number,
                service_name: r.service_name,
                component: r.component,
                event_name,
                status: r.status,
                trace_id,
                span_id,
                run_id: r.run_id,
                session_id: r.session_id,
                workflow: r.workflow,
                workflow_node: r.workflow_node,
                workflow_outcome: r.workflow_outcome,
                body,
                attributes,
                resource,
                otel,
            }
        })
        .collect();
    let maybe_truncated = i64::try_from(entries.len()).unwrap_or(i64::MAX) >= limit;
    Ok(Json(EventLogResp {
        entries,
        limit_applied: limit,
        maybe_truncated,
    }))
}

const RECALL_VERDICTS: [&str; 3] = ["relevant", "irrelevant", "unsure"];
const RECALL_JUDGES: [&str; 2] = ["llm", "human"];

/// Record one judge's verdict on one injected hit. Parse-don't-validate: an unknown judge or
/// verdict is rejected at the boundary rather than stored and later averaged into a metric.
pub(crate) async fn handle_recall_label_record(
    State(s): State<AppState>,
    Json(req): Json<RecallLabelReq>,
) -> Result<Json<Value>, AppError> {
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    if !RECALL_JUDGES.contains(&req.judge.as_str()) {
        return Err(AppError::bad_request(format!(
            "judge must be one of {RECALL_JUDGES:?}, got {:?}",
            req.judge
        )));
    }
    if !RECALL_VERDICTS.contains(&req.verdict.as_str()) {
        return Err(AppError::bad_request(format!(
            "verdict must be one of {RECALL_VERDICTS:?}, got {:?}",
            req.verdict
        )));
    }
    if req.hit_index < 0 {
        return Err(AppError::bad_request("hit_index must be >= 0".to_string()));
    }
    store
        .record_recall_label(
            req.query_log_id,
            req.hit_index,
            &req.judge,
            &req.verdict,
            &req.model,
            &req.note,
        )
        .await?;
    Ok(Json(json!({"recorded": true})))
}

/// Existing labels, newest-first — the sampler reads these to skip what it already judged.
pub(crate) async fn handle_recall_labels(
    State(s): State<AppState>,
    Query(params): Query<RecallLabelsReq>,
) -> Result<Json<RecallLabelsResp>, AppError> {
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let limit = params.limit.clamp(1, 5000);
    let entries = store
        .recent_recall_labels(limit)
        .await?
        .into_iter()
        .map(|r| RecallLabelEntry {
            query_log_id: r.query_log_id,
            hit_index: r.hit_index,
            judge: r.judge,
            verdict: r.verdict,
            model: r.model,
            note: r.note,
        })
        .collect();
    Ok(Json(RecallLabelsResp { entries }))
}

/// Project names — the set the briefing validates its headings against.
///
/// Read-only and unfiltered on purpose: the caller is asking "is this string a project we know",
/// and a filtered answer would make a real project look invented.
async fn project_names_response(s: &AppState) -> Result<Json<ProjectsResp>, AppError> {
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    Ok(Json(ProjectsResp {
        projects: store.project_names().await?,
    }))
}

/// `GET /projects` — same wire as the Python door's `_projects`. The query is parsed once; no
/// `active_days` key keeps the plain name list. With `active_days`: 400 `{error}` (checked before
/// the store), 503 without a store, 502 `{error, detail}` when it can't be reached, else 200.
pub(crate) async fn handle_projects(
    State(s): State<AppState>,
    uri: axum::http::Uri,
) -> axum::response::Response {
    use crate::projects::ProjectsQuery;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    match crate::projects::parse_query(uri.query()) {
        ProjectsQuery::Names => project_names_response(&s).await.into_response(),
        ProjectsQuery::Rejected(message) => {
            (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response()
        }
        ProjectsQuery::ActiveDays(days) => {
            let Some(store) = s.store.as_ref() else {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error": "store not configured"})),
                )
                    .into_response();
            };
            match store.active_project_counts(days).await {
                Ok(rows) => Json(crate::projects::active_payload(rows, days)).into_response(),
                Err(e) => (
                    StatusCode::BAD_GATEWAY,
                    Json(StoreUnreachable::of(store, &e)),
                )
                    .into_response(),
            }
        }
    }
}

/// The owner's standing corrections, grouped for the trigger hook — same wire as the Python
/// door's `GET /rules`: 503 without a store, 502 `{error, detail}` when it can't be reached.
pub(crate) async fn handle_rules(State(s): State<AppState>) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let Some(store) = s.store.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "store not configured"})),
        )
            .into_response();
    };
    match store.rule_rows().await {
        Ok(rows) => Json(crate::rules::group_rules(rows)).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(StoreUnreachable::of(store, &e)),
        )
            .into_response(),
    }
}

/// `POST /rules/match` `{prompt}` — the rules whose triggers fire on the prompt, as
/// `{rules: [{subject, rule, trigger, source_path}]}` in `GET /rules` order. The hook sends the
/// prompt and gets only the firings back (matching is `crate::rules::fired`). 400 for a body
/// that is no JSON object with a string `prompt`; store errors as `GET /rules`.
pub(crate) async fn handle_rules_match(
    State(s): State<AppState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let prompt = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(m)) => m.get("prompt").and_then(Value::as_str).map(str::to_owned),
        _ => None,
    };
    let Some(prompt) = prompt else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "body must be a JSON object with a string prompt"})),
        )
            .into_response();
    };
    let Some(store) = s.store.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "store not configured"})),
        )
            .into_response();
    };
    match store.rule_rows().await {
        Ok(rows) => {
            let all = crate::rules::group_rules(rows).rules;
            Json(json!({"rules": crate::rules::fired(all, &prompt)})).into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(StoreUnreachable::of(store, &e)),
        )
            .into_response(),
    }
}

/// A subject's current claim — same wire as the Python door's `GET /claim-source`: 400 for a
/// blank or NUL-bearing subject (checked before the store), 503 without a store, 502
/// `{error, detail}` when it can't be reached, 404 when no claim is current.
pub(crate) async fn handle_claim_source(
    State(s): State<AppState>,
    uri: axum::http::Uri,
) -> axum::response::Response {
    use crate::claim_source::{SubjectCheck, check_subject, pick_current};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let subject = match check_subject(uri.query()) {
        SubjectCheck::Blank => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "subject query param is required"})),
            )
                .into_response();
        }
        SubjectCheck::Nul => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "subject must not contain NUL"})),
            )
                .into_response();
        }
        SubjectCheck::Valid(subject) => subject,
    };
    let Some(store) = s.store.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "store not configured"})),
        )
            .into_response();
    };
    match store.claim_source_rows(&subject).await {
        Ok(rows) => match pick_current(&subject, rows) {
            Some(found) => Json(found).into_response(),
            None => (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "no current claim for subject"})),
            )
                .into_response(),
        },
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(StoreUnreachable::of(store, &e)),
        )
            .into_response(),
    }
}

/// Every subject's current claim under one predicate — same wire as the Python door's
/// `GET /claim-sources`: 400 for a blank or NUL-bearing predicate (checked before the store),
/// 503 without a store, 502 `{error, detail}` when it can't be reached, 200 even with no rows.
pub(crate) async fn handle_claim_sources(
    State(s): State<AppState>,
    uri: axum::http::Uri,
) -> axum::response::Response {
    use crate::claim_source::{SubjectCheck, check_param, group_current};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let predicate = match check_param(uri.query(), "predicate") {
        SubjectCheck::Blank => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "predicate query param is required"})),
            )
                .into_response();
        }
        SubjectCheck::Nul => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "predicate must not contain NUL"})),
            )
                .into_response();
        }
        SubjectCheck::Valid(predicate) => predicate,
    };
    let Some(store) = s.store.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "store not configured"})),
        )
            .into_response();
    };
    match store.claim_source_list_rows(&predicate).await {
        Ok(rows) => Json(group_current(&predicate, rows)).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(StoreUnreachable::of(store, &e)),
        )
            .into_response(),
    }
}

/// What each current claim of one note replaced: 400 for a blank or NUL-bearing `source`
/// (checked before the store), 503 without a store, 502 `{error, detail}` when it can't be
/// reached, 200 even when the note has no claims.
pub(crate) async fn handle_claim_priors(
    State(s): State<AppState>,
    uri: axum::http::Uri,
) -> axum::response::Response {
    use crate::claim_priors::ClaimPriors;
    use crate::claim_source::{SubjectCheck, check_param};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let source = match check_param(uri.query(), "source") {
        SubjectCheck::Blank => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "source query param is required"})),
            )
                .into_response();
        }
        SubjectCheck::Nul => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "source must not contain NUL"})),
            )
                .into_response();
        }
        SubjectCheck::Valid(source) => source,
    };
    let Some(store) = s.store.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "store not configured"})),
        )
            .into_response();
    };
    match store.claim_priors(&source).await {
        Ok(claims) => Json(ClaimPriors { source, claims }).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(StoreUnreachable::of(store, &e)),
        )
            .into_response(),
    }
}

fn json_response(status: StatusCode, body: Value) -> Response {
    use axum::response::IntoResponse;
    (status, Json(body)).into_response()
}

fn no_store() -> Response {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error": "store not configured"}),
    )
}

fn store_unreachable(e: &anyhow::Error) -> Response {
    json_response(
        StatusCode::BAD_GATEWAY,
        json!({"error": "store unreachable", "detail": format!("{e:#}")}),
    )
}

/// `GET /repairs/split-subjects` — same wire as the Python door: 400 for a bad `limit` (before the
/// store), 503 without a store, 502 `{error, detail}` when it can't be reached, else 200.
pub(crate) async fn handle_split_subjects(
    State(s): State<AppState>,
    uri: axum::http::Uri,
) -> Response {
    use axum::response::IntoResponse;
    let limit = match crate::split_subjects::parse_limit(uri.query()) {
        Ok(limit) => limit,
        Err(message) => return json_response(StatusCode::BAD_REQUEST, json!({"error": message})),
    };
    let Some(store) = s.store.as_ref() else {
        return no_store();
    };
    match store.split_subject_rows().await {
        Ok(rows) => {
            let groups = crate::split_subjects::group_split_subjects(&rows);
            Json(crate::split_subjects::page(groups, limit)).into_response()
        }
        Err(e) => store_unreachable(&e),
    }
}

/// `GET /repairs/split-subjects/samples` — 400 unless 1..=10 non-blank `variant`s, 503 without a
/// store, 502 when it can't be reached. A NUL in a variant is what the Python door crashes on
/// (psycopg refuses the string): its bare 500 text is kept so the bytes stay the same.
pub(crate) async fn handle_split_samples(
    State(s): State<AppState>,
    uri: axum::http::Uri,
) -> Response {
    use crate::split_subjects::{Samples, VARIANT_ERROR, Variants, parse_variants};
    use axum::response::IntoResponse;
    let variants = match parse_variants(uri.query()) {
        Variants::Valid(variants) => variants,
        Variants::WrongCount => {
            return json_response(StatusCode::BAD_REQUEST, json!({"error": VARIANT_ERROR}));
        }
        Variants::Nul => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(
                    axum::http::header::CONTENT_TYPE,
                    "text/plain; charset=utf-8",
                )],
                "Internal Server Error",
            )
                .into_response();
        }
    };
    let Some(store) = s.store.as_ref() else {
        return no_store();
    };
    match store.split_samples(&variants).await {
        Ok(samples) => Json(Samples { samples }).into_response(),
        Err(e) => store_unreachable(&e),
    }
}

/// `POST /repairs/split-subjects` — same wire as the Python door minus what the door adds: 400 for a
/// body that is not JSON or has no usable `subject`, 503 without a store, 404 when no group has
/// that subject, 502 when the store fails, else 202. Only the owner token keeps the owner's own
/// notes in the merge. With `BORING_SPLIT_SETTLE=on` this route also does what the door did around
/// it (`serve::split_settle`): 400 for a bad `row`, the door's six-key 202, the reread queued, the
/// card row settled, and a merge that is refused or outlives its deadline answers 502 and still
/// queues a reread without counts. Off, the `row` is none of the engine's business.
pub(crate) async fn handle_split_merge(
    State(s): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    use axum::response::IntoResponse;
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "body must be JSON"}),
        );
    };
    let subject = match crate::split_subjects::parse_subject(&body) {
        crate::split_subjects::Subject::Missing => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": "subject is required"}),
            );
        }
        crate::split_subjects::Subject::Text(text) => Some(text),
        crate::split_subjects::Subject::NotText => None,
    };
    let settle = s.split_settle.enabled;
    let row = match settle.then(|| crate::split_card::parse_row(&body)) {
        Some(Err(detail)) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": "row must be {channel, card_ts, idx}", "detail": detail}),
            );
        }
        Some(Ok(row)) => row,
        None => None,
    };
    let Some(store) = s.store.as_ref() else {
        return no_store();
    };
    let Some(subject) = subject else {
        return no_group();
    };
    let standing = match owner::Caller::from_headers((*s.owner_token).as_deref(), &headers) {
        owner::Caller::Owner => owner::Standing::Owner,
        owner::Caller::Unverified => owner::Standing::NotOwner,
    };
    if !settle {
        return match store.merge_split_subject(&subject, standing).await {
            Ok(Some(merged)) => (StatusCode::ACCEPTED, Json(merged)).into_response(),
            Ok(None) => no_group(),
            Err(e) => store_unreachable(&e),
        };
    }
    // The merge runs on its own task and only the wait has a deadline: the door's client hung up
    // at `DOOR_TIMEOUT` while the engine's merge ran on and committed, and so does this one.
    let mut merging = tokio::spawn({
        let (store, subject) = (std::sync::Arc::clone(store), subject.clone());
        async move { store.merge_split_subject(&subject, standing).await }
    });
    let finished = tokio::time::timeout(s.split_settle.merge_timeout, &mut merging)
        .await
        .map(|joined| joined.unwrap_or_else(|e| Err(anyhow::anyhow!("merge task ended: {e}"))));
    match finished {
        Ok(Ok(Some(merged))) => {
            let answer = crate::split_subjects::Settled::of(&merged);
            let merge = Merge {
                subject: merged.subject,
                deleted_rows: Some(merged.deleted_rows),
                reread_notes: Some(merged.reread_notes),
                owner_held: merged.owner_held,
            };
            split_settle::after_merge(&s, merge, row);
            (StatusCode::ACCEPTED, Json(answer)).into_response()
        }
        Ok(Ok(None)) => no_group(),
        Ok(Err(e)) => {
            split_settle::after_unanswered(
                &s,
                &subject,
                row,
                &split_settle::Unanswered::StoreFailed,
            );
            store_unreachable(&e)
        }
        Err(_) => {
            split_settle::after_unanswered(&s, &subject, row, &split_settle::Unanswered::TimedOut);
            split_settle::log_late_merge(subject, merging);
            json_response(
                StatusCode::BAD_GATEWAY,
                json!({
                    "error": "engine unreachable",
                    "detail": format!("merge gave no answer in {}s", s.split_settle.merge_timeout.as_secs()),
                }),
            )
        }
    }
}

/// `GET /repairs/concept-variants` — concept names that differ only by an English suffix, grouped,
/// canonical first. Same envelope as split-subjects: `{groups, total_groups}`, `limit` 1..50
/// (default 3), 503 without a store, 502 when it can't be reached.
pub(crate) async fn handle_concept_variants(
    State(s): State<AppState>,
    uri: axum::http::Uri,
) -> Response {
    use axum::response::IntoResponse;
    let limit = match crate::concept_variants::parse_limit(uri.query()) {
        Ok(limit) => limit,
        Err(message) => return json_response(StatusCode::BAD_REQUEST, json!({"error": message})),
    };
    let Some(store) = s.store.as_ref() else {
        return no_store();
    };
    let groups = match crate::concept_variants::read_groups(store).await {
        Ok(groups) => groups,
        Err(e) => return store_unreachable(&e),
    };
    // What the owner's batch button would take right now rides along, so the card can offer it.
    let batch = match crate::concept_variants::plural_batch(store, &groups).await {
        Ok(batch) => batch,
        Err(e) => return store_unreachable(&e),
    };
    // `?plural=exclude`: only the bundles approved one by one (the card's view; a plain read is
    // every bundle, as it always was)
    let groups = if uri
        .query()
        .is_some_and(|q| q.split('&').any(|p| p == "plural=exclude"))
    {
        crate::concept_variants::without_plural_only(groups)
    } else {
        groups
    };
    let mut page = json!(crate::concept_variants::page(groups, limit));
    page["plural_batch"] = json!(batch);
    Json(page).into_response()
}

/// The `canonical` of a concept-variants POST body, or the 400 that answers its absence.
fn parse_canonical(body: &[u8]) -> Result<String, &'static str> {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return Err("body must be JSON");
    };
    match body.get("canonical").and_then(Value::as_str) {
        Some(name) if !name.trim().is_empty() => Ok(name.to_owned()),
        _ => Err("canonical is required"),
    }
}

/// `{"batch": "plural"}`: the owner's one press for every plural-only bundle. `Ok(false)` when the
/// body does not ask for a batch at all.
fn asks_plural_batch(body: &[u8]) -> Result<bool, &'static str> {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return Ok(false);
    };
    match body.get("batch") {
        None => Ok(false),
        Some(_) if body.get("canonical").is_some() => Err("batch and canonical are exclusive"),
        Some(Value::String(kind)) if kind == "plural" => Ok(true),
        Some(_) => Err("batch must be \"plural\""),
    }
}

/// The batch press: 403 unless the owner token is presented (no one else's call may merge
/// bundles it did not pick), 202 `{batch, bundles, merged_bundles, rewritten_notes,
/// reread_notes, owner_held, skipped}`. One `concept_merged` event per bundle that rewrote a note,
/// the singular as `canonical`, so `/revert {canonical}` works on each.
async fn merge_plural_batch(s: &AppState, headers: &HeaderMap) -> Response {
    use axum::response::IntoResponse;
    let owner = matches!(
        owner::Caller::from_headers((*s.owner_token).as_deref(), headers),
        owner::Caller::Owner
    );
    if !owner {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "the batch merge needs the owner door token"}),
        );
    }
    let Some(store) = s.store.as_ref() else {
        return no_store();
    };
    let Some(vault) = (*s.vault_dir).as_ref() else {
        return no_vault();
    };
    let _guard = s.sync_lock.lock().await;
    let groups = match crate::concept_variants::read_groups(store).await {
        Ok(groups) => groups,
        Err(e) => return store_unreachable(&e),
    };
    let report =
        match crate::concept_variants::merge_plural_batch(store, vault, &groups, owner).await {
            Ok(report) => report,
            Err(e) => return store_unreachable(&e),
        };
    let ts = chrono::Utc::now().to_rfc3339();
    let mut merged_bundles = 0;
    for (group, rewritten) in &report.per_bundle {
        let Some(event) = crate::concept_variants::merged_event(
            owner,
            &group.canonical,
            &group.members,
            *rewritten,
            &ts,
        ) else {
            continue;
        };
        merged_bundles += 1;
        if let Err(e) = store.log_event(&event).await {
            eprintln!("[concept-merge] concept_merged event not delivered: {e:#}");
        }
    }
    let answer = json!({
        "batch": "plural",
        "bundles": report.per_bundle.len(),
        "merged_bundles": merged_bundles,
        "rewritten_notes": report.files.rewritten.len(),
        "reread_notes": report.reread,
        "owner_held": report.files.owner_held,
        "skipped": report.files.skipped,
    });
    (StatusCode::ACCEPTED, Json(answer)).into_response()
}

fn no_vault() -> Response {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error": "vault not configured"}),
    )
}

/// `POST /repairs/concept-variants` `{canonical}` — rewrite the `concepts:` of every note that
/// names a non-canonical member of that group (member to canonical, repeats dropped, provenance in
/// `concepts_merged:`), then blank those notes' sha so the next sync reads them again. The graph
/// is never written here. 202 `{canonical, members, rewritten_notes, reread_notes, owner_held,
/// skipped}`; 404 when no group has that canonical, 503 without a store or a vault. An owner's
/// note is held back unless the owner token is presented, as in split-subjects.
pub(crate) async fn handle_concept_merge(
    State(s): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    use axum::response::IntoResponse;
    match asks_plural_batch(&body) {
        Ok(true) => return merge_plural_batch(&s, &headers).await,
        Ok(false) => {}
        Err(message) => return json_response(StatusCode::BAD_REQUEST, json!({"error": message})),
    }
    let canonical = match parse_canonical(&body) {
        Ok(c) => c,
        Err(message) => return json_response(StatusCode::BAD_REQUEST, json!({"error": message})),
    };
    let Some(store) = s.store.as_ref() else {
        return no_store();
    };
    let Some(vault) = (*s.vault_dir).as_ref() else {
        return no_vault();
    };
    let owner = matches!(
        owner::Caller::from_headers((*s.owner_token).as_deref(), &headers),
        owner::Caller::Owner
    );
    let _guard = s.sync_lock.lock().await;
    let groups = match crate::concept_variants::read_groups(store).await {
        Ok(groups) => groups,
        Err(e) => return store_unreachable(&e),
    };
    let Some(group) = crate::concept_variants::find_group(&groups, &canonical) else {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({"error": "no concept-variant group for that canonical"}),
        );
    };
    let paths = match crate::concept_variants::notes_to_rewrite(store, group).await {
        Ok(paths) => paths,
        Err(e) => return store_unreachable(&e),
    };
    let label = group.subject.clone();
    let report = crate::concept_variants::merge_files(vault, &paths, group, &label, owner);
    let reread = match store.concept_variant_blank_sha(&report.rewritten).await {
        Ok(n) => n,
        Err(e) => return store_unreachable(&e),
    };
    // The approval the graph quality line counts: one event per owner merge, written once the
    // notes are rewritten. A write failure is logged, never turned into a failed merge.
    let ts = chrono::Utc::now().to_rfc3339();
    if let Some(event) = crate::concept_variants::merged_event(
        owner,
        &group.canonical,
        &group.members,
        report.rewritten.len(),
        &ts,
    ) && let Err(e) = store.log_event(&event).await
    {
        eprintln!("[concept-merge] concept_merged event not delivered: {e:#}");
    }
    let answer = json!({
        "canonical": group.canonical,
        "members": group.members,
        "rewritten_notes": report.rewritten.len(),
        "reread_notes": reread,
        "owner_held": report.owner_held,
        "skipped": report.skipped,
    });
    (StatusCode::ACCEPTED, Json(answer)).into_response()
}

/// `POST /repairs/concept-variants/revert` `{canonical}` — put back what a merge rewrote, from the
/// `concepts_merged:` provenance the notes carry, and blank their sha. 200 `{canonical,
/// reverted_notes, reread_notes, owner_held, skipped}`.
pub(crate) async fn handle_concept_revert(
    State(s): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    use axum::response::IntoResponse;
    let canonical = match parse_canonical(&body) {
        Ok(c) => c,
        Err(message) => return json_response(StatusCode::BAD_REQUEST, json!({"error": message})),
    };
    let Some(store) = s.store.as_ref() else {
        return no_store();
    };
    let Some(vault) = (*s.vault_dir).as_ref() else {
        return no_vault();
    };
    let owner = matches!(
        owner::Caller::from_headers((*s.owner_token).as_deref(), &headers),
        owner::Caller::Owner
    );
    let _guard = s.sync_lock.lock().await;
    let slug = crate::ingest::slugify(&canonical);
    let report = crate::concept_variants::revert_files(vault, &slug, owner);
    let reread = match store.concept_variant_blank_sha(&report.rewritten).await {
        Ok(n) => n,
        Err(e) => return store_unreachable(&e),
    };
    let answer = json!({
        "canonical": slug,
        "reverted_notes": report.rewritten.len(),
        "reread_notes": reread,
        "owner_held": report.owner_held,
        "skipped": report.skipped,
    });
    (StatusCode::OK, Json(answer)).into_response()
}

/// `POST /gap` — same wire as the Python door: 400 for a body that is no JSON object or fails the
/// gap boundary, 503 without a store, 502 `{error: "gap failed: …"}` when the write fails, else
/// 200 `{gap, kind, handed, unknown}`.
pub(crate) async fn handle_gap(State(s): State<AppState>, body: axum::body::Bytes) -> Response {
    use crate::serve::mcp::{GapFault, record_gap};
    use axum::response::IntoResponse;
    let Ok(Value::Object(arguments)) = serde_json::from_slice::<Value>(&body) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "body must be a JSON object"}),
        );
    };
    match record_gap(&s, &arguments).await {
        Ok(report) => Json(report).into_response(),
        Err(GapFault::Rejected(message)) => {
            json_response(StatusCode::BAD_REQUEST, json!({"error": message}))
        }
        Err(GapFault::NoStore) => no_store(),
        Err(GapFault::Failed(message)) => {
            json_response(StatusCode::BAD_GATEWAY, json!({"error": message}))
        }
    }
}

use crate::split_reread::{Merge, Outcome};

type Waiting = (Merge, tokio::sync::oneshot::Sender<Outcome>);

struct RereadQueue {
    waiting: Vec<Waiting>,
    running: bool,
}

/// One reread runs at a time: `/sync` is a whole-vault pass, and three overlapping ones timed out
/// two of themselves (2026-09-30 08:04). A merge that lands while it runs waits here; the worker
/// then runs once more, which covers every merge queued meanwhile. Process-wide because the
/// engine is one process and the pass is whole-vault.
static REREAD_QUEUE: std::sync::Mutex<RereadQueue> = std::sync::Mutex::new(RereadQueue {
    waiting: Vec::new(),
    running: false,
});

fn reread_queue() -> std::sync::MutexGuard<'static, RereadQueue> {
    REREAD_QUEUE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Clears `running` however the worker ends, so the next merge can start one.
struct RereadWorkerSlot;

impl Drop for RereadWorkerSlot {
    fn drop(&mut self) {
        reread_queue().running = false;
        #[cfg(test)]
        REREAD_IDLE.notify_waiters();
    }
}

/// Woken when the reread worker ends — tests wait on it so one case's reread does not run on the
/// next case's database.
#[cfg(test)]
static REREAD_IDLE: tokio::sync::Notify = tokio::sync::Notify::const_new();

#[cfg(test)]
pub(super) async fn reread_idle() {
    loop {
        let ended = REREAD_IDLE.notified();
        tokio::pin!(ended);
        ended.as_mut().enable();
        if !reread_queue().running {
            return;
        }
        ended.await;
    }
}

async fn reread_worker(s: AppState) {
    let _slot = RereadWorkerSlot;
    loop {
        let batch = {
            let mut queue = reread_queue();
            if queue.waiting.is_empty() {
                return;
            }
            std::mem::take(&mut queue.waiting)
        };
        let merges: Vec<Merge> = batch.iter().map(|(merge, _)| merge.clone()).collect();
        let reread = {
            let _guard = s.sync_lock.lock().await;
            super::scheduler::do_sync(s.store.as_deref(), &s.llm, (*s.vault_dir).as_ref(), &s.cfg)
                .await
                .map(|_| ())
                .map_err(|e| json!({"error": format!("{e:#}")}))
        };
        let recount = match (&reread, s.store.as_ref()) {
            (Ok(()), Some(store)) => store
                .split_subject_rows()
                .await
                .map_err(|e| json!(format!("{e:#}"))),
            _ => Ok(Vec::new()),
        };
        let outcomes = crate::split_reread::decide(&merges, &reread, recount);
        if let Some(store) = s.store.as_ref() {
            let ts = chrono::Utc::now().to_rfc3339();
            for event in crate::split_reread::events_to_log(&merges, &outcomes, &ts) {
                if let Err(e) = store.log_event(&event).await {
                    eprintln!("[reread] subject_merged event not delivered: {e:#}");
                }
            }
        }
        for ((merge, reply), outcome) in batch.into_iter().zip(outcomes) {
            if let Outcome::Failed { error } = &outcome {
                eprintln!("[reread] after merging {:?} failed: {error}", merge.subject);
            }
            // The caller hung up (door timeout): the merge is reread and counted all the same.
            let _ = reply.send(outcome);
        }
    }
}

/// Put one committed merge on the reread queue (starting the worker when none runs). The answer
/// arrives when the reread that covers it has ended; a caller that drops it still gets the merge
/// reread and counted.
pub(super) fn enqueue_reread(
    s: &AppState,
    merge: Merge,
) -> tokio::sync::oneshot::Receiver<Outcome> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    let start_worker = {
        let mut queue = reread_queue();
        queue.waiting.push((merge, reply));
        !std::mem::replace(&mut queue.running, true)
    };
    if start_worker {
        tokio::spawn(reread_worker(s.clone()));
    }
    answer
}

/// `POST /repairs/split-subjects/reread` — body is one committed merge
/// `{subject, deleted_rows, reread_notes, owner_held}` (counts null when the door never saw the
/// merge's answer). Answers when the reread that covers it has ended: 200
/// `{outcome: done, remaining_variants} | {outcome: pending} | {outcome: failed, error}`.
pub(crate) async fn handle_split_reread(
    State(s): State<AppState>,
    body: axum::body::Bytes,
) -> Response {
    use axum::response::IntoResponse;
    let Ok(merge) = serde_json::from_slice::<Merge>(&body) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "body must be {subject, deleted_rows, reread_notes, owner_held}"}),
        );
    };
    if s.store.is_none() {
        return no_store();
    }
    match enqueue_reread(&s, merge).await {
        Ok(outcome) => (StatusCode::OK, Json(outcome)).into_response(),
        Err(_) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "reread worker ended without an answer"}),
        ),
    }
}

fn no_group() -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        json!({"error": "no split-subject group for that subject"}),
    )
}

/// What the card sessions approved or contested — same wire as the Python door's `GET /approved`:
/// 400 `{error}` for a bad `since_hours` (checked before the store), 503 without a store, 502
/// `{error, detail}` when it can't be reached, else 200. Skipped rows are logged, only counted on the wire.
pub(crate) async fn handle_approved(
    State(s): State<AppState>,
    uri: axum::http::Uri,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let since_hours = match crate::approved::check_since_hours(uri.query()) {
        Ok(hours) => hours,
        Err(message) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response();
        }
    };
    let Some(store) = s.store.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "store not configured"})),
        )
            .into_response();
    };
    match store.approved_edges().await {
        Ok(rows) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX));
            let selection = crate::approved::select_approved(&rows, since_hours, now);
            for item in &selection.skipped {
                eprintln!("[approved] skipped {}: {}", item.session, item.reason);
            }
            Json(selection.payload).into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(StoreUnreachable::of(store, &e)),
        )
            .into_response(),
    }
}

/// Per-judge counts, per-judge precision, and llm/human agreement over hits both decided.
pub(crate) async fn handle_recall_label_stats(
    State(s): State<AppState>,
) -> Result<Json<RecallLabelStatsResp>, AppError> {
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let (per_judge, agreed, compared) = store.recall_label_stats().await?;
    // Counts only. Precision is one division and it belongs in exactly one place — the reporter
    // (`agents/shared/label_core.py::precision`), which also owns the "too small to report" rule.
    // A second definition here is how an empty sample starts rendering as 0%.
    let judges = per_judge
        .into_iter()
        .map(|j| RecallLabelJudgeStats {
            judge: j.judge,
            relevant: j.relevant,
            irrelevant: j.irrelevant,
            unsure: j.unsure,
        })
        .collect();
    Ok(Json(RecallLabelStatsResp {
        judges,
        agreed,
        compared,
    }))
}

/// Store one event or an `{events: [...]}` batch in the local event DB.
pub(crate) async fn handle_event_ingest(
    State(s): State<AppState>,
    Json(req): Json<Value>,
) -> Result<Json<EventIngestResp>, AppError> {
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let events = event_batch(req)?;
    let accepted = events.len();
    for event in events {
        store.log_event(&event).await?;
    }
    Ok(Json(EventIngestResp { accepted }))
}

pub(crate) async fn handle_sync(State(s): State<AppState>) -> Result<Json<SyncResp>, AppError> {
    let _guard = s.sync_lock.lock().await;
    let o = super::scheduler::do_sync(s.store.as_deref(), &s.llm, (*s.vault_dir).as_ref(), &s.cfg)
        .await?;
    Ok(Json(SyncResp {
        ingest_new: o.ingest.new,
        ingest_updated: o.ingest.updated,
        ingest_deleted: o.ingest.deleted,
        ingest_kept_vanished: o.ingest.kept_vanished,
        ingest_skipped: o.ingest.skipped,
        ingest_failed: o.ingest.failed,
        ingest_repaired: o.ingest.repaired,
        ingest_chunks: o.ingest.chunks,
        graph_tools: o.ingest.tools,
        graph_concepts: o.ingest.concepts,
        graph_claims: o.ingest.claims,
        graph_edges: o.ingest.edges,
        total_chunks: o.total_chunks,
        total_edges: o.total_edges,
    }))
}

pub(crate) fn system_time_rfc3339(value: SystemTime) -> String {
    let datetime: chrono::DateTime<chrono::Utc> = value.into();
    datetime.to_rfc3339()
}

fn validate_event_since_hours(since_hours: Option<i32>) -> Result<(), AppError> {
    if since_hours.is_some_and(|hours| hours < 0) {
        return Err(AppError::bad_request("since_hours must be >= 0"));
    }
    Ok(())
}

fn event_batch(req: Value) -> Result<Vec<Value>, AppError> {
    if let Some(items) = req.get("events").and_then(Value::as_array) {
        if items.len() > EVENT_INGEST_MAX_BATCH {
            return Err(AppError::bad_request(format!(
                "events batch too large: max {EVENT_INGEST_MAX_BATCH}"
            )));
        }
        Ok(items.clone())
    } else {
        Ok(vec![req])
    }
}

/// Maintenance compact: VACUUM/ANALYZE + REINDEX + query_log pruning + orphan GC.
pub(crate) async fn handle_compact(
    State(s): State<AppState>,
) -> Result<Json<CompactResp>, AppError> {
    let _guard = s.sync_lock.lock().await;
    let summary = match super::scheduler::do_compact(s.store.as_deref()).await {
        Ok(summary) => {
            *s.compact_failure.lock().await = None;
            summary
        }
        Err(e) => {
            // A hand-run compact is the same event as a scheduled one, and its failure has to
            // land in the same place — otherwise `/health` reads clean while `/compact` 500s.
            let mut slot = s.compact_failure.lock().await;
            *slot = Some(super::CompactFailure::next(
                slot.as_ref(),
                system_time_rfc3339(SystemTime::now()),
                format!("{e:#}"),
            ));
            return Err(e.into());
        }
    };
    *s.last_compact.lock().await = Some(Instant::now());
    Ok(Json(CompactResp {
        vacuum_ms: summary.report.vacuum_ms,
        reindex_ms: summary.report.reindex_ms,
        prune_query_log: summary.report.prune_query_log,
        gc_tool: summary.report.gc_tool,
        gc_concept: summary.report.gc_concept,
        gc_claim_nodes: summary.report.gc_claim_nodes,
        gc_claim_edges: summary.report.gc_claim_edges,
        skipped_lock_timeout: summary.report.skipped_lock_timeout,
        total_ms: summary.total_ms,
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use serde_json::json;

    use super::{EVENT_INGEST_MAX_BATCH, event_batch, validate_event_since_hours};

    #[test]
    fn event_since_hours_rejects_negative_window() {
        let Err(err) = validate_event_since_hours(Some(-1)) else {
            panic!("negative since_hours should fail");
        };
        assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn event_batch_rejects_oversized_batch_without_truncating() {
        let events: Vec<_> = (0..=EVENT_INGEST_MAX_BATCH)
            .map(|i| json!({"event": "x", "i": i}))
            .collect();
        let Err(err) = event_batch(json!({"events": events})) else {
            panic!("oversized batch should fail");
        };
        assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
    }

    /// Build the serialized /search response for one request the way `handle_search` does:
    /// deserialize, attach claims through the same `attach_claims` the handler calls, serialize.
    async fn search_response(store: &super::Store, req_json: &str, path: &str) -> String {
        let req: crate::serve::SearchReq = serde_json::from_str(req_json).unwrap();
        let mut hit = crate::serve::SearchHit {
            id: "1".into(),
            origin: "wiki".into(),
            project: "p".into(),
            source_path: path.into(),
            snippet: "s".into(),
            dist: None,
            dist_kind: None,
            related: vec![],
            superseded_by: vec![],
            used_count: 0,
            contested_count: 0,
            said_by_owner: 0,
            claims: vec![],
            claims_total: None,
            over_ceiling: false,
        };
        super::attach_claims(store, std::slice::from_mut(&mut hit), req.claims(), &[])
            .await
            .unwrap();
        serde_json::to_string(&crate::serve::SearchResp { hits: vec![hit] }).unwrap()
    }

    /// The freeze guard (PRD §5-R6): a /search request with no `claims` field must produce a
    /// response byte-identical to one with `claims=0`, and neither may carry any claim payload.
    /// The seeded note holds a qualifying edge-backed claim, so a flipped default (0 → 1) would
    /// attach it and change the bytes — this test is what protects the measurement window.
    #[tokio::test]
    async fn search_absent_claims_field_is_byte_identical_to_claims_zero() {
        let Some(dsn) = std::env::var("BORING_TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
            return;
        };
        let store = super::Store::open(&dsn, 1024).await.expect("open store");

        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = format!("/vault/wiki/freeze-claims-{ts}.md");
        let subject = format!("freeze-subject-{ts}");
        let predicate = "decision".to_owned();
        let front = crate::frontmatter::FrontMatter {
            origin: "personal".to_owned(),
            project: format!("freeze-project-{ts}"),
            kind: "note".to_owned(),
            source_path: path.clone(),
            title: Some("freeze note".to_owned()),
            tags: vec![],
            ..Default::default()
        };
        store
            .upsert_document(&front, "sha-freeze-claims", std::time::SystemTime::now())
            .await
            .expect("upsert document");
        let embedding = vec![0.0_f32; 1024];
        store
            .upsert_claim(
                &subject,
                &predicate,
                "ship the handover",
                &path,
                std::time::SystemTime::now(),
                &embedding,
                "decision",
                "high",
            )
            .await
            .expect("upsert claim");
        store
            .upsert_claim_node(
                &path,
                &front.project,
                &subject,
                &predicate,
                &crate::frontmatter::Claim {
                    subject: subject.clone(),
                    predicate: predicate.clone(),
                    value: "ship the handover".to_owned(),
                    kind: "decision".to_owned(),
                    confidence: "high".to_owned(),
                    said_by: None,
                },
            )
            .await
            .expect("upsert claim node");

        let without = search_response(&store, r#"{"query":"x"}"#, &path).await;
        let with_zero = search_response(&store, r#"{"query":"x","claims":0}"#, &path).await;
        assert_eq!(
            without, with_zero,
            "absent `claims` and `claims=0` must be the same response"
        );
        assert!(
            !without.contains("\"claims\":") && !without.contains("claims_total"),
            "the frozen response carries no claim payload: {without}"
        );
        assert_fact_only_note_gets_a_claim(&store).await;

        store.delete_document(&path).await.expect("cleanup");
    }

    /// C-DSHAPE2: a note whose only live claim is a `fact` still gets a claim line on /search,
    /// and attaching claims leaves the hit itself (path, id) as it was.
    /// Called from the freeze test below, which already owns the one store a parallel run may
    /// open (two `Store::open` at once deadlock on the schema DDL).
    async fn assert_fact_only_note_gets_a_claim(store: &super::Store) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = format!("/vault/wiki/fact-only-{ts}.md");
        let (subject, predicate) = (format!("fact-subject-{ts}"), "stack".to_owned());
        let front = crate::frontmatter::FrontMatter {
            origin: "personal".to_owned(),
            project: format!("fact-project-{ts}"),
            kind: "note".to_owned(),
            source_path: path.clone(),
            ..Default::default()
        };
        store
            .upsert_document(&front, "sha-fact-only", std::time::SystemTime::now())
            .await
            .expect("upsert document");
        let claim = crate::frontmatter::Claim {
            subject: subject.clone(),
            predicate: predicate.clone(),
            value: "runs on pgvector".to_owned(),
            kind: "fact".to_owned(),
            confidence: "high".to_owned(),
            said_by: None,
        };
        let embedding = vec![0.0_f32; 1024];
        let now = std::time::SystemTime::now();
        store
            .upsert_claim(
                &subject,
                &predicate,
                &claim.value,
                &path,
                now,
                &embedding,
                "fact",
                "high",
            )
            .await
            .expect("upsert claim");
        store
            .upsert_claim_node(&path, &front.project, &subject, &predicate, &claim)
            .await
            .expect("upsert claim node");

        let body = search_response(store, r#"{"query":"x","claims":1}"#, &path).await;
        let resp: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(resp["hits"][0]["source_path"], path.as_str());
        assert_eq!(resp["hits"][0]["claims"][0]["kind"], "fact", "{body}");
        assert_eq!(resp["hits"][0]["claims_total"], 1);

        store.delete_document(&path).await.expect("cleanup");
    }

    /// The cached path replaces a model call, so a parse that is subtly wrong does not fail
    /// loudly -- it serves a different briefing. Frontmatter must not leak into the body, the
    /// sources must come back, and anything unreadable must return None so the caller generates
    /// rather than delivering an empty page.
    #[test]
    fn todays_brief_note_splits_body_from_frontmatter() {
        let dir = std::env::temp_dir().join(format!("brief-note-{}", std::process::id()));
        let wiki = dir.join("wiki");
        std::fs::create_dir_all(&wiki).expect("mkdir");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let path = wiki.join(format!("daily-brief-{today}.md"));

        std::fs::write(
            &path,
            format!(
                "---\ntitle: \"Daily Brief — {today}\"\ntags: [daily-brief]\nbrief_sources:\n  - /vault/wiki/wiki-1.md\n  - /vault/wiki/wiki-2.md\n---\n\n## foodspring-front\n- Next: ship it\n"
            ),
        )
        .expect("write");

        let (body, sources) = super::todays_brief_note(Some(&dir)).expect("note is readable");
        assert!(body.starts_with("## foodspring-front"), "body was {body:?}");
        assert!(
            !body.contains("tags:"),
            "frontmatter leaked into the body: {body:?}"
        );
        assert_eq!(sources, ["/vault/wiki/wiki-1.md", "/vault/wiki/wiki-2.md"]);

        // A list key after the block ends it. Without that, every indented item below --
        // `tags:`, `concepts:`, anything -- is read as a source and the evidence line names
        // files that were never read.
        std::fs::write(
            &path,
            format!(
                "---\nbrief_sources:\n  - /vault/wiki/wiki-1.md\nconcepts:\n  - retrieval\n  - briefing\ndate: {today}\n---\n\nbody\n"
            ),
        )
        .expect("write");
        let (_body, sources) = super::todays_brief_note(Some(&dir)).expect("readable");
        assert_eq!(
            sources,
            ["/vault/wiki/wiki-1.md"],
            "a later list leaked in: {sources:?}"
        );

        // A note with a body but no sources block is still a usable brief.
        std::fs::write(&path, format!("---\ndate: {today}\n---\n\nbody only\n")).expect("w");
        let (body, sources) = super::todays_brief_note(Some(&dir)).expect("still readable");
        assert_eq!(body, "body only");
        assert_eq!(sources, Vec::<String>::new());

        // An empty body is not a brief. Generating one is better than serving a blank page.
        std::fs::write(&path, format!("---\ndate: {today}\n---\n\n")).expect("w");
        assert!(super::todays_brief_note(Some(&dir)).is_none());

        std::fs::remove_file(&path).ok();
        assert!(
            super::todays_brief_note(Some(&dir)).is_none(),
            "missing note"
        );
        assert!(
            super::todays_brief_note(None).is_none(),
            "no vault configured"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct ClosedClaimsReq {
    /// RFC 3339 instants; the window is `[lo, hi)`.
    lo: String,
    hi: String,
}

/// Read-only count of `닫힘:` claims whose `valid_from` is in `[lo, hi)` (what `secretary_daily.py`
/// asked `psql`): `{total, next_decision}`.
pub(crate) async fn handle_closed_claims(
    State(s): State<AppState>,
    Query(req): Query<ClosedClaimsReq>,
) -> Result<Json<Value>, AppError> {
    let parse = |name: &str, raw: &str| {
        chrono::DateTime::parse_from_rfc3339(raw)
            .map(|t| SystemTime::from(t.with_timezone(&chrono::Utc)))
            .map_err(|e| AppError::bad_request(format!("{name} must be RFC 3339: {e}")))
    };
    let (lo, hi) = (parse("lo", &req.lo)?, parse("hi", &req.hi)?);
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let counts = store.closed_claims(lo, hi).await?;
    Ok(Json(
        json!({"total": counts.total, "next_decision": counts.next_decision}),
    ))
}

#[derive(serde::Deserialize)]
pub(crate) struct UptakeEdgesReq {
    session_ids: Vec<String>,
}

/// Read-only graph rows `uptake-by-note.py` joined in SQL: the sessions' `handed` edges with the
/// note's update time, every `supersedes` edge onto a note, and the NULL-time `handed` count.
pub(crate) async fn handle_uptake_edges(
    State(s): State<AppState>,
    Json(req): Json<UptakeEdgesReq>,
) -> Result<Json<Value>, AppError> {
    let store = s.store.as_ref().ok_or_else(vector_disabled)?;
    let edges = store.uptake_edges(&req.session_ids).await?;
    let handed: Vec<Value> = edges
        .handed
        .iter()
        .map(|e| {
            json!({"session_id": e.session_id, "path": e.path,
                   "handed_at": e.handed_at, "updated_at": e.updated_at})
        })
        .collect();
    let superseded: Vec<Value> = edges
        .superseded
        .iter()
        .map(|(path, at)| json!({"path": path, "at": at}))
        .collect();
    Ok(Json(json!({
        "handed": handed, "superseded": superseded,
        "handed_null": edges.handed_null, "handed_total": edges.handed_total,
    })))
}
