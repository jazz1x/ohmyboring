//! The hook's HTTP client for the door — `ohmyboring.adapters.engine.DrudgeClient` for the three
//! calls a hook makes (`/search`, `/handover`, `/rules/match`), failures kept as values.
//!
//! Retry rule copied from the Python client: a connect error, a timeout or a 5xx uses the next
//! attempt after `1 << attempt` seconds; a 4xx, a dropped socket mid-reply or an undecodable body
//! ends the call at once.

use super::pyfmt::{J, dumps};
use serde_json::Value;
use std::time::Duration;

/// Why a call came back empty — the one-line text a hook prints to stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    Unreachable(String),
    Refused { status: u16, reason: String },
    Malformed(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(d) | Self::Malformed(d) => f.write_str(d),
            Self::Refused { status, reason } => write!(f, "HTTP Error {status}: {reason}"),
        }
    }
}

pub struct Client {
    base: String,
    retries: u32,
    http: reqwest::Client,
    bearer: Option<String>,
}

impl Client {
    /// `timeout` is the per-operation socket timeout Python's `urlopen` takes: connect and each
    /// read wait that long, there is no total deadline.
    pub fn new(base: &str, timeout: Duration, retries: u32) -> Result<Self, Failure> {
        let http = reqwest::Client::builder()
            .connect_timeout(timeout)
            .read_timeout(timeout)
            .build()
            .map_err(|e| Failure::Unreachable(e.to_string()))?;
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            retries,
            http,
            bearer: None,
        })
    }

    /// Adds `authorization: Bearer <token>` to every call; `None` sends no such header.
    #[must_use]
    pub fn with_bearer(mut self, token: Option<String>) -> Self {
        self.bearer = token;
        self
    }

    /// One JSON POST with the retry budget. The body is serialised the way `json.dumps` does so a
    /// byte-level proxy log looks the same as the Python client's.
    pub async fn post(&self, path: &str, payload: &J) -> Result<Value, Failure> {
        self.call(path, Some(dumps(payload, true, false))).await
    }

    /// One GET with the retry budget: no body, no content-type, as `DrudgeClient.request("GET", …)`.
    pub async fn get(&self, path: &str) -> Result<Value, Failure> {
        self.call(path, None).await
    }

    async fn call(&self, path: &str, body: Option<String>) -> Result<Value, Failure> {
        let url = format!("{}{path}", self.base);
        let mut attempt = 0u32;
        loop {
            match self.send(&url, body.as_deref()).await {
                Attempt::Done(result) => return result,
                Attempt::Retryable(failure) => {
                    if attempt >= self.retries {
                        return Err(failure);
                    }
                    tokio::time::sleep(Duration::from_secs(1u64 << attempt)).await;
                    attempt += 1;
                }
            }
        }
    }

    async fn send(&self, url: &str, body: Option<&str>) -> Attempt {
        let mut request = match body {
            Some(text) => self
                .http
                .post(url)
                .header("content-type", "application/json")
                .body(text.to_owned()),
            None => self.http.get(url),
        };
        if let Some(token) = &self.bearer {
            request = request.bearer_auth(token);
        }
        let sent = request.send().await;
        let response = match sent {
            Ok(r) => r,
            Err(e) if e.is_connect() || e.is_timeout() => {
                return Attempt::Retryable(Failure::Unreachable(e.to_string()));
            }
            Err(e) => return Attempt::Done(Err(Failure::Unreachable(e.to_string()))),
        };
        let status = response.status();
        if !status.is_success() {
            let failure = Failure::Refused {
                status: status.as_u16(),
                reason: status.canonical_reason().unwrap_or_default().to_owned(),
            };
            return if status.is_server_error() {
                Attempt::Retryable(failure)
            } else {
                Attempt::Done(Err(failure))
            };
        }
        let bytes = match response.bytes().await {
            Ok(b) => b,
            Err(e) if e.is_timeout() => {
                return Attempt::Retryable(Failure::Unreachable(e.to_string()));
            }
            Err(e) => return Attempt::Done(Err(Failure::Unreachable(e.to_string()))),
        };
        Attempt::Done(
            std::str::from_utf8(&bytes)
                .map_err(|e| Failure::Malformed(e.to_string()))
                .and_then(|text| {
                    serde_json::from_str::<Value>(text)
                        .map_err(|e| Failure::Malformed(e.to_string()))
                }),
        )
    }
}

enum Attempt {
    Done(Result<Value, Failure>),
    Retryable(Failure),
}
