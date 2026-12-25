use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use tokio::sync::Mutex;

use anyhow::Result;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::code_index::CodeIndexStore;
use crate::config;
use crate::frontmatter::Author;
use crate::llm::Llm;
use crate::pii;
use crate::store::{LoggedHit, Store};
use crate::wiki_recall;

#[cfg(test)]
mod concept_variants_tests;
#[cfg(test)]
mod events_walk_tests;
#[cfg(test)]
mod gap_tests;
mod http;
mod mcp;
#[cfg(test)]
mod named_recall_tests;
mod note_index;
pub(crate) mod owner;
#[cfg(test)]
mod pg_failure_tests;
#[cfg(test)]
mod register_http_tests;
mod remember_defer;
#[cfg(test)]
mod remember_defer_tests;
mod request_log;
mod scheduler;
mod search_route;
pub(crate) mod split_settle;
#[cfg(test)]
mod split_settle_tests;
#[cfg(test)]
mod split_tests;
#[cfg(test)]
mod surreal_graph_tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DbHealthState {
    Unknown,
    Healthy,
    Unhealthy,
}

impl DbHealthState {
    const fn to_u8(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Healthy => 1,
            Self::Unhealthy => 2,
        }
    }

    const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Healthy,
            2 => Self::Unhealthy,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub(crate) store: Option<Arc<Store>>,
    pub(crate) code_index: Option<Arc<CodeIndexStore>>,
    pub(crate) llm: Arc<Llm>,
    pub(crate) vault_dir: Arc<Option<PathBuf>>,
    pub(crate) pii: Arc<Option<pii::PiiScanner>>,
    pub(crate) cfg: Arc<config::BoringConfig>,
    pub(crate) cfg_path: Arc<Option<PathBuf>>,
    pub(crate) sync_lock: Arc<Mutex<()>>,
    /// Orders remembers so a duplicate check and the note write it guards are one step.
    pub(crate) remember_gate: Arc<Mutex<()>>,
    /// Notes saved while a sync held `sync_lock`, waiting to be indexed.
    pub(crate) deferred: Arc<remember_defer::DeferredNotes>,
    pub(crate) note_index: Arc<note_index::NoteIndex>,
    pub(crate) wiki_index: Arc<std::sync::Mutex<wiki_recall::WikiIndex>>,
    pub(crate) last_compact: Arc<Mutex<Option<std::time::Instant>>>,
    pub(crate) compact_failure: Arc<Mutex<Option<CompactFailure>>>,
    pub(crate) db_healthy_last: Arc<AtomicU8>,
    pub(crate) owner_token: Arc<Option<String>>,
    /// Queues the reread and settles the card row after a split-subjects merge (off by default).
    pub(crate) split_settle: Arc<split_settle::SplitSettle>,
    pub(crate) request_sink: request_log::RequestSink,
}

/// Hand-written: `owner_token` is a secret and `llm`/`store` reach keys and the DSN.
impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("store", &self.store)
            .field("code_index", &self.code_index)
            .field("llm", &self.llm)
            .field(
                "owner_token",
                &self.owner_token.as_ref().as_ref().map(|_| "***"),
            )
            .finish_non_exhaustive()
    }
}

impl AppState {
    pub(crate) fn wiki_dir(&self) -> Option<PathBuf> {
        (*self.vault_dir).as_ref().map(|v| v.join("wiki"))
    }

    /// Every matching wiki note in Python order, uncut — the MCP recall picks its own pool.
    pub(crate) fn wiki_recall_ranked(
        &self,
        query: &str,
        project: Option<&str>,
        since_hours: Option<i32>,
    ) -> Result<Vec<wiki_recall::WikiHit>> {
        let Some(dir) = self.wiki_dir() else {
            return Ok(Vec::new());
        };
        let mut idx = self
            .wiki_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        idx.refresh(&dir)?;
        Ok(idx.search_ranked(query, project, since_hours))
    }

    pub(crate) async fn probe_db_health(&self) -> (Option<bool>, Option<String>) {
        let mut errors = Vec::new();

        if let Some(store) = self.store.as_ref()
            && let Err(error) = store.liveness_probe().await
        {
            errors.push(format!("store: {error:#}"));
        }

        // No ping call exists; `RETURN 1` is the cheapest statement the server answers.
        if let Some(surreal) = self.store.as_ref().and_then(|s| s.surreal_client())
            && let Err(error) = surreal.run("RETURN 1;").await
        {
            errors.push(format!("surreal: {error:#}"));
        }

        if let Some(code_index) = self.code_index.as_ref()
            && let Err(error) = code_index.liveness_probe().await
        {
            errors.push(format!("code_index: {error:#}"));
        }

        if self.store.is_none() && self.code_index.is_none() {
            (None, None)
        } else if errors.is_empty() {
            (Some(true), None)
        } else {
            (Some(false), Some(errors.join("; ")))
        }
    }

    pub(crate) async fn check_db_health(&self) -> (Option<bool>, &'static str) {
        let (db_healthy, error_text) = self.probe_db_health().await;
        let next_state = DbHealthState::from_option(db_healthy);
        let prev_state = DbHealthState::from_u8(
            self.db_healthy_last
                .swap(next_state.to_u8(), Ordering::SeqCst),
        );
        if let Some(log) = transition_log(prev_state, next_state, error_text.as_deref()) {
            eprintln!("{log}");
        }
        let status = if db_healthy == Some(false) {
            "degraded"
        } else {
            "ok"
        };
        (db_healthy, status)
    }
}

impl DbHealthState {
    const fn from_option(value: Option<bool>) -> Self {
        match value {
            Some(true) => Self::Healthy,
            Some(false) => Self::Unhealthy,
            None => Self::Unknown,
        }
    }
}

