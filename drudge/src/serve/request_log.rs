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
    let method = req.method().clone();
    let uri = req.uri().clone();
    let res = next.run(req).await;
    let status = res.status().as_u16();
    if status >= 500 {
        sink(&line(
            status,
            method.as_str(),
            uri.path(),
            started.elapsed().as_millis(),
        ));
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

    struct Seen {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        lines: Vec<String>,
    }

    fn request(method: &str, uri: &str) -> axum::extract::Request {
        axum::extract::Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(axum::body::Body::from("{}"))
            .unwrap()
    }

    async fn read(res: axum::response::Response) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let status = res.status().as_u16();
        let mut headers: Vec<_> = res
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_owned()))
            .collect();
        headers.sort();
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        (status, headers, body.to_vec())
    }

    async fn hit(method: &str, uri: &str) -> Seen {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut state = state();
        state.request_sink = {
            let lines = Arc::clone(&lines);
            RequestSink(Arc::new(move |l: &str| {
                lines.lock().unwrap().push(l.to_owned());
            }))
        };
        let res = build_router(state)
            .oneshot(request(method, uri))
            .await
            .unwrap();
        let (status, headers, body) = read(res).await;
        let lines = lines.lock().unwrap().clone();
        Seen {
            status,
            headers,
            body,
            lines,
        }
    }

    fn ms_ok(line: &str, prefix: &str) -> bool {
        line.strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix("ms"))
            .is_some_and(|n| n.parse::<u64>().is_ok())
    }

    #[tokio::test]
    async fn five_xx_writes_one_line_without_query() {
        let seen = hit("GET", "/approved?since_hours=24&secret=hunter2").await;
        assert_eq!(seen.status, 503);
        assert_eq!(seen.lines.len(), 1, "{:?}", seen.lines);
        assert!(
            ms_ok(&seen.lines[0], "[http] 503 GET /approved "),
            "{}",
            seen.lines[0]
        );
    }

    #[tokio::test]
    async fn exactly_500_is_logged_with_its_own_status() {
        let seen = hit("GET", "/projects").await;
        assert_eq!(seen.status, 500);
        assert_eq!(seen.lines.len(), 1, "{:?}", seen.lines);
        assert!(
            ms_ok(&seen.lines[0], "[http] 500 GET /projects "),
            "{}",
            seen.lines[0]
        );
    }

    #[tokio::test]
    async fn post_5xx_logs_its_method() {
        let seen = hit("POST", "/decisions").await;
        assert!(seen.status >= 500, "{}", seen.status);
        assert_eq!(seen.lines.len(), 1, "{:?}", seen.lines);
        let want = format!("[http] {} POST /decisions ", seen.status);
        assert!(ms_ok(&seen.lines[0], &want), "{}", seen.lines[0]);
    }

    #[tokio::test]
    async fn non_five_xx_writes_nothing() {
        for (uri, want) in [
            ("/health", 200u16),
            ("/approved?since_hours=abc", 400),
            ("/nope", 404),
        ] {
            let seen = hit("GET", uri).await;
            assert_eq!(seen.status, want, "{uri}");
            assert!(seen.lines.is_empty(), "{uri}: {:?}", seen.lines);
        }
    }

    #[tokio::test]
    async fn layer_leaves_status_headers_and_body_as_the_bare_router_has_them() {
        for (method, uri) in [
            ("GET", "/health"),
            ("GET", "/approved?since_hours=abc"),
            ("GET", "/approved"),
            ("GET", "/projects"),
            ("POST", "/decisions"),
        ] {
            let seen = hit(method, uri).await;
            let bare = crate::serve::route_table(state())
                .oneshot(request(method, uri))
                .await
                .unwrap();
            let (status, headers, body) = read(bare).await;
            assert_eq!(seen.status, status, "{uri}");
            assert_eq!(seen.headers, headers, "{uri}");
            assert_eq!(seen.body, body, "{uri}");
        }
    }
}
