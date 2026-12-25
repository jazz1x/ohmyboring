//! The two ways distillation asks a model (`adapters/llm.py`) and how an answer is read.
//!
//! * `anthropic` — Messages API. What the Python SDK did without being asked is done here on
//!   purpose: a 10-minute read limit with a 5-second connect, two retries on 408/409/429/5xx and on
//!   a failed connection, a wait of 0.5 s then 1 s (jittered) unless the server names one.
//!   The SDK's own `ANTHROPIC_*` environment variables are not read.
//! * `openai_compat` — the local chat endpoint: 120 s, one try, no usage to report.
//!
//! The key is never printed: [`Settings`] hides it from `Debug` and no message here carries a header.

use crate::hook::pyfmt::{J, dumps_compact, py_type_name, strip};
use crate::hook::{Crash, Env, Outcome};
use crate::verdict_window::py_repr;
use serde_json::{Value, json};
use std::time::Duration;

const DEFAULT_LLM_BASE_URL: &str = "http://localhost:11434/v1";
const DEFAULT_LLM_MODEL: &str = "gemma4:12b";
const DEFAULT_API_KEY_ENV: &str = "BORING_LLM_API_KEY";
const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
/// What the live container's SDK (0.125.0) sends; the lock file's newer SDK sends a later date.
const ANTHROPIC_VERSION: &str = "2023-06-01";
const SYSTEM_PROMPT: &str = "You emit only compact, valid JSON. No prose outside JSON.";
const MAX_TOKENS: i64 = 16000;
const ANTHROPIC_READ_TIMEOUT: Duration = Duration::from_secs(600);
const ANTHROPIC_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const OPENAI_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_RETRIES: u32 = 2;
const INITIAL_RETRY_DELAY: f64 = 0.5;
const MAX_RETRY_DELAY: f64 = 8.0;
/// A server-named wait longer than this is not followed (the backoff is used instead).
const MAX_SERVER_WAIT: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    OpenAiCompat,
    Anthropic,
}

/// `BORING_DISTILL_PROVIDER` → provider; empty is the local path, unknown is an error that every
/// call reports (no silent fallback to the local path).
fn provider_of(env: &Env) -> Result<Provider, String> {
    let raw = strip(env.get("BORING_DISTILL_PROVIDER").unwrap_or(""));
    match raw {
        "" | "openai_compat" => Ok(Provider::OpenAiCompat),
        "anthropic" => Ok(Provider::Anthropic),
        other => Err(format!(
            "BORING_DISTILL_PROVIDER must be openai_compat or anthropic, got {}",
            py_repr(other)
        )),
    }
}

/// Where distillation talks, resolved once (Python resolves it at import).
#[derive(Clone)]
pub struct Settings {
    pub provider: Result<Provider, String>,
    /// `omb_env.distill_base_url()`: `BORING_DISTILL_BASE_URL`, else the llm block's.
    pub base_url: String,
    /// `BORING_DISTILL_BASE_URL` alone — the anthropic path keeps its own default when empty.
    pub explicit_base_url: String,
    pub model: String,
    api_key: String,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("explicit_base_url", &self.explicit_base_url)
            .field("model", &self.model)
            .field("api_key", &"<hidden>")
            .finish()
    }
}

/// boring.json's `llm` block as loose JSON, found the way Python finds the file; anything unreadable
/// reads as an empty block.
fn llm_block(env: &Env) -> serde_json::Map<String, Value> {
    let Some(path) = crate::hook::repo_table::discover_config(env) else {
        return serde_json::Map::new();
    };
    let doc = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    match doc.as_ref().and_then(|d| d.get("llm")) {
        Some(Value::Object(block)) => block.clone(),
        _ => serde_json::Map::new(),
    }
}