fn transition_log(prev: DbHealthState, next: DbHealthState, error: Option<&str>) -> Option<String> {
    if prev == next {
        return None;
    }
    match (prev, next) {
        (_, DbHealthState::Unhealthy) => {
            let err = error.unwrap_or("unknown error");
            Some(format!("[health] db degraded: {err}"))
        }
        (DbHealthState::Unhealthy, DbHealthState::Healthy) => {
            Some("[health] db recovered".to_owned())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::{
        Author, CompactFailure, DbHealthState, HealthResp, RecurrencesResp, SyncState,
        recurrences_days, recurrences_limit, register_limit, transition_log,
    };
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    #[tokio::test]
    async fn register_json_missing_field_is_422_with_json_body() {
        use axum::extract::FromRequest;
        let req = axum::extract::Request::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from("{}"))
            .unwrap();
        let Err(err) = super::RegisterJson::<super::StatusReq>::from_request(req, &()).await else {
            panic!("body without project should be rejected");
        };
        let res = err.into_response();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], br#"{"error":"unprocessable entity"}"#);
    }

    #[tokio::test]
    async fn register_routes_reject_bad_json_with_422_json_body() {
        use tower::ServiceExt;
        let cfg = crate::config::BoringConfig::default();
        let state = super::AppState {
            store: None,
            code_index: None,
            llm: std::sync::Arc::new(crate::llm::Llm::from_config(&cfg)),
            vault_dir: std::sync::Arc::new(None),
            pii: std::sync::Arc::new(None),
            cfg: std::sync::Arc::new(cfg),
            cfg_path: std::sync::Arc::new(None),
            sync_lock: std::sync::Arc::default(),
            remember_gate: std::sync::Arc::default(),
            deferred: std::sync::Arc::default(),
            note_index: std::sync::Arc::default(),
            wiki_index: std::sync::Arc::default(),
            last_compact: std::sync::Arc::default(),
            compact_failure: std::sync::Arc::default(),
            db_healthy_last: std::sync::Arc::default(),
            owner_token: std::sync::Arc::new(None),
            split_settle: std::sync::Arc::default(),
            request_sink: crate::serve::request_log::RequestSink::default(),
        };
        let router = super::build_router(state);
        let paths = [
            "/status",
            "/decisions",
            "/risks",
            "/next_actions",
            "/stalled",
            "/recurrences",
            "/context",
            "/consumption",
            "/handover",
        ];
        for path in paths {
            let req = axum::extract::Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(axum::body::Body::from("{"))
                .unwrap();
            let res = router.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY, "{path}");
            let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
            assert_eq!(&body[..], br#"{"error":"unprocessable entity"}"#, "{path}");
        }
    }
    #[tokio::test]
    async fn rules_without_store_is_503_with_python_body() {
        use tower::ServiceExt;
        let cfg = crate::config::BoringConfig::default();
        let state = super::AppState {
            store: None,
            code_index: None,
            llm: std::sync::Arc::new(crate::llm::Llm::from_config(&cfg)),
            vault_dir: std::sync::Arc::new(None),
            pii: std::sync::Arc::new(None),
            cfg: std::sync::Arc::new(cfg),
            cfg_path: std::sync::Arc::new(None),
            sync_lock: std::sync::Arc::default(),
            remember_gate: std::sync::Arc::default(),
            deferred: std::sync::Arc::default(),
            note_index: std::sync::Arc::default(),
            wiki_index: std::sync::Arc::default(),
            last_compact: std::sync::Arc::default(),
            compact_failure: std::sync::Arc::default(),
            db_healthy_last: std::sync::Arc::default(),
            owner_token: std::sync::Arc::new(None),
            split_settle: std::sync::Arc::default(),
            request_sink: crate::serve::request_log::RequestSink::default(),
        };
        let req = axum::extract::Request::builder()
            .uri("/rules")
            .body(axum::body::Body::empty())
            .unwrap();
        let res = super::build_router(state).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], br#"{"error":"store not configured"}"#);
    }

    // Expected values: Python door `_claim_source` + Starlette JSONResponse, 2026-10-28.
    // PG paths (200/404/502) are unverified: the Docker VM is down.
    #[tokio::test]
    async fn claim_source_400_and_503_have_python_bodies() {
        use tower::ServiceExt;
        let cfg = crate::config::BoringConfig::default();
        let state = super::AppState {
            store: None,
            code_index: None,
            llm: std::sync::Arc::new(crate::llm::Llm::from_config(&cfg)),
            vault_dir: std::sync::Arc::new(None),
            pii: std::sync::Arc::new(None),
            cfg: std::sync::Arc::new(cfg),
            cfg_path: std::sync::Arc::new(None),
            sync_lock: std::sync::Arc::default(),
            remember_gate: std::sync::Arc::default(),
            deferred: std::sync::Arc::default(),
            note_index: std::sync::Arc::default(),
            wiki_index: std::sync::Arc::default(),
            last_compact: std::sync::Arc::default(),
            compact_failure: std::sync::Arc::default(),
            db_healthy_last: std::sync::Arc::default(),
            owner_token: std::sync::Arc::new(None),
            split_settle: std::sync::Arc::default(),
            request_sink: crate::serve::request_log::RequestSink::default(),
        };
        let router = super::build_router(state);
        let cases: [(&str, StatusCode, &[u8]); 6] = [
            (
                "/claim-source",
                StatusCode::BAD_REQUEST,
                br#"{"error":"subject query param is required"}"#,
            ),
            (
                "/claim-source?subject=%1F",
                StatusCode::BAD_REQUEST,
                br#"{"error":"subject query param is required"}"#,
            ),
            (
                "/claim-source?subject=a&subject=",
                StatusCode::BAD_REQUEST,
                br#"{"error":"subject query param is required"}"#,
            ),
            (
                "/claim-source?subject=a%00b",
                StatusCode::BAD_REQUEST,
                br#"{"error":"subject must not contain NUL"}"#,
            ),
            (
                "/claim-source?subject=%EB%B0%B0%ED%8F%AC",
                StatusCode::SERVICE_UNAVAILABLE,
                br#"{"error":"store not configured"}"#,
            ),
            (
                "/claim-source?subject=x&subject=y",
                StatusCode::SERVICE_UNAVAILABLE,
                br#"{"error":"store not configured"}"#,
            ),
        ];
        for (uri, status, want) in cases {
            let req = axum::extract::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let res = router.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), status, "{uri}");
            let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
            assert_eq!(&body[..], want, "{uri}");
        }
    }

    // Expected values: Python door `_claim_sources` + Starlette JSONResponse, 2026-10-28.
    // PG paths (200/502) are unverified: the Docker VM is down.
    #[tokio::test]
    async fn claim_sources_400_and_503_have_python_bodies() {
        use tower::ServiceExt;
        let cfg = crate::config::BoringConfig::default();
        let state = super::AppState {
            store: None,
            code_index: None,
            llm: std::sync::Arc::new(crate::llm::Llm::from_config(&cfg)),
            vault_dir: std::sync::Arc::new(None),
            pii: std::sync::Arc::new(None),
            cfg: std::sync::Arc::new(cfg),
            cfg_path: std::sync::Arc::new(None),
            sync_lock: std::sync::Arc::default(),
            remember_gate: std::sync::Arc::default(),
            deferred: std::sync::Arc::default(),
            note_index: std::sync::Arc::default(),
            wiki_index: std::sync::Arc::default(),
            last_compact: std::sync::Arc::default(),
            compact_failure: std::sync::Arc::default(),
            db_healthy_last: std::sync::Arc::default(),
            owner_token: std::sync::Arc::new(None),
            split_settle: std::sync::Arc::default(),
            request_sink: crate::serve::request_log::RequestSink::default(),
        };
        let router = super::build_router(state);
        let cases: [(&str, StatusCode, &[u8]); 5] = [
            (
                "/claim-sources",
                StatusCode::BAD_REQUEST,
                br#"{"error":"predicate query param is required"}"#,
            ),
            (
                "/claim-sources?predicate=%1F",
                StatusCode::BAD_REQUEST,
                br#"{"error":"predicate query param is required"}"#,
            ),
            (
                "/claim-sources?predicate=a%00b",
                StatusCode::BAD_REQUEST,
                br#"{"error":"predicate must not contain NUL"}"#,
            ),
            (
                "/claim-sources?predicate=%ED%95%9C+%EA%B8%80%2B%25",
                StatusCode::SERVICE_UNAVAILABLE,
                br#"{"error":"store not configured"}"#,
            ),
            (
                "/claim-sources?subject=x",
                StatusCode::BAD_REQUEST,
                br#"{"error":"predicate query param is required"}"#,
            ),
        ];
        for (uri, status, want) in cases {
            let req = axum::extract::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let res = router.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), status, "{uri}");
            let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
            assert_eq!(&body[..], want, "{uri}");
        }
    }

    // Expected values: Python door `_approved` + Starlette JSONResponse, 2026-10-28.
    // PG paths (200/502) are unverified: the Docker VM is down.
    #[tokio::test]
    async fn approved_400_and_503_have_python_bodies() {
        use tower::ServiceExt;
        let cfg = crate::config::BoringConfig::default();
        let state = super::AppState {
            store: None,
            code_index: None,
            llm: std::sync::Arc::new(crate::llm::Llm::from_config(&cfg)),
            vault_dir: std::sync::Arc::new(None),
            pii: std::sync::Arc::new(None),
            cfg: std::sync::Arc::new(cfg),
            cfg_path: std::sync::Arc::new(None),
            sync_lock: std::sync::Arc::default(),
            remember_gate: std::sync::Arc::default(),
            deferred: std::sync::Arc::default(),
            note_index: std::sync::Arc::default(),
            wiki_index: std::sync::Arc::default(),
            last_compact: std::sync::Arc::default(),
            compact_failure: std::sync::Arc::default(),
            db_healthy_last: std::sync::Arc::default(),
            owner_token: std::sync::Arc::new(None),
            split_settle: std::sync::Arc::default(),
            request_sink: crate::serve::request_log::RequestSink::default(),
        };
        let router = super::build_router(state);
        let bad = br#"{"error":"since_hours must be an integer in [1, 8760]"}"#;
        let no_store = br#"{"error":"store not configured"}"#;
        let cases: [(&str, StatusCode, &[u8]); 8] = [
            ("/approved?since_hours=abc", StatusCode::BAD_REQUEST, bad),
            ("/approved?since_hours=", StatusCode::BAD_REQUEST, bad),
            ("/approved?since_hours=8761", StatusCode::BAD_REQUEST, bad),
            (
                "/approved?since_hours=1&since_hours=0",
                StatusCode::BAD_REQUEST,
                bad,
            ),
            ("/approved", StatusCode::SERVICE_UNAVAILABLE, no_store),
            (
                "/approved?since_hours=%2024%20",
                StatusCode::SERVICE_UNAVAILABLE,
                no_store,
            ),
            (
                "/approved?since_hours=0&since_hours=%EF%BC%92%EF%BC%94",
                StatusCode::SERVICE_UNAVAILABLE,
                no_store,
            ),
            (
                "/approved?other=x",
                StatusCode::SERVICE_UNAVAILABLE,
                no_store,
            ),
        ];
        for (uri, status, want) in cases {
            let req = axum::extract::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let res = router.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), status, "{uri}");
            let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
            assert_eq!(&body[..], want, "{uri}");
        }
    }

    // Expected values: Python door `_projects` via Starlette TestClient with no store configured,
    // 2026-10-28. The names branch (no `active_days`) is the engine's own answer, pinned as it was.
    // PG paths (200/502) are unverified: the Docker VM is down.
    #[tokio::test]
    async fn projects_active_days_400_and_503_have_python_bodies() {
        use tower::ServiceExt;
        let cfg = crate::config::BoringConfig::default();
        let state = super::AppState {
            store: None,
            code_index: None,
            llm: std::sync::Arc::new(crate::llm::Llm::from_config(&cfg)),
            vault_dir: std::sync::Arc::new(None),
            pii: std::sync::Arc::new(None),
            cfg: std::sync::Arc::new(cfg),
            cfg_path: std::sync::Arc::new(None),
            sync_lock: std::sync::Arc::default(),
            remember_gate: std::sync::Arc::default(),
            deferred: std::sync::Arc::default(),
            note_index: std::sync::Arc::default(),
            wiki_index: std::sync::Arc::default(),
            last_compact: std::sync::Arc::default(),
            compact_failure: std::sync::Arc::default(),
            db_healthy_last: std::sync::Arc::default(),
            owner_token: std::sync::Arc::new(None),
            split_settle: std::sync::Arc::default(),
            request_sink: crate::serve::request_log::RequestSink::default(),
        };
        let router = super::build_router(state);
        let int_msg = r#"{"error":"active_days must be an integer 1..365"}"#.to_string();
        let no_store = r#"{"error":"store not configured"}"#.to_string();
        let range = |got: &str| format!(r#"{{"error":"active_days must be 1..365, got {got}"}}"#);
        let bad = StatusCode::BAD_REQUEST;
        let off = StatusCode::SERVICE_UNAVAILABLE;
        let names_off = StatusCode::INTERNAL_SERVER_ERROR;
        let names_msg = r#"{"error":"BORING_VECTOR=off — this feature requires the vector backend (pgvector). Set BORING_VECTOR=on and start Postgres."}"#.to_string();
        let cases: Vec<(String, StatusCode, String)> = vec![
            ("/projects?active_days=14".into(), off, no_store.clone()),
            ("/projects?active_days=%2014".into(), off, no_store.clone()),
            ("/projects?active_days=+14".into(), off, no_store.clone()),
            ("/projects?active_days=%2B14".into(), off, no_store.clone()),
            ("/projects?active_days=1_0".into(), off, no_store.clone()),
            ("/projects?active_days=0".into(), bad, range("0")),
            ("/projects?active_days=366".into(), bad, range("366")),
            ("/projects?active_days=-1".into(), bad, range("-1")),
            ("/projects?active_days=abc".into(), bad, int_msg.clone()),
            ("/projects?active_days=".into(), bad, int_msg.clone()),
            ("/projects?active_days=1.5".into(), bad, int_msg.clone()),
            (
                "/projects?active_days=%EF%BC%91%EF%BC%94".into(),
                off,
                no_store.clone(),
            ),
            (
                format!("/projects?active_days={}", "9".repeat(4301)),
                bad,
                int_msg.clone(),
            ),
            (
                format!("/projects?active_days={}", "1".repeat(4300)),
                bad,
                range(&"1".repeat(4300)),
            ),
            (
                "/projects?active_days=1&active_days=2".into(),
                off,
                no_store.clone(),
            ),
            (
                "/projects?active_days=0&active_days=2".into(),
                off,
                no_store.clone(),
            ),
            (
                "/projects?active_days=2&active_days=0".into(),
                bad,
                range("0"),
            ),
            (
                "/projects?foo=1&active_days=7".into(),
                off,
                no_store.clone(),
            ),
            ("/projects?foo=1".into(), names_off, names_msg.clone()),
            ("/projects".into(), names_off, names_msg),
        ];
        for (uri, status, want) in cases {
            let req = axum::extract::Request::builder()
                .uri(&uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let res = router.clone().oneshot(req).await.unwrap();
            let shown = &uri[..uri.len().min(48)];
            assert_eq!(res.status(), status, "{shown}");
            let body = axum::body::to_bytes(res.into_body(), 1 << 20)
                .await
                .unwrap();
            assert_eq!(&body[..], want.as_bytes(), "{shown}");
        }
    }

    #[test]
    fn recurrences_days_defaults_to_30() {
        assert_eq!(recurrences_days(None), 30);
        assert_eq!(recurrences_days(Some(7)), 7);
    }

    #[test]
    fn recurrences_limit_defaults_and_clamps() {
        assert_eq!(recurrences_limit(None), 10);
        assert_eq!(recurrences_limit(Some(5)), 5);
        assert_eq!(recurrences_limit(Some(50)), 50);
        assert_eq!(recurrences_limit(Some(500)), 50);
        assert_eq!(recurrences_limit(Some(0)), 1);
    }

    #[test]
    fn register_limit_defaults_absent_and_accepts_one_to_max() {
        assert_eq!(register_limit(None), Ok(50));
        assert_eq!(register_limit(Some(&serde_json::json!(1))), Ok(1));
        assert_eq!(register_limit(Some(&serde_json::json!(50))), Ok(50));
    }

    #[test]
    fn register_limit_rejects_out_of_range_and_non_integer() {
        for bad in [
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(51),
            serde_json::json!("5"),
            serde_json::json!(1.5),
        ] {
            let err = register_limit(Some(&bad)).unwrap_err();
            assert_eq!(err, "limit must be an integer in 1..=50", "was {err:?}");
        }
    }

    #[test]
    fn recurrences_response_carries_the_written_numbers() {
        let resp = RecurrencesResp {
            rows: Vec::new(),
            days: recurrences_days(None),
            max_distance: crate::store::RECURRENCE_MAX_DISTANCE,
            min_days_apart: crate::store::RECURRENCE_MIN_DAYS_APART,
        };
        let body = serde_json::to_value(&resp).unwrap();
        assert_eq!(body["days"], 30);
        assert_eq!(body["max_distance"], serde_json::json!(0.2f32));
        assert_eq!(body["min_days_apart"], 3);
    }

    #[test]
    fn same_state_is_silent() {
        assert!(transition_log(DbHealthState::Healthy, DbHealthState::Healthy, None).is_none());
        assert!(
            transition_log(
                DbHealthState::Unhealthy,
                DbHealthState::Unhealthy,
                Some("x")
            )
            .is_none()
        );
        assert!(transition_log(DbHealthState::Unknown, DbHealthState::Unknown, None).is_none());
    }

    #[test]
    fn failure_transition_includes_error_text() {
        let log = transition_log(
            DbHealthState::Healthy,
            DbHealthState::Unhealthy,
            Some("connection closed"),
        )
        .unwrap();
        assert!(log.starts_with("[health] db degraded:"));
        assert!(log.contains("connection closed"));
    }

    #[test]
    fn recovery_transition_is_one_line() {
        let log = transition_log(DbHealthState::Unhealthy, DbHealthState::Healthy, None).unwrap();
        assert_eq!(log, "[health] db recovered");
    }

    #[test]
    fn unknown_to_unhealthy_logs_failure() {
        let log = transition_log(
            DbHealthState::Unknown,
            DbHealthState::Unhealthy,
            Some("cannot connect"),
        )
        .unwrap();
        assert!(log.starts_with("[health] db degraded:"));
        assert!(log.contains("cannot connect"));
    }

    #[test]
    fn consecutive_failures_accumulate_until_a_run_succeeds() {
        let first = CompactFailure::next(None, "2026-09-09T00:00:00Z".into(), "shm".into());
        assert_eq!(first.consecutive, 1);
        let second =
            CompactFailure::next(Some(&first), "2026-09-09T04:00:00Z".into(), "shm".into());
        assert_eq!(second.consecutive, 2, "a second failure is not a first one");
        assert_eq!(
            second.at, "2026-09-09T04:00:00Z",
            "the timestamp is of the latest attempt, not the first"
        );
        let capped = CompactFailure::next(
            Some(&CompactFailure {
                at: String::new(),
                consecutive: u32::MAX,
                error: String::new(),
            }),
            String::new(),
            String::new(),
        );
        assert_eq!(
            capped.consecutive,
            u32::MAX,
            "saturates rather than wrapping to 0"
        );
    }

    #[test]
    fn health_omits_the_failure_once_a_compact_succeeds() {
        let mut resp = HealthResp {
            status: "ok",
            vector: true,
            sync: SyncState::Idle,
            corpus_count: None,
            db_healthy: None,
            build_sha: None,
            compact_failure: Some(CompactFailure::next(
                None,
                "2026-09-09T00:00:00Z".into(),
                "boom".into(),
            )),
        };
        let failing = serde_json::to_string(&resp).unwrap();
        assert!(failing.contains("compact_failure"), "was {failing}");
        resp.compact_failure = None;
        let healthy = serde_json::to_string(&resp).unwrap();
        assert!(
            !healthy.contains("compact_failure"),
            "a healthy engine's /health must read exactly as it did before: {healthy}"
        );
    }

    #[test]
    fn unknown_to_healthy_is_silent_at_startup() {
        assert!(transition_log(DbHealthState::Unknown, DbHealthState::Healthy, None).is_none());
    }

    #[test]
    fn search_req_defaults_to_todays_shape_and_clamps_related() {
        let req: super::SearchReq = serde_json::from_str(r#"{"query":"x"}"#).unwrap();
        assert_eq!(
            req.related, 0,
            "absent means today's behaviour, byte-for-byte"
        );
        assert_eq!(req.related_heads, 2);

        let req: super::SearchReq = serde_json::from_str(r#"{"query":"x","related":9}"#).unwrap();
        assert_eq!(req.related(), 3, "the walk per hit is capped");
        assert_eq!(
            req.related_heads(usize::MAX),
            2,
            "the default head count is within range, untouched"
        );
        let req: super::SearchReq =
            serde_json::from_str(r#"{"query":"x","related_heads":99}"#).unwrap();
        assert_eq!(req.related_heads(5), 5, "cannot exceed max_results");
    }

    #[test]
    fn search_req_claims_defaults_to_zero_and_clamps() {
        let absent: super::SearchReq = serde_json::from_str(r#"{"query":"x"}"#).unwrap();
        let zero: super::SearchReq = serde_json::from_str(r#"{"query":"x","claims":0}"#).unwrap();
        assert_eq!(
            absent.claims(),
            0,
            "absent means no claims, like explicit 0"
        );
        assert_eq!(zero.claims(), 0);
        let req: super::SearchReq = serde_json::from_str(r#"{"query":"x","claims":99}"#).unwrap();
        assert_eq!(
            req.claims(),
            super::SEARCH_MAX_CLAIMS,
            "the per-hit handover is capped"
        );
    }

    #[test]
    fn search_hit_omits_claims_keys_until_claims_attached() {
        let mut hit = super::SearchHit {
            id: "1".into(),
            origin: "wiki".into(),
            project: "p".into(),
            source_path: "a.md".into(),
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
        let json = serde_json::to_string(&hit).unwrap();
        assert!(
            !json.contains("claims"),
            "callers that did not ask see no claims keys: {json}"
        );
        hit.claims_total = Some(1);
        hit.claims.push(crate::store::RegisterRow::new(
            "subject".into(),
            "decision".into(),
            "value".into(),
            "decision".into(),
            "high".into(),
            std::time::SystemTime::UNIX_EPOCH,
            "p".into(),
        ));
        let json = serde_json::to_string(&hit).unwrap();
        assert!(
            json.contains("\"claims_total\":1") && json.contains("\"claims\":"),
            "was {json}"
        );
        assert!(
            json.contains("\"node_id\":\"claim:subject:decision\""),
            "the canonical node id rides along: {json}"
        );
    }

    #[test]
    fn search_hit_omits_related_key_until_one_is_attached() {
        let mut hit = super::SearchHit {
            id: "1".into(),
            origin: "wiki".into(),
            project: "p".into(),
            source_path: "a.md".into(),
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
        let json = serde_json::to_string(&hit).unwrap();
        assert!(
            !json.contains("related"),
            "callers that did not ask see no new key: {json}"
        );
        hit.related.push(super::RelatedNote {
            source_path: "b.md".into(),
            snippet: "older".into(),
        });
        let json = serde_json::to_string(&hit).unwrap();
        assert!(json.contains("\"related\":"), "was {json}");
    }

    #[test]
    fn search_hit_omits_superseded_by_key_until_one_exists() {
        let mut hit = super::SearchHit {
            id: "1".into(),
            origin: "wiki".into(),
            project: "p".into(),
            source_path: "a.md".into(),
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
        let json = serde_json::to_string(&hit).unwrap();
        assert!(
            !json.contains("superseded_by"),
            "callers see no new key until a replacement exists: {json}"
        );
        hit.superseded_by.push("/w/b.md".into());
        let json = serde_json::to_string(&hit).unwrap();
        assert!(
            json.contains("\"superseded_by\":[\"/w/b.md\"]"),
            "was {json}"
        );
    }

    #[test]
    fn search_hit_always_carries_consumption_counts() {
        let hit = super::SearchHit {
            id: "1".into(),
            origin: "wiki".into(),
            project: "p".into(),
            source_path: "a.md".into(),
            snippet: "s".into(),
            dist: None,
            dist_kind: None,
            related: vec![],
            superseded_by: vec![],
            used_count: 3,
            contested_count: 1,
            said_by_owner: 0,
            claims: vec![],
            claims_total: None,
            over_ceiling: false,
        };
        let json = serde_json::to_value(&hit).unwrap();
        assert_eq!(json["used_count"], serde_json::json!(3));
        assert_eq!(json["contested_count"], serde_json::json!(1));
        assert!(
            json["used_count"].is_i64() && json["contested_count"].is_i64(),
            "counts must serialize as integers: {json}"
        );

        let zero = super::SearchHit {
            used_count: 0,
            contested_count: 0,
            ..hit
        };
        let json = serde_json::to_string(&zero).unwrap();
        assert!(
            json.contains("\"used_count\":0") && json.contains("\"contested_count\":0"),
            "absence of consumption is 0, not a missing key: {json}"
        );
    }

    fn consumption_req(
        session_id: &str,
        observed_at: &str,
        used: Vec<String>,
        contested: Vec<String>,
    ) -> super::ConsumptionReq {
        super::ConsumptionReq {
            session_id: session_id.to_owned(),
            observed_at: observed_at.to_owned(),
            used,
            contested,
            supersedes: vec![],
            verdict: None,
            judge: None,
        }
    }

    #[test]
    fn consumption_rejects_empty_session_id() {
        let req = consumption_req("   ", "2026-09-11T05:12:00+00:00", vec![], vec![]);
        let err = super::validate_consumption_req(&req).unwrap_err();
        assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn consumption_rejects_unparsable_observed_at() {
        for bad in ["yesterday", "2026-09-11", "2026-09-11 05:12:00"] {
            let req = consumption_req("s-1", bad, vec![], vec![]);
            let err = super::validate_consumption_req(&req).unwrap_err();
            assert_eq!(
                err.into_response().status(),
                StatusCode::BAD_REQUEST,
                "{bad:?} must be rejected"
            );
        }
        let ok = consumption_req("s-1", "2026-09-11T05:12:00+00:00", vec![], vec![]);
        assert!(super::validate_consumption_req(&ok).is_ok());
    }

    #[test]
    fn consumption_rejects_more_than_200_paths_per_list() {
        let paths = vec!["/vault/wiki/wiki-0001.md".to_owned(); super::CONSUMPTION_MAX_PATHS + 1];
        for (used, contested) in [(paths.clone(), vec![]), (vec![], paths.clone())] {
            let req = consumption_req("s-1", "2026-09-11T05:12:00+00:00", used, contested);
            let err = super::validate_consumption_req(&req).unwrap_err();
            assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
        }
        let at_cap = vec!["/vault/wiki/wiki-0001.md".to_owned(); super::CONSUMPTION_MAX_PATHS];
        let ok = consumption_req("s-1", "2026-09-11T05:12:00+00:00", at_cap, vec![]);
        assert!(super::validate_consumption_req(&ok).is_ok());
    }

    #[test]
    fn consumption_rejects_more_than_200_supersedes_pairs() {
        let pair = [
            "/vault/wiki/wiki-new.md".to_owned(),
            "/vault/wiki/wiki-old.md".to_owned(),
        ];
        let mut req = consumption_req("s-1", "2026-09-11T05:12:00+00:00", vec![], vec![]);
        req.supersedes = vec![pair.clone(); super::CONSUMPTION_MAX_PATHS + 1];
        let err = super::validate_consumption_req(&req).unwrap_err();
        assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);

        req.supersedes = vec![pair; super::CONSUMPTION_MAX_PATHS];
        assert!(super::validate_consumption_req(&req).is_ok());
    }

    #[test]
    fn a_padded_verdict_reads_as_used_not_contested() {
        // The validator trimmed and the handler did not, so `" used "` passed validation and
        // then fell into the contested branch. Both now read through `verdict()`.
        let mut req = consumption_req("s-1", "2026-09-11T05:12:00+00:00", vec![], vec![]);
        req.verdict = Some(" used ".to_owned());
        assert!(super::validate_consumption_req(&req).is_ok());
        assert_eq!(req.verdict(), Some("used"));
        assert_ne!(req.verdict(), Some(" used "));
    }

    #[test]
    fn a_blank_search_session_records_no_handover() {
        let mut req = super::SearchReq {
            query: "q".to_owned(),
            repo: None,
            max_results: 3,
            max_tokens: 100,
            project: None,
            since_hours: None,
            related: 0,
            related_heads: 0,
            claims: None,
            session_id: Some("  ".to_owned()),
            max_dist: None,
        };
        assert_eq!(req.session_id(), None);
        req.session_id = Some(" slack:C1:1.0 ".to_owned());
        assert_eq!(req.session_id(), Some("slack:C1:1.0"));
    }

    #[test]
    fn consumption_rejects_verdict_other_than_used_or_contested() {
        for bad in ["helpful", "wrong", "", "USED"] {
            let mut req = consumption_req("s-1", "2026-09-11T05:12:00+00:00", vec![], vec![]);
            req.verdict = Some(bad.to_owned());
            let err = super::validate_consumption_req(&req).unwrap_err();
            assert_eq!(
                err.into_response().status(),
                StatusCode::BAD_REQUEST,
                "{bad:?} must be rejected"
            );
        }
        for good in ["used", "contested"] {
            let mut req = consumption_req("s-1", "2026-09-11T05:12:00+00:00", vec![], vec![]);
            req.verdict = Some(good.to_owned());
            assert!(
                super::validate_consumption_req(&req).is_ok(),
                "{good:?} is a valid verdict"
            );
        }
    }

    #[test]
    fn consumption_rejects_verdict_alongside_path_lists() {
        let path = || vec!["/vault/wiki/wiki-0001.md".to_owned()];
        for (verdict, used, contested) in [
            ("used", path(), vec![]),
            ("used", vec![], path()),
            ("contested", path(), vec![]),
            ("contested", vec![], path()),
        ] {
            let mut req = consumption_req("s-1", "2026-09-11T05:12:00+00:00", used, contested);
            req.verdict = Some(verdict.to_owned());
            let err = super::validate_consumption_req(&req).unwrap_err();
            assert_eq!(
                err.into_response().status(),
                StatusCode::BAD_REQUEST,
                "verdict={verdict:?} plus a path list must be rejected"
            );
        }
    }

    #[test]
    fn consumption_judge_is_the_author_vocabulary() {
        for bad in ["", "   ", "Owner", "OWNER", "admin", "agent:"] {
            let mut req = consumption_req("s-1", "2026-09-11T05:12:00+00:00", vec![], vec![]);
            req.judge = Some(bad.to_owned());
            let err = super::validate_consumption_req(&req).unwrap_err();
            assert_eq!(
                err.into_response().status(),
                StatusCode::BAD_REQUEST,
                "judge={bad:?} must be rejected"
            );
        }
        for (good, parsed) in [
            ("owner", Author::Owner),
            ("inferred", Author::Inferred),
            ("agent:r2-check", Author::Agent("r2-check".to_owned())),
        ] {
            let mut req = consumption_req("s-1", "2026-09-11T05:12:00+00:00", vec![], vec![]);
            req.judge = Some(good.to_owned());
            assert_eq!(
                super::validate_consumption_req(&req).ok(),
                Some(Some(parsed)),
                "judge={good:?}"
            );
        }
        let absent = consumption_req("s-1", "2026-09-11T05:12:00+00:00", vec![], vec![]);
        assert_eq!(super::validate_consumption_req(&absent).ok(), Some(None));
    }
}

/// Register reads (HTTP tag, then `mcp.` tag) leave no query_log row, as on the door.
const UNLOGGED_REGISTER_READS: [&str; 14] = [
    "decisions",
    "risks",
    "next_actions",
    "stalled",
    "recurrences",
    "context",
    "status",
    "mcp.decisions",
    "mcp.risks",
    "mcp.next_actions",
    "mcp.stalled",
    "mcp.recurrences",
    "mcp.context",
    "mcp.project_status",
];

#[allow(clippy::needless_borrow)]
pub(crate) fn spawn_query_log(
    store: Option<Arc<Store>>,
    endpoint: impl Into<String>,
    query: String,
    hits: Vec<LoggedHit>,
    sources: Vec<String>,
    answer_snippet: String,
    elapsed: std::time::Duration,
) {
    let Some(store) = store else {
        return;
    };
    let endpoint = endpoint.into();
    if UNLOGGED_REGISTER_READS.contains(&endpoint.as_str()) {
        return;
    }
    tokio::spawn(async move {
        let latency_ms = i32::try_from(elapsed.as_millis()).ok();
        if let Err(e) = store
            .log_query(
                &endpoint,
                &query,
                &hits,
                &sources,
                &answer_snippet,
                latency_ms,
            )
            .await
        {
            eprintln!("[query_log] {e:#}");
        }
    });
}

#[derive(Debug)]
pub(crate) struct AppError {
    status: StatusCode,
    error: anyhow::Error,
}

impl AppError {
    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error: anyhow::anyhow!(message.into()),
        }
    }

    fn unprocessable() -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            error: anyhow::anyhow!("unprocessable entity"),
        }
    }
}

/// Body extractor of the register routes: a body that does not parse into `T` answers 422
/// `{"error":"unprocessable entity"}`, the door's wording (agents/door/door.py `_reject`).
pub(crate) struct RegisterJson<T>(pub(crate) T);

impl<S: Send + Sync, T: serde::de::DeserializeOwned> axum::extract::FromRequest<S>
    for RegisterJson<T>
{
    type Rejection = AppError;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, AppError> {
        Json::<T>::from_request(req, state)
            .await
            .map(|Json(body)| Self(body))
            .map_err(|_| AppError::unprocessable())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        #[derive(Serialize)]
        struct ErrBody {
            error: String,
        }
        let body = ErrBody {
            error: format!("{:#}", self.error),
        };
        (self.status, Json(body)).into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error: e.into(),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct AskReq {
    pub(crate) question: String,
    #[serde(default)]
    pub(crate) project: Option<String>,
    #[serde(default)]
    pub(crate) since_hours: Option<i32>,
}

#[derive(Serialize)]
pub(crate) struct AskResp {
    pub(crate) answer: String,
    pub(crate) sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) injected_claims: Vec<String>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct SearchReq {
    pub(crate) query: String,
    #[serde(default)]
    pub(crate) repo: Option<String>,
    #[serde(default = "default_max_results")]
    pub(crate) max_results: usize,
    #[serde(default = "default_max_tokens")]
    pub(crate) max_tokens: usize,
    #[serde(default)]
    pub(crate) project: Option<String>,
    #[serde(default)]
    pub(crate) since_hours: Option<i32>,
    #[serde(default)]
    pub(crate) related: usize,
    #[serde(default = "default_related_heads")]
    pub(crate) related_heads: usize,
    #[serde(default)]
    pub(crate) claims: Option<u32>,
    /// Opt-in: name the session these results are for and every hit shown is recorded as handed
    /// to it (a `handed` edge per hit). Absent — today's request, byte for byte.
    #[serde(default)]
    pub(crate) session_id: Option<String>,
    /// Opt-in relevance ceiling (recall hook, C-RUSTB1 row 11): hits whose `vector_cosine` dist is
    /// above it carry `over_ceiling: true`. Nothing is dropped — the ceiling is an instrument.
    /// Absent: today's response, byte for byte.
    #[serde(default)]
    pub(crate) max_dist: Option<f64>,
}

impl SearchReq {
    pub(crate) fn related(&self) -> usize {
        self.related.min(3)
    }

    pub(crate) fn related_heads(&self, max_results: usize) -> usize {
        self.related_heads.min(max_results)
    }

    /// Opt-in claims handover per hit. Absent and `0` are the same request — the response a
    /// caller gets today, byte for byte; the hook relies on that until the freeze lifts.
    pub(crate) fn claims(&self) -> u32 {
        self.claims.unwrap_or(0).min(SEARCH_MAX_CLAIMS)
    }

    pub(crate) fn repo(&self) -> Option<&str> {
        self.repo
            .as_deref()
            .map(search_route::py_strip)
            .filter(|r| !r.is_empty())
    }

    /// The session to record the handover for — trimmed, and blank means "no session", so
    /// `"  "` cannot mint a `session:` node the way MCP `recall` already refuses to.
    pub(crate) fn session_id(&self) -> Option<&str> {
        self.session_id
            .as_deref()
            .map(search_route::py_strip)
            .filter(|s| !s.is_empty())
    }
}

fn default_related_heads() -> usize {
    2
}

fn default_max_results() -> usize {
    5
}

fn default_max_tokens() -> usize {
    2000
}

#[derive(Serialize)]
pub(crate) struct RelatedNote {
    pub(crate) source_path: String,
    pub(crate) snippet: String,
}

#[derive(Serialize)]
pub(crate) struct SearchHit {
    pub(crate) id: String,
    pub(crate) origin: String,
    pub(crate) project: String,
    pub(crate) source_path: String,
    pub(crate) snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dist: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dist_kind: Option<crate::store::DistKind>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) related: Vec<RelatedNote>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) superseded_by: Vec<String>,
    pub(crate) used_count: i64,
    pub(crate) contested_count: i64,
    pub(crate) said_by_owner: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) claims: Vec<crate::store::RegisterRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) claims_total: Option<i64>,
    /// Only set when the request named `max_dist` (see `SearchReq::max_dist`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) over_ceiling: bool,
}

#[derive(Serialize)]
pub(crate) struct SearchResp {
    pub(crate) hits: Vec<SearchHit>,
}

pub(crate) const CONSUMPTION_MAX_PATHS: usize = 200;

#[derive(Deserialize)]
pub(crate) struct ConsumptionReq {
    pub(crate) session_id: String,
    pub(crate) observed_at: String,
    #[serde(default)]
    pub(crate) used: Vec<String>,
    #[serde(default)]
    pub(crate) contested: Vec<String>,
    #[serde(default)]
    pub(crate) supersedes: Vec<[String; 2]>,
    /// Verdict-only consumption: apply one verdict to everything handed to the session, no path
    /// lists. `used`/`contested` lists must stay empty when this is set — the engine already
    /// knows what was handed; listing paths again is a 400.
    #[serde(default)]
    pub(crate) verdict: Option<String>,
    /// Who is judging, in the note-author vocabulary: 'owner' (card button), 'inferred'
    /// (session-end distillation), 'agent:<name>' (an autonomous caller naming itself),
    /// 'unknown'. Absent or 'unknown' writes the edges with NULL.
    #[serde(default)]
    pub(crate) judge: Option<String>,
}

impl ConsumptionReq {
    /// The verdict as one normalised string, read here by both the validator and the handler.
    /// Two readers with two spellings of "trim" turned `" used "` into a contested edge once.
    /// Blank stays `Some("")` so the validator still rejects a verdict field that says nothing.
    pub(crate) fn verdict(&self) -> Option<&str> {
        self.verdict.as_deref().map(str::trim)
    }
}

#[derive(Serialize)]
pub(crate) struct ConsumptionResp {
    pub(crate) session: String,
    pub(crate) used: usize,
    pub(crate) contested: usize,
    pub(crate) supersedes: usize,
    pub(crate) unknown: usize,
    /// `supersedes` pairs dropped because a non-owner named an owner-written note as the old one.
    pub(crate) refused: usize,
}

/// Validates the request and returns its judge, parsed once here.
pub(crate) fn validate_consumption_req(req: &ConsumptionReq) -> Result<Option<Author>, AppError> {
    if req.session_id.trim().is_empty() {
        return Err(AppError::bad_request("session_id must not be empty"));
    }
    if chrono::DateTime::parse_from_rfc3339(&req.observed_at).is_err() {
        return Err(AppError::bad_request(format!(
            "observed_at must be RFC 3339, got {:?}",
            req.observed_at
        )));
    }
    if let Some(verdict) = req.verdict() {
        if verdict != "used" && verdict != "contested" {
            return Err(AppError::bad_request(format!(
                "verdict must be \"used\" or \"contested\", got {verdict:?}"
            )));
        }
        if !req.used.is_empty() || !req.contested.is_empty() {
            return Err(AppError::bad_request(
                "verdict applies to what was handed; do not also list paths",
            ));
        }
    }
    let judge = req
        .judge
        .as_deref()
        .map(str::parse::<Author>)
        .transpose()
        .map_err(|m| AppError::bad_request(format!("judge: {m}")))?;
    for (name, len) in [
        ("used", req.used.len()),
        ("contested", req.contested.len()),
        ("supersedes", req.supersedes.len()),
    ] {
        if len > CONSUMPTION_MAX_PATHS {
            return Err(AppError::bad_request(format!(
                "{name}: at most {CONSUMPTION_MAX_PATHS} paths, got {len}"
            )));
        }
    }
    Ok(judge)
}

#[derive(Deserialize)]
pub(crate) struct HandoverReq {
    pub(crate) session_id: String,
    pub(crate) observed_at: String,
    #[serde(default)]
    pub(crate) paths: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct HandoverResp {
    pub(crate) session: String,
    pub(crate) handed: usize,
    pub(crate) unknown: usize,
}

/// What `/remember` answers. When the note was a duplicate of an existing one, `duplicate`
/// carries that note's path and `source_path`/`wiki_id` name the *existing* note, not a new
/// one — nothing was written and no `supersedes` edge was drawn (`supersedes` is 0).
#[derive(Serialize)]
pub(crate) struct RememberResp {
    pub(crate) source_path: String,
    pub(crate) wiki_id: String,
    pub(crate) duplicate: Option<String>,
    pub(crate) supersedes: usize,
    pub(crate) unknown: usize,
}

pub(crate) fn validate_handover_req(req: &HandoverReq) -> Result<(), AppError> {
    if req.session_id.trim().is_empty() {
        return Err(AppError::bad_request("session_id must not be empty"));
    }
    if chrono::DateTime::parse_from_rfc3339(&req.observed_at).is_err() {
        return Err(AppError::bad_request(format!(
            "observed_at must be RFC 3339, got {:?}",
            req.observed_at
        )));
    }
    if req.paths.len() > CONSUMPTION_MAX_PATHS {
        return Err(AppError::bad_request(format!(
            "paths: at most {CONSUMPTION_MAX_PATHS} paths, got {}",
            req.paths.len()
        )));
    }
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct GraphReq {
    pub(crate) query: String,
}

#[derive(Deserialize)]
pub(crate) struct WeeklyReq {}

#[derive(Deserialize)]
pub(crate) struct StatusReq {
    pub(crate) project: String,
}

#[derive(Deserialize)]
pub(crate) struct DecisionsReq {
    pub(crate) project: Option<String>,
    pub(crate) limit: Option<Value>,
}

#[derive(Deserialize)]
pub(crate) struct RisksReq {
    pub(crate) project: Option<String>,
    pub(crate) limit: Option<Value>,
}

#[derive(Deserialize)]
pub(crate) struct NextActionsReq {
    pub(crate) project: Option<String>,
    pub(crate) limit: Option<Value>,
}

#[derive(Deserialize)]
pub(crate) struct StalledReq {
    pub(crate) project: Option<String>,
    pub(crate) older_than_days: Option<u32>,
    pub(crate) limit: Option<Value>,
}

#[derive(Deserialize)]
pub(crate) struct RecurrencesReq {
    pub(crate) days: Option<u32>,
    pub(crate) project: Option<String>,
    pub(crate) limit: Option<u32>,
}

#[derive(Serialize)]
pub(crate) struct RecurrencesResp {
    pub(crate) rows: Vec<crate::store::Recurrence>,
    pub(crate) days: i64,
    pub(crate) max_distance: f32,
    pub(crate) min_days_apart: i64,
}

pub(crate) const RECURRENCES_DEFAULT_DAYS: i64 = 30;
pub(crate) const RECURRENCES_DEFAULT_LIMIT: i64 = 10;
/// Upper bound for `limit` so one call cannot page the whole table.
pub(crate) const RECURRENCES_MAX_LIMIT: u32 = 50;

/// Window for the newer claim, defaulting to the last 30 days — the horizon the live
/// pair count was measured over.
pub(crate) fn recurrences_days(days: Option<u32>) -> i64 {
    days.map_or(RECURRENCES_DEFAULT_DAYS, i64::from)
}

/// Row cap, default 10, clamped into `1..=RECURRENCES_MAX_LIMIT`.
pub(crate) fn recurrences_limit(limit: Option<u32>) -> i64 {
    limit.map_or(RECURRENCES_DEFAULT_LIMIT, |l| {
        i64::from(l.clamp(1, RECURRENCES_MAX_LIMIT))
    })
}

/// Register row cap parsed once at the door, shared by HTTP and MCP: absent → the cap the
/// registers have always used; `1..=REGISTER_LIMIT` → that; anything else (0, negative, over
/// the max, non-integer) is rejected naming the allowed range — no silent clamp.
pub(crate) fn register_limit(limit: Option<&Value>) -> Result<i64, String> {
    match limit {
        None | Some(Value::Null) => Ok(crate::ask::REGISTER_LIMIT),
        Some(value) => value
            .as_i64()
            .filter(|n| (1..=crate::ask::REGISTER_LIMIT).contains(n))
            .ok_or_else(|| {
                format!(
                    "limit must be an integer in 1..={}",
                    crate::ask::REGISTER_LIMIT
                )
            }),
    }
}

#[derive(Deserialize)]
pub(crate) struct ContextReq {
    pub(crate) project: Option<String>,
    #[serde(default)]
    pub(crate) exclude_origins: Vec<String>,
    #[serde(default = "default_context_max_items")]
    pub(crate) max_items: usize,
}

fn default_context_max_items() -> usize {
    5
}

#[derive(Serialize)]
pub(crate) struct GraphResp {
    pub(crate) hit: String,
    pub(crate) graph_neighbors: Vec<String>,
    pub(crate) semantic_neighbors: Vec<String>,
    pub(crate) linked: Vec<crate::graph::LinkedNote>,
    pub(crate) linked_total: usize,
    pub(crate) linked_truncated: bool,
    pub(crate) named_not_found: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct SyncResp {
    pub(crate) ingest_new: usize,
    pub(crate) ingest_updated: usize,
    pub(crate) ingest_deleted: usize,
    pub(crate) ingest_kept_vanished: usize,
    pub(crate) ingest_skipped: usize,
    pub(crate) ingest_failed: usize,
    pub(crate) ingest_repaired: usize,
    pub(crate) ingest_chunks: usize,
    pub(crate) graph_tools: usize,
    pub(crate) graph_concepts: usize,
    pub(crate) graph_claims: usize,
    pub(crate) graph_edges: usize,
    pub(crate) total_chunks: Option<usize>,
    pub(crate) total_edges: Option<usize>,
}

#[derive(Serialize)]
pub(crate) struct CompactResp {
    pub(crate) vacuum_ms: u128,
    pub(crate) reindex_ms: u128,
    pub(crate) prune_query_log: usize,
    pub(crate) gc_tool: usize,
    pub(crate) gc_concept: usize,
    pub(crate) gc_claim_nodes: usize,
    pub(crate) gc_claim_edges: usize,
    pub(crate) skipped_lock_timeout: Vec<String>,
    pub(crate) total_ms: u128,
}

#[derive(Deserialize)]
pub(crate) struct QueryLogReq {
    #[serde(default = "default_query_log_limit")]
    pub(crate) limit: i64,
}

fn default_query_log_limit() -> i64 {
    50
}

#[derive(Serialize)]
pub(crate) struct QueryLogResp {
    pub(crate) entries: Vec<QueryLogEntry>,
}

#[derive(Serialize)]
pub(crate) struct QueryLogEntry {
    pub(crate) id: i32,
    pub(crate) created_at: String,
    pub(crate) endpoint: String,
    pub(crate) query: String,
    pub(crate) hit_paths: Vec<String>,
    pub(crate) hit_dists: Vec<Option<f32>>,
    pub(crate) hit_dist_kinds: Vec<Option<String>>,
    pub(crate) sources: Vec<String>,
    pub(crate) answer_snippet: String,
    pub(crate) latency_ms: Option<i32>,
}

#[derive(Deserialize)]
pub(crate) struct RecallLabelReq {
    pub(crate) query_log_id: i32,
    pub(crate) hit_index: i32,
    pub(crate) judge: String,
    pub(crate) verdict: String,
    #[serde(default)]
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) note: String,
}

#[derive(Deserialize)]
pub(crate) struct RecallLabelsReq {
    #[serde(default = "default_query_log_limit")]
    pub(crate) limit: i64,
}

#[derive(Serialize)]
pub(crate) struct RecallLabelsResp {
    pub(crate) entries: Vec<RecallLabelEntry>,
}

#[derive(Serialize)]
pub(crate) struct RecallLabelEntry {
    pub(crate) query_log_id: i32,
    pub(crate) hit_index: i32,
    pub(crate) judge: String,
    pub(crate) verdict: String,
    pub(crate) model: String,
    pub(crate) note: String,
}

#[derive(Serialize)]
pub(crate) struct ProjectsResp {
    pub(crate) projects: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct RecallLabelStatsResp {
    pub(crate) judges: Vec<RecallLabelJudgeStats>,
    pub(crate) agreed: i64,
    pub(crate) compared: i64,
}

#[derive(Serialize)]
pub(crate) struct RecallLabelJudgeStats {
    pub(crate) judge: String,
    pub(crate) relevant: i64,
    pub(crate) irrelevant: i64,
    pub(crate) unsure: i64,
}

#[derive(Deserialize)]
pub(crate) struct EventLogReq {
    #[serde(default = "default_event_log_limit")]
    pub(crate) limit: i64,
    #[serde(default)]
    pub(crate) component: Option<String>,
    #[serde(default, rename = "event")]
    pub(crate) event_name: Option<String>,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) run_id: Option<String>,
    #[serde(default)]
    pub(crate) workflow: Option<String>,
    #[serde(default)]
    pub(crate) since_hours: Option<i32>,
    #[serde(default)]
    pub(crate) before_id: Option<i64>,
}

fn default_event_log_limit() -> i64 {
    50
}

#[derive(Serialize)]
pub(crate) struct EventLogResp {
    pub(crate) entries: Vec<EventLogEntry>,
    pub(crate) limit_applied: i64,
    pub(crate) maybe_truncated: bool,
}

#[derive(Serialize)]
pub(crate) struct EventLogEntry {
    pub(crate) id: i64,
    pub(crate) observed_at: String,
    pub(crate) time_unix_nano: Option<i64>,
    pub(crate) severity_text: String,
    pub(crate) severity_number: i32,
    pub(crate) service_name: String,
    pub(crate) component: String,
    #[serde(rename = "event")]
    pub(crate) event_name: String,
    pub(crate) status: String,
    pub(crate) trace_id: Option<String>,
    pub(crate) span_id: Option<String>,
    pub(crate) run_id: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) workflow: Option<String>,
    pub(crate) workflow_node: Option<String>,
    pub(crate) workflow_outcome: Option<String>,
    pub(crate) body: Value,
    pub(crate) attributes: Value,
    pub(crate) resource: Value,
    pub(crate) otel: Value,
}

#[derive(Serialize)]
pub(crate) struct EventIngestResp {
    pub(crate) accepted: usize,
}

#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SyncState {
    Running,
    Idle,
}

impl SyncState {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
        }
    }
}

#[derive(Serialize)]
pub(crate) struct HealthResp {
    pub(crate) status: &'static str,
    pub(crate) vector: bool,
    pub(crate) sync: SyncState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) corpus_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) db_healthy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) build_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) compact_failure: Option<CompactFailure>,
}

