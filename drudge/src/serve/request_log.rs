//! One stderr line per HTTP response with status >= 500: `[http] 503 GET /approved 12ms`.
//! The path drops the query string; no body or header is read.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;

pub(super) type LineSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Where the 5xx lines go; the default is stderr, tests swap in a recorder.
#[derive(Clone)]
pub(crate) struct RequestSink(pub(super) LineSink);

impl Default for RequestSink {
    fn default() -> Self {
        Self(Arc::new(|line| eprintln!("{line}")))
    }
}

fn line(status: u16, method: &str, path: &str, elapsed_ms: u128) -> String {
    format!("[http] {status} {method} {path} {elapsed_ms}ms")
}

pub(super) async fn log_5xx(sink: LineSink, req: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = req.method().to_string();
    let path = req.uri().path().to_owned();
    let res = next.run(req).await;
    let status = res.status().as_u16();
    if status >= 500 {
        sink(&line(status, &method, &path, started.elapsed().as_millis()));
    }
    res
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::{Arc, Mutex};

    use tower::ServiceExt;

    use super::RequestSink;
    use crate::serve::{AppState, build_router};

    fn state() -> AppState {
        let cfg = crate::config::BoringConfig::default();
        AppState {
            store: None,
            code_index: None,
            llm: Arc::new(crate::llm::Llm::from_config(&cfg)),
            vault_dir: Arc::new(None),
            pii: Arc::new(None),
            cfg: Arc::new(cfg),
            cfg_path: Arc::new(None),
            sync_lock: Arc::default(),
            remember_gate: Arc::default(),
            deferred: Arc::default(),
            note_index: Arc::default(),
            wiki_index: Arc::default(),
            last_compact: Arc::default(),
            compact_failure: Arc::default(),
            db_healthy_last: Arc::default(),
            owner_token: Arc::new(None),
            split_settle: Arc::default(),
            request_sink: crate::serve::request_log::RequestSink::default(),
        }
    }

    async fn hit(uri: &str) -> (u16, Vec<u8>, Vec<String>) {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = {
            let lines = Arc::clone(&lines);
            RequestSink(Arc::new(move |l: &str| {
                lines.lock().unwrap().push(l.to_owned());
            }))
        };
        let mut state = state();
        state.request_sink = sink;
        let req = axum::extract::Request::builder()
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        let res = build_router(state).oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        let got = lines.lock().unwrap().clone();
        (status, body.to_vec(), got)
    }

    #[tokio::test]
    async fn five_xx_writes_one_line_without_query() {
        let (status, _, lines) = hit("/approved?since_hours=24&secret=hunter2").await;
        assert_eq!(status, 503);
        assert_eq!(lines.len(), 1, "{lines:?}");
        let got = &lines[0];
        assert!(got.starts_with("[http] 503 GET /approved "), "{got}");
        assert!(got.ends_with("ms"), "{got}");
        assert!(!got.contains('?') && !got.contains("hunter2"), "{got}");
        let ms = got.trim_end_matches("ms").rsplit(' ').next().unwrap();
        assert!(ms.parse::<u64>().is_ok(), "{got}");
    }

    #[tokio::test]
    async fn non_five_xx_writes_nothing_and_bytes_match_unlogged_router() {
        for (uri, want) in [("/health", 200u16), ("/approved?since_hours=abc", 400)] {
            let (status, body, lines) = hit(uri).await;
            assert_eq!(status, want, "{uri}");
            assert!(lines.is_empty(), "{uri}: {lines:?}");
            let bare = crate::serve::route_table(state())
                .oneshot(
                    axum::extract::Request::builder()
                        .uri(uri)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let bare_body = axum::body::to_bytes(bare.into_body(), 4096).await.unwrap();
            assert_eq!(body, bare_body.to_vec(), "{uri}");
        }
    }

    #[tokio::test]
    async fn unknown_path_404_writes_nothing() {
        let (status, _, lines) = hit("/nope").await;
        assert_eq!(status, 404);
        assert!(lines.is_empty(), "{lines:?}");
    }
}