fn text_of(block: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    block
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl Settings {
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let block = llm_block(env);
        let mut llm_base = env
            .nonempty("BORING_LLM_BASE_URL")
            .map(str::to_owned)
            .or_else(|| text_of(&block, "base_url"))
            .unwrap_or_else(|| DEFAULT_LLM_BASE_URL.to_owned());
        if !env.in_container() {
            llm_base = llm_base.replace("host.docker.internal", "localhost");
        }
        let llm_model = env
            .nonempty("BORING_LLM_MODEL")
            .map(str::to_owned)
            .or_else(|| text_of(&block, "model"))
            .unwrap_or_else(|| DEFAULT_LLM_MODEL.to_owned());
        let key_env =
            text_of(&block, "api_key_env").unwrap_or_else(|| DEFAULT_API_KEY_ENV.to_owned());
        let llm_key = env.nonempty(&key_env).unwrap_or_default().to_owned();
        Self {
            provider: provider_of(env),
            base_url: env
                .nonempty("BORING_DISTILL_BASE_URL")
                .map_or(llm_base, str::to_owned),
            explicit_base_url: env
                .get("BORING_DISTILL_BASE_URL")
                .unwrap_or_default()
                .to_owned(),
            model: env
                .nonempty("BORING_DISTILL_MODEL")
                .map_or(llm_model, str::to_owned),
            api_key: env
                .nonempty("BORING_DISTILL_API_KEY")
                .map_or(llm_key, str::to_owned),
        }
    }
}

/// What the model calls of one run cost, summed (`llm._run_usage`). The local path never adds to it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    /// The three event fields (`llm.run_usage_fields()`), in Python's order.
    #[must_use]
    pub fn fields(self) -> [(&'static str, Value); 3] {
        [
            ("llm_calls", json!(self.calls)),
            ("llm_input_tokens", json!(self.input_tokens)),
            ("llm_output_tokens", json!(self.output_tokens)),
        ]
    }
}

/// The reply schema the anthropic path asks for (`DISTILL_SCHEMA`): a superset of what the callers
/// read; no top-level `required`, because the polish and skip answers carry a subset. The model fills
/// the properties in the order they stand here: asked with the keys sorted, it left out the title and body.
fn distill_schema() -> J {
    let typed = |name: &str| J::obj([("type", J::str(name))]);
    let texts = || J::obj([("type", J::str("array")), ("items", typed("string"))]);
    let claim_fields = ["subject", "predicate", "value", "kind", "confidence"];
    let claim = J::obj([
        ("type", J::str("object")),
        (
            "properties",
            J::obj(claim_fields.map(|f| (f, typed("string")))),
        ),
        ("required", J::Arr(claim_fields.map(J::str).to_vec())),
        ("additionalProperties", J::Bool(false)),
    ]);
    J::obj([
        ("type", J::str("object")),
        (
            "properties",
            J::obj([
                ("skip", typed("boolean")),
                ("title", typed("string")),
                ("body", typed("string")),
                ("tags", texts()),
                ("tools", texts()),
                ("concepts", texts()),
                (
                    "claims",
                    J::obj([("type", J::str("array")), ("items", claim)]),
                ),
            ]),
        ),
        ("additionalProperties", J::Bool(false)),
    ])
}

/// `extract_json`: the first `{`-led JSON value of a reply that may be fenced or trailed by prose.
/// Python's `json` also reads `NaN`, `Infinity` and lone surrogate escapes; those read as unparseable here.
#[must_use]
pub fn extract_json(text: &str) -> Option<Value> {
    let mut text = strip(text);
    if text.starts_with("```") {
        text = &text[text.find('\n').map_or(0, |i| i + 1)..];
    }
    if text.ends_with("```") {
        text = &text[..text.rfind("```").unwrap_or(text.len())];
    }
    let text = strip(text);
    let start = text.find('{')?;
    serde_json::Deserializer::from_str(&text[start..])
        .into_iter::<Value>()
        .next()?
        .ok()
}

/// What one HTTP exchange came to.
#[derive(Debug)]
enum Reply {
    Body(Value),
    /// A status the caller maps to a stderr line and a `None`.
    Status(u16, String),
    Connection(String),
    /// The reply arrived but is not what the API sends.
    Malformed(String),
}

pub struct Model {
    settings: Settings,
    usage: Usage,
    http: Option<reqwest::Client>,
    /// (connect, read) for each provider; the SDKs' own, except where a test shortens them.
    limits: Limits,
    /// The limits the client was built with, for the test that holds the production path to them.
    #[cfg(test)]
    built_with: Option<(Duration, Duration)>,
}

struct Limits {
    anthropic: (Duration, Duration),
    compat: (Duration, Duration),
}