impl CompactFailure {
    pub(crate) fn next(previous: Option<&Self>, at: String, error: String) -> Self {
        Self {
            at,
            consecutive: previous.map_or(1, |f| f.consecutive.saturating_add(1)),
            error,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct CompactFailure {
    pub(crate) at: String,
    pub(crate) consecutive: u32,
    pub(crate) error: String,
}

pub(crate) fn build_sha() -> Option<String> {
    std::env::var("BORING_BUILD_SHA")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub(crate) fn count_wiki_notes(wiki_dir: &Path) -> Option<usize> {
    let entries = std::fs::read_dir(wiki_dir).ok()?;
    Some(
        entries
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
            .count(),
    )
}

pub(crate) fn vector_disabled() -> AppError {
    anyhow::anyhow!(
        "BORING_VECTOR=off — this feature requires the vector backend (pgvector). Set BORING_VECTOR=on and start Postgres."
    )
    .into()
}

pub(crate) fn vec_off_rpc() -> (i32, String) {
    (-32603, format!("{:#}", vector_disabled().error))
}

pub(crate) const MCP_MAX_RESULTS: usize = 50;
pub(crate) const MCP_MAX_TOKENS: usize = 16_384;
/// Per-hit cap for the opt-in claims handover — a note declares a handful of solving claims,
/// not dozens, so a runaway `claims=N` cannot turn a search hit into a register dump.
pub(crate) const SEARCH_MAX_CLAIMS: u32 = 10;

pub async fn run(store: Option<Store>, llm: Llm, mut cfg: config::BoringConfig) -> Result<()> {
    cfg.recall_ranking =
        config::RecallRanking::parse(config::env_set("BORING_RECALL_RANKING").as_deref())?;

    let vault_dir: Option<PathBuf> = config::env_set("BORING_VAULT_DIR").map(PathBuf::from);

    let cfg_path = config::discover_path();

    let addr = config::env_set("BORING_HTTP_ADDR").unwrap_or_else(|| "0.0.0.0:7700".to_owned());

    let last_compact = Arc::new(Mutex::new(None));
    let compact_failure = Arc::new(Mutex::new(None));
    let pii = vault_dir
        .as_ref()
        .map(|vd| crate::pii::PiiScanner::load_from_vault(vd))
        .transpose()?
        .flatten();
    let code_index = if cfg
        .code_index
        .sources
        .iter()
        .any(config::CodeIndexSource::enabled)
    {
        let dsn = config::pg_dsn();
        Some(Arc::new(CodeIndexStore::connect(&dsn)?.with_surreal(
            store.as_ref().and_then(Store::surreal_client).cloned(),
        )))
    } else {
        None
    };
    let state = AppState {
        store: store.map(Arc::new),
        code_index,
        llm: Arc::new(llm),
        vault_dir: Arc::new(vault_dir),
        pii: Arc::new(pii),
        cfg: Arc::new(cfg),
        cfg_path: Arc::new(cfg_path),
        sync_lock: Arc::new(Mutex::new(())),
        remember_gate: Arc::new(Mutex::new(())),
        deferred: std::sync::Arc::default(),
        note_index: Arc::default(),
        last_compact: Arc::clone(&last_compact),
        compact_failure: Arc::clone(&compact_failure),
        wiki_index: Arc::new(std::sync::Mutex::new(wiki_recall::WikiIndex::default())),
        db_healthy_last: Arc::new(AtomicU8::new(DbHealthState::Unknown.to_u8())),
        owner_token: Arc::new(config::env_set("BORING_OWNER_TOKEN")),
        split_settle: Arc::new(split_settle::SplitSettle::from_env()),
        request_sink: request_log::RequestSink::default(),
    };

    scheduler::spawn_scheduler(
        state.store.clone(),
        Arc::clone(&state.llm),
        Arc::clone(&state.vault_dir),
        Arc::clone(&state.cfg),
        Arc::clone(&state.sync_lock),
        Arc::clone(&last_compact),
        Arc::clone(&compact_failure),
    );

    spawn_note_index_prefill(&state);

    let router = build_router(state);

    // One router on every address: the engine answers 7700 and, with the Python door retired
    // (C-PORT-S4), the client port 7710 too — `BORING_HTTP_ADDR=0.0.0.0:7700,0.0.0.0:7710`.
    let addrs = split_listen_addrs(&addr);
    anyhow::ensure!(
        !addrs.is_empty(),
        "BORING_HTTP_ADDR names no address: {addr:?}"
    );
    let mut servers = tokio::task::JoinSet::new();
    for one in addrs {
        let listener = tokio::net::TcpListener::bind(one)
            .await
            .map_err(|e| anyhow::anyhow!("bind {one}: {e}"))?;
        eprintln!("[serve] listening on {one}");
        let app = router.clone();
        servers.spawn(async move { axum::serve(listener, app).await });
    }
    match servers.join_next().await {
        Some(Ok(Ok(()))) | None => Ok(()),
        Some(Ok(Err(e))) => Err(anyhow::anyhow!("axum serve: {e}")),
        Some(Err(e)) => Err(anyhow::anyhow!("axum serve task: {e}")),
    }
}

/// `BORING_HTTP_ADDR` is one address or a comma-separated list; blanks between commas are skipped.
fn split_listen_addrs(raw: &str) -> Vec<&str> {
    raw.split(',')
        .map(str::trim)
        .filter(|one| !one.is_empty())
        .collect()
}

#[cfg(test)]
mod listen_addr_tests {
    use super::split_listen_addrs;

    #[test]
    fn one_address_stays_one() {
        assert_eq!(split_listen_addrs("0.0.0.0:7700"), ["0.0.0.0:7700"]);
    }

    #[test]
    fn a_list_binds_every_address() {
        assert_eq!(
            split_listen_addrs("0.0.0.0:7700, 0.0.0.0:7710,"),
            ["0.0.0.0:7700", "0.0.0.0:7710"]
        );
    }
}

/// Fill the remember duplicate-gate index in the background so startup is not blocked; a
/// remember arriving before it finishes scans the disk as before. The log line is the fill time.
fn spawn_note_index_prefill(state: &AppState) {
    let Some(wiki_dir) = state.wiki_dir() else {
        return;
    };
    let index = Arc::clone(&state.note_index);
    tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        match index.prefill(&wiki_dir) {
            Ok(count) => eprintln!(
                "[serve] note index ready: {count} notes in {:.3}s",
                started.elapsed().as_secs_f64()
            ),
            Err(e) => eprintln!("[serve] note index prefill failed (remember scans the disk): {e}"),
        }
    });
}

/// 서버가 쓰는 라우트 표. 테스트가 같은 표를 라우터로 호출한다.
pub(crate) fn build_router(state: AppState) -> axum::Router {
    let sink = Arc::clone(&state.request_sink.0);
    route_table(state).layer(axum::middleware::from_fn(move |req, next| {
        request_log::log_5xx(Arc::clone(&sink), req, next)
    }))
}

fn route_table(state: AppState) -> axum::Router {
    axum::Router::new()
        .route("/health", get(http::health))
        .route("/ask", post(http::handle_ask))
        .route("/brief", post(http::handle_brief))
        .route("/weekly", post(http::handle_weekly))
        .route("/status", post(http::handle_project_status))
        .route("/decisions", post(http::handle_decisions))
        .route("/risks", post(http::handle_risks))
        .route("/next_actions", post(http::handle_next_actions))
        .route("/stalled", post(http::handle_stalled))
        .route("/recurrences", post(http::handle_recurrences))
        .route("/context", post(http::handle_context))
        .route("/search", post(http::handle_search))
        .route("/consumption", post(http::handle_consumption))
        .route("/handover", post(http::handle_handover))
        .route("/remember", post(http::handle_remember))
        .route("/graph", post(http::handle_graph))
        .route("/audit", get(http::handle_audit))
        .route("/query-log", get(http::handle_query_log))
        .route(
            "/recall-labels",
            get(http::handle_recall_labels).post(http::handle_recall_label_record),
        )
        .route("/projects", get(http::handle_projects))
        .route("/rules", get(http::handle_rules))
        .route("/rules/match", post(http::handle_rules_match))
        .route("/claim-source", get(http::handle_claim_source))
        .route("/claim-sources", get(http::handle_claim_sources))
        .route("/claim-priors", get(http::handle_claim_priors))
        .route("/approved", get(http::handle_approved))
        .route("/gap", post(http::handle_gap))
        .route(
            "/repairs/split-subjects",
            get(http::handle_split_subjects).post(http::handle_split_merge),
        )
        .route(
            "/repairs/split-subjects/reread",
            post(http::handle_split_reread),
        )
        .route(
            "/repairs/split-subjects/samples",
            get(http::handle_split_samples),
        )
        .route(
            "/repairs/concept-variants",
            get(http::handle_concept_variants).post(http::handle_concept_merge),
        )
        .route(
            "/repairs/concept-variants/revert",
            post(http::handle_concept_revert),
        )
        .route("/recall-label-stats", get(http::handle_recall_label_stats))
        .route(
            "/events",
            get(http::handle_events).post(http::handle_event_ingest),
        )
        .route(
            "/otel-events",
            get(http::handle_events).post(http::handle_event_ingest),
        )
        .route("/closed-claims", get(http::handle_closed_claims))
        .route("/uptake-edges", post(http::handle_uptake_edges))
        .route("/sync", post(http::handle_sync))
        .route("/compact", post(http::handle_compact))
        .route("/mcp", get(mcp::handle_mcp_get).post(mcp::handle_mcp))
        .with_state(state)
}
