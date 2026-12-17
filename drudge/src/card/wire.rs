//! The card's own HTTP to the door: what `urllib.request.urlopen(url, timeout=…)` and
//! `DrudgeClient.request` do, in one place — one request, no retry, the timeout of
//! `CARD_ENGINE_TIMEOUT`.
//!
//! This layer only says what came back ([`Reply`]); each caller folds it the way its Python
//! counterpart does (a refusal that ends the run, or a value that lets it go on).

use super::Stop;
use super::py::Py;
use super::pyjson::{JsonError, loads};
use crate::events_cli::{in_progress_text, refused_timeout};
use crate::hook::pyfmt::utf8_error_text;
use std::time::Duration;

/// What the far end did.
#[derive(Debug)]
pub enum Reply {
    /// A 2xx answer and its bytes.
    Body(Vec<u8>),
    /// An error status and its reason phrase (`HTTPError`).
    Status(u16, String),
    /// No answer: `str()` of what urllib would have raised (`URLError`, `TimeoutError`).
    Down(String),
}

/// [`Reply`] for a caller that wants the body of an error answer too.
#[derive(Debug)]
pub enum Full {
    Body(Vec<u8>),
    Status(u16, String, Vec<u8>),
    Down(String),
}

enum Gate {
    Ready(reqwest::Client),
    /// A timeout of zero: the socket never gets to finish connecting.
    NeverConnects,
    /// A timeout the socket layer refuses: `ValueError`, or `OverflowError` that nothing catches.
    Refused(Stop),
}

pub struct Wire {
    gate: Gate,
}

impl Wire {
    /// `timeout_secs` is `CARD_ENGINE_TIMEOUT`; a value a socket cannot take fails the first
    /// request the way Python's does.
    pub fn new(timeout_secs: f64) -> Result<Self, String> {
        let gate = match refused_timeout(timeout_secs) {
            Ok(false) => {
                let span = Duration::from_secs_f64(timeout_secs);
                Gate::Ready(
                    reqwest::Client::builder()
                        .connect_timeout(span)
                        .read_timeout(span)
                        .build()
                        .map_err(|e| e.to_string())?,
                )
            }
            Ok(true) => Gate::NeverConnects,
            Err(why) if why.starts_with("OverflowError") => Gate::Refused(Stop::Crashed(why)),
            Err(why) => Gate::Refused(Stop::Refused(
                why.strip_prefix("ValueError: ").unwrap_or(&why).to_owned(),
            )),
        };
        Ok(Self { gate })
    }

    fn client(&self) -> Result<Result<&reqwest::Client, Reply>, Stop> {
        match &self.gate {
            Gate::Ready(client) => Ok(Ok(client)),
            Gate::NeverConnects => Ok(Err(Reply::Down(in_progress_text()))),
            Gate::Refused(stop) => Err(stop.clone()),
        }
    }

    async fn finish(sent: reqwest::Result<reqwest::Response>) -> Reply {
        let timed_out = |e: &reqwest::Error, otherwise: String| {
            if e.is_timeout() {
                "timed out".to_owned()
            } else {
                otherwise
            }
        };
        let response = match sent {
            Ok(r) => r,
            Err(e) => return Reply::Down(timed_out(&e, format!("<urlopen error {e}>"))),
        };
        let status = response.status();
        if !status.is_success() {
            return Reply::Status(
                status.as_u16(),
                status.canonical_reason().unwrap_or_default().to_owned(),
            );
        }
        match response.bytes().await {
            Ok(bytes) => Reply::Body(bytes.to_vec()),
            Err(e) => Reply::Down(timed_out(&e, e.to_string())),
        }
    }

    /// A JSON POST whose error answer keeps its body (`HTTPError.read()`): the merge reads the
    /// counts the door reports in a failure.
    pub async fn post_full(
        &self,
        url: &str,
        body: String,
        headers: &[(&str, &str)],
    ) -> Result<Full, Stop> {
        let client = match self.client()? {
            Ok(client) => client,
            Err(Reply::Down(text)) => return Ok(Full::Down(text)),
            Err(_) => return Ok(Full::Down(in_progress_text())),
        };
        let mut request = client
            .post(url)
            .header("content-type", "application/json")
            .body(body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let down = |e: &reqwest::Error| {
            Full::Down(if e.is_timeout() {
                "timed out".to_owned()
            } else {
                format!("<urlopen error {e}>")
            })
        };
        let response = match request.send().await {
            Ok(r) => r,
            Err(e) => return Ok(down(&e)),
        };
        let status = response.status();
        let reason = status.canonical_reason().unwrap_or_default().to_owned();
        match response.bytes().await {
            Ok(bytes) if status.is_success() => Ok(Full::Body(bytes.to_vec())),
            Ok(bytes) => Ok(Full::Status(status.as_u16(), reason, bytes.to_vec())),
            Err(e) if status.is_success() => Ok(down(&e)),
            Err(_) => Ok(Full::Status(status.as_u16(), reason, Vec::new())),
        }
    }

    pub async fn get(&self, url: &str) -> Result<Reply, Stop> {
        match self.client()? {
            Ok(client) => Ok(Self::finish(client.get(url).send().await).await),
            Err(down) => Ok(down),
        }
    }

    /// A JSON POST: `content-type: application/json` and the body as given.
    pub async fn post(&self, url: &str, body: String) -> Result<Reply, Stop> {
        self.post_with(url, body, &[]).await
    }

    /// [`Self::post`] with more headers (the owner's token).
    pub async fn post_with(
        &self,
        url: &str,
        body: String,
        headers: &[(&str, &str)],
    ) -> Result<Reply, Stop> {
        match self.client()? {
            Ok(client) => {
                let mut request = client
                    .post(url)
                    .header("content-type", "application/json")
                    .body(body);
                for (name, value) in headers {
                    request = request.header(*name, *value);
                }
                Ok(Self::finish(request.send().await).await)
            }
            Err(down) => Ok(down),
        }
    }
}

/// `json.loads(r.read().decode("utf-8"))`: a body that is not UTF-8 or not JSON is a `ValueError`.
pub fn decode(bytes: &[u8]) -> Result<Py, Stop> {
    let text = std::str::from_utf8(bytes).map_err(|e| Stop::Refused(utf8_error_text(bytes, &e)))?;
    loads(text).map_err(|e| match e {
        JsonError::Decode { text, .. } => Stop::Refused(text),
        JsonError::Unsupported(what) => Stop::Crashed(format!("unsupported: {what}")),
    })
}

/// `_door_json(url)`: a GET whose answer is JSON. An error status or no answer is `OSError`
/// (`{url}: …`); a body that does not decode is the bare `ValueError`.
pub async fn door_json(wire: &Wire, url: &str) -> Result<Py, Stop> {
    match wire.get(url).await? {
        Reply::Body(bytes) => decode(&bytes),
        Reply::Status(code, reason) => {
            Err(Stop::Refused(format!("{url}: HTTP Error {code}: {reason}")))
        }
        Reply::Down(text) => Err(Stop::Refused(format!("{url}: {text}"))),
    }
}

/// `DrudgeClient(...).request("POST", path, payload)` with `retries=0`: the answer as JSON, or
/// the failure as `OSError` text (`HTTP Error 500: …`, the transport's words, the decode error).
pub async fn engine_post(wire: &Wire, url: &str, body: String) -> Result<Py, Stop> {
    match wire.post(url, body).await? {
        Reply::Body(bytes) => decode(&bytes),
        Reply::Status(code, reason) => Err(Stop::Refused(format!("HTTP Error {code}: {reason}"))),
        Reply::Down(text) => Err(Stop::Refused(text)),
    }
}