impl Model {
    #[must_use]
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            usage: Usage::default(),
            http: None,
            limits: Limits {
                anthropic: (ANTHROPIC_CONNECT_TIMEOUT, ANTHROPIC_READ_TIMEOUT),
                compat: (OPENAI_TIMEOUT, OPENAI_TIMEOUT),
            },
            #[cfg(test)]
            built_with: None,
        }
    }

    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// `llm.run_usage_fields()` source.
    #[must_use]
    pub fn usage(&self) -> Usage {
        self.usage
    }

    /// `llm.reset_run_usage()`.
    pub fn reset_usage(&mut self) {
        self.usage = Usage::default();
    }

    /// `call_llm`: ask the configured provider, return the parsed JSON object or `None`. A reply of
    /// a shape Python would raise on is a [`Crash`].
    pub async fn call_llm(
        &mut self,
        prompt: &str,
        out: &mut Outcome,
    ) -> Result<Option<Value>, Crash> {
        let message = match self.settings.provider.clone() {
            Err(reason) => {
                out.warn(&format!("[distill-session] {reason}"));
                return Ok(None);
            }
            Ok(Provider::Anthropic) => self.anthropic_text(prompt, out).await?,
            Ok(Provider::OpenAiCompat) => self.openai_compat_text(prompt, out).await?,
        };
        let Some(message) = message else {
            return Ok(None);
        };
        let parsed = extract_json(&message);
        if parsed.is_none() {
            let head: String = message.chars().take(500).collect();
            out.warn(&format!(
                "[distill-session] failed to parse LLM output as JSON:\n{head}"
            ));
        }
        Ok(parsed)
    }

    fn client(&mut self, connect: Duration, read: Duration) -> Result<reqwest::Client, Crash> {
        if self.http.is_none() {
            self.http = Some(build_client(connect, read)?);
            #[cfg(test)]
            {
                self.built_with = Some((connect, read));
            }
        }
        self.http
            .clone()
            .ok_or_else(|| Crash("RuntimeError: http client".to_owned()))
    }

    async fn anthropic_text(
        &mut self,
        prompt: &str,
        out: &mut Outcome,
    ) -> Result<Option<String>, Crash> {
        let base = if self.settings.explicit_base_url.is_empty() {
            DEFAULT_ANTHROPIC_BASE_URL
        } else {
            self.settings.explicit_base_url.as_str()
        };
        let url = format!("{}/v1/messages", base.trim_end_matches('/'));
        let question = J::obj([("role", J::str("user")), ("content", J::str(prompt))]);
        let format = J::obj([
            ("type", J::str("json_schema")),
            ("schema", distill_schema()),
        ]);
        let body = dumps_compact(
            &J::obj([
                ("max_tokens", J::Int(MAX_TOKENS)),
                ("messages", J::Arr(vec![question])),
                ("model", J::str(self.settings.model.as_str())),
                (
                    "output_config",
                    J::obj([("format", format), ("effort", J::str("low"))]),
                ),
                ("system", J::str(SYSTEM_PROMPT)),
            ]),
            false,
        );
        let (connect, read) = self.limits.anthropic;
        let client = self.client(connect, read)?;
        let key = self.settings.api_key.clone();
        // The SDK (2.8.0) builds the header `Bearer ` from an empty key, cannot send it, and reports
        // "Connection error." — nothing goes out, so no request is made here either.
        if key_cannot_be_sent(&key) {
            out.warn("[distill-session] LLM connection failed: Connection error.");
            return Ok(None);
        }
        let reply = send_with_retries(&client, &url, &body, |req| {
            req.header("anthropic-version", ANTHROPIC_VERSION)
                .header("x-api-key", key.as_str())
        })
        .await;
        let resp = match reply {
            Reply::Body(v) => v,
            Reply::Status(400, text) => {
                out.warn(&format!(
                    "[distill-session] LLM call rejected (400): {text}"
                ));
                return Ok(None);
            }
            Reply::Status(429, text) => {
                out.warn(&format!("[distill-session] LLM rate limited (429): {text}"));
                return Ok(None);
            }
            Reply::Status(code, text) => {
                out.warn(&format!(
                    "[distill-session] LLM call failed (HTTP {code}): {text}"
                ));
                return Ok(None);
            }
            Reply::Connection(text) => {
                out.warn(&format!("[distill-session] LLM connection failed: {text}"));
                return Ok(None);
            }
            Reply::Malformed(text) => return Err(Crash(format!("JSONDecodeError: {text}"))),
        };
        let count = |key: &str| {
            resp.pointer(&format!("/usage/{key}"))
                .and_then(Value::as_u64)
        };
        self.usage.calls += 1;
        // Python reads `resp.usage.input_tokens` and raises when it is not there, and so does this:
        // the run fails where everyone can see it. The run's row still says `llm_calls` 1 and 0
        // tokens, so the budget books this call as $0; what bounds that is the retry count of the
        // queue item, not the budget.
        let (Some(input), Some(output)) = (count("input_tokens"), count("output_tokens")) else {
            return Err(Crash(
                "AttributeError: the reply carries no usage.input_tokens / usage.output_tokens"
                    .to_owned(),
            ));
        };
        self.usage.input_tokens += input;
        self.usage.output_tokens += output;
        out.warn(&format!(
            "[distill-session] usage input_tokens={input} output_tokens={output}"
        ));
        if let Some(reason @ ("refusal" | "max_tokens")) =
            resp.get("stop_reason").and_then(Value::as_str)
        {
            out.warn(&format!(
                "[distill-session] LLM stopped without a usable answer: {reason}"
            ));
            return Ok(None);
        }
        let text = resp
            .get("content")
            .and_then(Value::as_array)
            .and_then(|blocks| {
                blocks
                    .iter()
                    .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            })
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(text)
    }

    async fn openai_compat_text(
        &mut self,
        prompt: &str,
        out: &mut Outcome,
    ) -> Result<Option<String>, Crash> {
        let url = format!(
            "{}/chat/completions",
            self.settings.base_url.trim_end_matches('/')
        );
        let body = json!({
            "model": self.settings.model,
            "messages": [
                {"role": "system", "content": SYSTEM_PROMPT},
                {"role": "user", "content": prompt},
            ],
            "temperature": 0.3,
            "stream": false,
            "response_format": {"type": "json_object"},
            "reasoning_effort": "none",
        });
        let (connect, read) = self.limits.compat;
        let client = self.client(connect, read)?;
        let mut req = client
            .post(&url)
            .header("content-type", "application/json")
            .body(body.to_string());
        if !self.settings.api_key.is_empty() {
            req = req.bearer_auth(&self.settings.api_key);
        }
        let data = match read_json(req).await {
            Ok(v) => v,
            Err(text) => {
                out.warn(&format!("[distill-session] LLM call failed: {text}"));
                return Ok(None);
            }
        };
        match data.pointer("/choices/0/message/content") {
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(Value::Null) => Ok(None),
            Some(other) => Err(Crash(format!(
                "AttributeError: '{}' object has no attribute 'strip'",
                py_type_name(other)
            ))),
            None => {
                out.warn(&format!(
                    "[distill-session] unexpected LLM response shape: {data}"
                ));
                Ok(None)
            }
        }
    }
}

/// The SDK carries the key as `Bearer <key>`, and its HTTP layer refuses a header value that ends in
/// a blank or holds some control characters — so a key that is empty, only blanks, or ends in one is
/// never sent. (A blank at the front is legal and goes out.)
///
/// Only some control characters are refused there: Python sends a key holding `\x01`, `\x1c` or
/// `\x7f`, and this check refuses every control character but a tab. That is a known difference and
/// the behaviour is kept: a key with a control character in it is a typo, and not sending it is the
/// safer way to be wrong.
fn key_cannot_be_sent(key: &str) -> bool {
    key.is_empty()
        || key.ends_with([' ', '\t'])
        || key.chars().any(|c| c.is_ascii_control() && c != '\t')
}

/// The client every model call goes through: a connect limit, and a read limit that restarts at
/// every chunk of the reply (the SDK's `httpx.Timeout(read=...)`).
fn build_client(connect: Duration, read: Duration) -> Result<reqwest::Client, Crash> {
    reqwest::Client::builder()
        .connect_timeout(connect)
        .read_timeout(read)
        .build()
        .map_err(|e| Crash(format!("RuntimeError: http client: {e}")))
}

/// One request, any non-2xx or transport failure as the text Python's `except Exception` prints.
async fn read_json(req: reqwest::RequestBuilder) -> Result<Value, String> {
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!(
            "HTTP Error {}: {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or_default()
        ));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

/// `retry-after-ms`, then `retry-after` (a number of seconds, or an HTTP date), as the SDK reads
/// them; a wait of 0 or less, or one past [`MAX_SERVER_WAIT`], names nothing.
fn server_wait(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    server_wait_at(headers, chrono::Utc::now())
}

fn server_wait_at(
    headers: &reqwest::header::HeaderMap,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<f64> {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let number = |name: &str| text(name).and_then(|v| strip(v).parse::<f64>().ok());
    // `email.utils.parsedate_tz`: the date a server gives instead of a count of seconds
    let date = |name: &str| {
        text(name)
            .and_then(|v| chrono::DateTime::parse_from_rfc2822(strip(v)).ok())
            .map(|at| {
                #[allow(clippy::cast_precision_loss)]
                let millis = (at.with_timezone(&chrono::Utc) - now).num_milliseconds() as f64;
                millis / 1000.0
            })
    };
    let seconds = number("retry-after-ms")
        .map(|ms| ms / 1000.0)
        .or_else(|| number("retry-after"))
        .or_else(|| date("retry-after"))?;
    (seconds > 0.0 && seconds <= MAX_SERVER_WAIT).then_some(seconds)
}

/// `min(0.5 * 2^n, 8)` seconds times a jitter in (0.75, 1].
fn backoff(retries_done: u32) -> f64 {
    let base = (INITIAL_RETRY_DELAY * 2f64.powi(i32::try_from(retries_done).unwrap_or(0)))
        .min(MAX_RETRY_DELAY);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    base * (1.0 - 0.25 * (f64::from(nanos % 1_000_000) / 1_000_000.0))
}

/// The SDK's rule: the server's `x-should-retry` wins; else 408, 409, 429 and 5xx.
fn should_retry(status: u16, headers: &reqwest::header::HeaderMap) -> bool {
    match headers.get("x-should-retry").and_then(|v| v.to_str().ok()) {
        Some("true") => true,
        Some("false") => false,
        _ => matches!(status, 408 | 409 | 429) || status >= 500,
    }
}

async fn send_with_retries(
    client: &reqwest::Client,
    url: &str,
    body: &str,
    decorate: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> Reply {
    let mut retries_done = 0u32;
    loop {
        let request = decorate(
            client
                .post(url)
                .header("content-type", "application/json")
                .body(body.to_owned()),
        );
        let (wait, last) = match request.send().await {
            Err(e) => (None, Reply::Connection(e.to_string())),
            Ok(resp) => {
                let status = resp.status();
                let headers = resp.headers().clone();
                let bytes = match resp.bytes().await {
                    Ok(b) => b,
                    Err(e) => {
                        if retries_done < MAX_RETRIES {
                            tokio::time::sleep(Duration::from_secs_f64(backoff(retries_done)))
                                .await;
                            retries_done += 1;
                            continue;
                        }
                        return Reply::Connection(e.to_string());
                    }
                };
                if status.is_success() {
                    return match serde_json::from_slice::<Value>(&bytes) {
                        Ok(v) => Reply::Body(v),
                        Err(e) => Reply::Malformed(e.to_string()),
                    };
                }
                let text = format!(
                    "Error code: {} - {}",
                    status.as_u16(),
                    String::from_utf8_lossy(&bytes)
                );
                let last = Reply::Status(status.as_u16(), text);
                if !should_retry(status.as_u16(), &headers) {
                    return last;
                }
                (server_wait(&headers), last)
            }
        };
        if retries_done >= MAX_RETRIES {
            return last;
        }
        let seconds = wait.unwrap_or_else(|| backoff(retries_done));
        tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
        retries_done += 1;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// What a scripted server does with one connection.
    #[derive(Clone, Copy)]
    enum Serve {
        /// read the request, then close with no reply at all
        Drop,
        /// promise 200 bytes, send 10 and close
        CutMidBody,
        /// read the request and say nothing for longer than the client waits
        Hang,
        /// a complete 200 with this body
        Answer(&'static str),
        /// a 429 that asks to be tried again after 150 ms
        Busy,
    }

    /// A server on 127.0.0.1 (random port) that plays `script` one connection at a time and
    /// repeats its last step; returns its URL and how many connections it took.
    fn serve(script: Vec<Serve>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
        let taken = Arc::new(AtomicUsize::new(0));
        let count = taken.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let step = script[count.fetch_add(1, Ordering::SeqCst).min(script.len() - 1)];
                let mut seen = Vec::new();
                let mut buf = [0u8; 4096];
                // headers, then as many body bytes as they promise
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    seen.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&seen).to_lowercase();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let promised = text
                            .split("content-length: ")
                            .nth(1)
                            .and_then(|r| r.split("\r\n").next())
                            .and_then(|n| n.parse::<usize>().ok())
                            .unwrap_or(0);
                        if seen.len() >= end + 4 + promised {
                            break;
                        }
                    }
                }
                match step {
                    Serve::Drop => {}
                    Serve::CutMidBody => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 200\r\n\r\n0123456789",
                        );
                    }
                    Serve::Hang => {
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_secs(3));
                            drop(stream);
                        });
                    }
                    Serve::Busy => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 429 Too Many Requests\r\nretry-after-ms: 150\r\ncontent-length: 0\r\n\r\n",
                        );
                    }
                    Serve::Answer(body) => {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        );
                    }
                }
            }
        });
        (url, taken)
    }

    /// `send_with_retries` against a script, with the client waiting 300 ms for a read.
    fn tries(script: Vec<Serve>) -> (Reply, usize) {
        let (url, taken) = serve(script);
        let client = build_client(Duration::from_secs(5), Duration::from_millis(300)).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let reply = rt.block_on(send_with_retries(&client, &url, "{\"a\": 1}", |r| r));
        (reply, taken.load(Ordering::SeqCst))
    }

    #[test]
    fn a_connection_that_dies_before_any_reply_is_tried_again() {
        let (reply, taken) = tries(vec![Serve::Drop, Serve::Answer("{\"ok\": 1}")]);
        assert!(
            matches!(&reply, Reply::Body(v) if v == &json!({"ok": 1})),
            "{reply:?}"
        );
        assert_eq!(taken, 2);
    }

    #[test]
    fn a_reply_cut_in_the_middle_of_its_body_is_tried_again() {
        let (reply, taken) = tries(vec![Serve::CutMidBody, Serve::Answer("{\"ok\": 2}")]);
        assert!(
            matches!(&reply, Reply::Body(v) if v == &json!({"ok": 2})),
            "{reply:?}"
        );
        assert_eq!(taken, 2);
    }

    #[test]
    fn a_read_that_times_out_is_tried_again() {
        let (reply, taken) = tries(vec![Serve::Hang, Serve::Answer("{\"ok\": 3}")]);
        assert!(
            matches!(&reply, Reply::Body(v) if v == &json!({"ok": 3})),
            "{reply:?}"
        );
        assert_eq!(taken, 2);
    }

    #[test]
    fn the_wait_a_server_asks_for_is_the_wait_taken() {
        // the backoff for a first retry is 375-500 ms; the server asked for 150
        let started = std::time::Instant::now();
        let (reply, taken) = tries(vec![Serve::Busy, Serve::Answer("{\"ok\": 4}")]);
        let waited = started.elapsed();
        assert!(matches!(&reply, Reply::Body(_)), "{reply:?}");
        assert_eq!(taken, 2);
        assert!(waited >= Duration::from_millis(140), "{waited:?}");
        assert!(waited < Duration::from_millis(350), "{waited:?}");
    }

    #[test]
    fn the_client_gives_up_on_a_silent_server_after_its_read_limit() {
        // `Hang` holds the connection 3 s; a client with no read limit would sit that long
        let (url, _) = serve(vec![Serve::Hang]);
        let client = build_client(Duration::from_secs(5), Duration::from_millis(200)).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let err = rt
            .block_on(async { client.post(&url).body("x").send().await })
            .unwrap_err();
        assert!(err.is_timeout(), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// Runs one real call down the production path against a local server and returns the limits the
    /// client it used was built with (`None` if the path built none).
    fn limits_of_a_call(provider: &str, reply: &'static str) -> Option<(Duration, Duration)> {
        let (url, _) = serve(vec![Serve::Answer(reply)]);
        let base = url.trim_end_matches("/v1/messages").to_owned();
        let env = Env::from_pairs(&[
            ("BORING_DISTILL_PROVIDER", provider),
            ("BORING_DISTILL_BASE_URL", &base),
            ("BORING_DISTILL_API_KEY", "sk-test"),
        ]);
        let mut model = Model::new(Settings::from_env(&env));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(model.call_llm("prompt", &mut Outcome::default()))
            .unwrap();
        model.built_with
    }

    #[test]
    fn the_production_call_waits_no_longer_than_its_read_limit_for_a_silent_server() {
        // the server holds each connection for 3 s; the limit here is 100 ms, so three tries and
        // their back-off end well inside 4 s — a client with no limit (or the 5 s connect limit
        // standing in for the read one) would sit through 3 s per try
        let (url, _) = serve(vec![Serve::Hang]);
        let base = url.trim_end_matches("/v1/messages").to_owned();
        let env = Env::from_pairs(&[
            ("BORING_DISTILL_PROVIDER", "anthropic"),
            ("BORING_DISTILL_BASE_URL", &base),
            ("BORING_DISTILL_API_KEY", "sk-test"),
        ]);
        let mut model = Model::new(Settings::from_env(&env));
        model.limits.anthropic = (Duration::from_secs(5), Duration::from_millis(100));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let answer = rt
            .block_on(model.call_llm("prompt", &mut Outcome::default()))
            .unwrap();
        assert_eq!(answer, None);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_production_call_builds_its_client_with_the_sdk_limits() {
        // the Anthropic SDK: 600 s to read, 5 s to connect
        let anthropic = limits_of_a_call(
            "anthropic",
            r#"{"content":[{"type":"text","text":"{}"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
        );
        assert_eq!(
            anthropic,
            Some((Duration::from_secs(5), Duration::from_secs(600)))
        );
        // the OpenAI-compatible path: 120 s both ways
        let compat = limits_of_a_call("", r#"{"choices":[{"message":{"content":"{}"}}]}"#);
        assert_eq!(
            compat,
            Some((Duration::from_secs(120), Duration::from_secs(120)))
        );
    }

    #[test]
    fn the_tries_are_bounded_and_the_last_failure_is_what_comes_back() {
        let (reply, taken) = tries(vec![Serve::Drop]);
        assert!(matches!(reply, Reply::Connection(_)), "{reply:?}");
        assert_eq!(taken, 1 + usize::try_from(MAX_RETRIES).unwrap());
    }

    #[test]
    fn a_retry_after_date_is_waited_like_seconds_and_capped() {
        let now = chrono::Utc::now();
        let header = |at: chrono::DateTime<chrono::Utc>| {
            let mut h = reqwest::header::HeaderMap::new();
            h.insert(
                "retry-after",
                at.to_rfc2822().replace("+0000", "GMT").parse().unwrap(),
            );
            h
        };
        let near = server_wait_at(&header(now + chrono::Duration::seconds(5)), now).unwrap();
        assert!((near - 5.0).abs() < 1.1, "{near}");
        assert_eq!(
            server_wait_at(&header(now + chrono::Duration::seconds(300)), now),
            None
        );
        assert_eq!(
            server_wait_at(&header(now - chrono::Duration::seconds(5)), now),
            None
        );
        let mut seconds = reqwest::header::HeaderMap::new();
        seconds.insert("retry-after", "7".parse().unwrap());
        assert_eq!(server_wait_at(&seconds, now), Some(7.0));
    }

    #[test]
    fn a_fenced_reply_with_prose_after_it_reads_as_its_first_object() {
        let got = extract_json("```json\n{\"a\": 1}\n```");
        assert_eq!(got, Some(json!({"a": 1})));
        assert_eq!(
            extract_json("lead {\"a\": [1]} tail"),
            Some(json!({"a": [1]}))
        );
        assert_eq!(extract_json("no object"), None);
        assert_eq!(extract_json("{broken"), None);
    }

    #[test]
    fn a_fence_with_no_newline_is_only_stripped_at_the_tail() {
        assert_eq!(extract_json("```{\"a\": 2}```"), Some(json!({"a": 2})));
    }

    #[test]
    fn the_key_stays_out_of_debug() {
        let env = Env::from_pairs(&[("BORING_DISTILL_API_KEY", "sk-secret-value")]);
        let shown = format!("{:?}", Settings::from_env(&env));
        assert!(!shown.contains("sk-secret-value"));
    }

    #[test]
    fn an_unknown_provider_is_an_error_not_the_local_path() {
        let env = Env::from_pairs(&[("BORING_DISTILL_PROVIDER", "gpt")]);
        assert!(Settings::from_env(&env).provider.is_err());
        let env = Env::from_pairs(&[]);
        assert_eq!(
            Settings::from_env(&env).provider,
            Ok(Provider::OpenAiCompat)
        );
    }
}
