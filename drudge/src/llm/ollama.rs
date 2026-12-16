//! Ollama's native `/api/chat` — what `langchain_ollama.ChatOllama(...).invoke(prompt)` does for
//! the card crons, with the same request fields and the same failures.
//!
//! [`super::Llm`] talks OpenAI-compatible `/v1`, where `think` is dropped and `num_ctx` has no
//! place; the cards pin both, so they need the native route. The two stay separate clients: one
//! wire each, nothing shared but `reqwest`. Callers today: the repair judge
//! ([`crate::repair_judge`]); the advice and morning cards (S9-3, S9-4) take it from here.
//!
//! The call streams (`"stream": true`, what ChatOllama sends) and the reply is folded the way
//! the Python client and ChatOllama fold it: an `error` line is [`OllamaError::Response`], a
//! `done_reason: "load"` chunk with no text is skipped, and a reply with nothing left is
//! [`OllamaError::NoData`]. There is no timeout and no retry, as in Python: the card runner that
//! calls this owns the deadline.

use crate::hook::pyfmt::{collapse, is_py_space, py_repr_value, py_type_name, truthy};
use serde_json::{Map, Value, json};

const DEFAULT_PORT: u32 = 11434;

/// A failed call, sorted by what the Python caller sees: [`Self::Response`], [`Self::Transport`]
/// and [`Self::Malformed`] are exceptions nothing catches there (the run dies, exit 1);
/// [`Self::NoData`] and [`Self::BadLine`] are `ValueError`s (the run is refused, exit 3).
#[derive(Debug, thiserror::Error)]
pub enum OllamaError {
    /// `ollama.ResponseError`: Ollama answered with an error status or an `error` line.
    #[error("ollama._types.ResponseError: {error} (status code: {status})")]
    Response { error: String, status: i64 },
    /// httpx's side of the same call: refused, dropped, reset.
    #[error("{0}")]
    Transport(String),
    /// A reply of a shape `.get` raises on.
    #[error("{0}")]
    Malformed(String),
    /// `ValueError("No data received from Ollama stream.")`.
    #[error("No data received from Ollama stream.")]
    NoData,
    /// `json.loads` on one line of the reply.
    #[error("{0}")]
    BadLine(String),
    /// A chunk the client's `ChatResponse` model refuses (pydantic's `ValidationError`, a
    /// `ValueError`): only the fields the fold reads are checked, `message` and its `role`.
    #[error("{0}")]
    Invalid(String),
}

/// One chat message. Only the text roles the cards use; no images, no tool calls.
#[derive(Debug, Clone, Copy)]
pub struct Message<'a> {
    pub role: &'a str,
    pub content: &'a str,
}

/// The fields of a chat call. A field left `None` is left out of the request, as ChatOllama
/// leaves out what is not set.
#[derive(Debug, Clone)]
pub struct ChatRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [Message<'a>],
    pub format: Option<Value>,
    pub temperature: Option<f64>,
    pub num_ctx: Option<u32>,
    pub think: Option<bool>,
}

impl ChatRequest<'_> {
    fn body(&self) -> Value {
        let mut options = Map::new();
        if let Some(n) = self.num_ctx {
            options.insert("num_ctx".to_owned(), json!(n));
        }
        if let Some(t) = self.temperature {
            options.insert("temperature".to_owned(), json!(t));
        }
        let mut body = Map::new();
        body.insert("model".to_owned(), json!(self.model));
        body.insert(
            "messages".to_owned(),
            Value::Array(
                self.messages
                    .iter()
                    .map(|m| json!({"role": m.role, "content": m.content}))
                    .collect(),
            ),
        );
        body.insert("stream".to_owned(), Value::Bool(true));
        if let Some(think) = self.think {
            body.insert("think".to_owned(), Value::Bool(think));
        }
        if let Some(format) = &self.format {
            body.insert("format".to_owned(), format.clone());
        }
        body.insert("options".to_owned(), Value::Object(options));
        Value::Object(body)
    }
}

/// A client for one Ollama host.
#[derive(Debug, Clone)]
pub struct OllamaChat {
    chat_url: String,
    client: reqwest::Client,
}

impl OllamaChat {
    /// `host` as `OLLAMA_HOST` holds it (empty for unset); an unusable port is the `ValueError`
    /// Python raises when ChatOllama is built.
    pub fn from_host(host: &str) -> Result<Self, String> {
        let base = parse_host(host)?;
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            chat_url: format!("{base}/api/chat"),
            client,
        })
    }

    /// The text Ollama answers with.
    pub async fn chat(&self, request: &ChatRequest<'_>) -> Result<String, OllamaError> {
        let sent = self
            .client
            .post(&self.chat_url)
            .json(&request.body())
            .send()
            .await
            .map_err(|e| OllamaError::Transport(e.to_string()))?;
        let status = sent.status();
        let bytes = sent
            .bytes()
            .await
            .map_err(|e| OllamaError::Transport(e.to_string()))?;
        let text = String::from_utf8_lossy(&bytes);
        if !status.is_success() {
            return Err(response_error(&text, i64::from(status.as_u16())));
        }
        fold_stream(&text)
    }
}

/// `ollama._types.ResponseError(error, status_code)`: a JSON object's `error` stands for the
/// text, anything that is not JSON stands for itself.
fn response_error(error: &str, status: i64) -> OllamaError {
    let shown = match serde_json::from_str::<Value>(error) {
        Ok(Value::Object(map)) => match map.get("error") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => py_repr_value(other),
            None => error.to_owned(),
        },
        Ok(other) => {
            return OllamaError::Malformed(format!(
                "AttributeError: '{}' object has no attribute 'get'",
                py_type_name(&other)
            ));
        }
        Err(_) => error.to_owned(),
    };
    OllamaError::Response {
        error: shown,
        status,
    }
}

/// `ChatResponse(**part)`: a chunk without a `message` that has a `role` is not a chunk.
fn check_chunk(part: &Map<String, Value>) -> Result<(), OllamaError> {
    let refused = |what: &str, kind: &str, input: &Value| {
        OllamaError::Invalid(format!(
            "1 validation error for ChatResponse {what} [type={kind}, input_value={}, input_type={}]",
            py_repr_value(input),
            py_type_name(input)
        ))
    };
    match part.get("message") {
        None => Err(refused(
            "message Field required",
            "missing",
            &Value::Object(part.clone()),
        )),
        Some(Value::Object(message)) if message.contains_key("role") => Ok(()),
        Some(Value::Object(message)) => Err(refused(
            "message.role Field required",
            "missing",
            &Value::Object(message.clone()),
        )),
        Some(other) => Err(refused(
            "message Input should be a valid dictionary or instance of Message",
            "model_type",
            other,
        )),
    }
}

/// The NDJSON reply as the one text ChatOllama's aggregation ends with.
fn fold_stream(body: &str) -> Result<String, OllamaError> {
    let mut lines: Vec<&str> = body.split('\n').collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let mut text = String::new();
    let mut kept_any = false;
    for line in lines {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let part: Value = serde_json::from_str(line).map_err(|e| {
            OllamaError::BadLine(if line.is_empty() {
                "Expecting value: line 1 column 1 (char 0)".to_owned()
            } else {
                e.to_string()
            })
        })?;
        let Value::Object(part) = part else {
            return Err(OllamaError::Malformed(format!(
                "AttributeError: '{}' object has no attribute 'get'",
                py_type_name(&part)
            )));
        };
        if let Some(error) = part.get("error").filter(|v| truthy(v)) {
            let text = match error {
                Value::String(s) => s.clone(),
                other => py_repr_value(other),
            };
            return Err(response_error(&text, -1));
        }
        check_chunk(&part)?;
        let content = part
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let loaded_empty = part.get("done") == Some(&Value::Bool(true))
            && part.get("done_reason").and_then(Value::as_str) == Some("load")
            && content.chars().all(is_py_space);
        if loaded_empty {
            continue;
        }
        text.push_str(content);
        kept_any = true;
    }
    if kept_any {
        Ok(text)
    } else {
        Err(OllamaError::NoData)
    }
}

/// `ollama._client._parse_host`: `host[:port]` or `scheme://host[:port][/path]` as the base of
/// every call. `Err` is what `urlsplit(...).port` raises on a port that is not a number.
fn parse_host(host: &str) -> Result<String, String> {
    let (scheme, hostport, mut port) = match host.split_once("://") {
        Some((scheme, rest)) if !rest.is_empty() => {
            let port = match scheme {
                "http" => 80,
                "https" => 443,
                _ => DEFAULT_PORT,
            };
            (scheme, rest, port)
        }
        _ => ("http", host, DEFAULT_PORT),
    };
    let end = hostport.find(['/', '?', '#']).unwrap_or(hostport.len());
    let (netloc, rest) = hostport.split_at(end);
    let path = rest.split(['?', '#']).next().unwrap_or("");
    let hostinfo = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let (name, port_text) = if let Some((_, bracketed)) = hostinfo.split_once('[') {
        let (name, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
        (name, after.split_once(':').map_or("", |(_, p)| p))
    } else {
        hostinfo.split_once(':').unwrap_or((hostinfo, ""))
    };
    if !port_text.is_empty() {
        if !port_text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "Port could not be cast to integer value as {}",
                crate::verdict_window::py_repr(port_text)
            ));
        }
        let parsed: u64 = port_text.parse().unwrap_or(u64::MAX);
        if parsed > 65535 {
            return Err("Port out of range 0-65535".to_owned());
        }
        if parsed != 0 {
            port = u32::try_from(parsed).unwrap_or(DEFAULT_PORT);
        }
    }
    let name = name.to_lowercase();
    let name = if name.is_empty() {
        "127.0.0.1".to_owned()
    } else if name.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{name}]")
    } else {
        name
    };
    let path = path.trim_matches('/');
    Ok(if path.is_empty() {
        format!("{scheme}://{name}:{port}")
    } else {
        format!("{scheme}://{name}:{port}/{path}")
    })
}

/// One line the way a Python `except` clause prints it: the whitespace folded.
#[must_use]
pub fn one_line(error: &OllamaError) -> String {
    collapse(&error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_parse_as_the_python_client_documents() {
        let table = [
            ("", "http://127.0.0.1:11434"),
            ("1.2.3.4", "http://1.2.3.4:11434"),
            (":56789", "http://127.0.0.1:56789"),
            ("1.2.3.4:56789", "http://1.2.3.4:56789"),
            ("http://1.2.3.4", "http://1.2.3.4:80"),
            ("https://1.2.3.4", "https://1.2.3.4:443"),
            ("https://1.2.3.4:56789", "https://1.2.3.4:56789"),
            ("example.com", "http://example.com:11434"),
            ("example.com/", "http://example.com:11434"),
            ("example.com:56789/", "http://example.com:56789"),
            ("example.com/path", "http://example.com:11434/path"),
            (
                "https://example.com:56789/path",
                "https://example.com:56789/path",
            ),
            ("example.com:56789/path/", "http://example.com:56789/path"),
            (
                "[0001:002:003:0004::1]",
                "http://[0001:002:003:0004::1]:11434",
            ),
            (
                "[0001:002:003:0004::1]:56789/path/",
                "http://[0001:002:003:0004::1]:56789/path",
            ),
            (
                "https://[0001:002:003:0004::1]",
                "https://[0001:002:003:0004::1]:443",
            ),
            (
                "host.docker.internal:11434",
                "http://host.docker.internal:11434",
            ),
        ];
        for (raw, want) in table {
            assert_eq!(parse_host(raw).as_deref(), Ok(want), "{raw:?}");
        }
        assert!(parse_host("host:abc").is_err());
        assert!(parse_host("host:70000").is_err());
    }

    #[test]
    fn a_stream_folds_to_its_text_and_skips_an_empty_load_chunk() {
        let body = concat!(
            r#"{"message":{"role":"assistant","content":"{\"a\""},"done":false}"#,
            "\n",
            r#"{"message":{"role":"assistant","content":": 1}"},"done":false}"#,
            "\n",
            r#"{"message":{"role":"assistant","content":""},"done":true,"done_reason":"stop"}"#,
            "\n",
        );
        assert_eq!(fold_stream(body).as_deref().ok(), Some("{\"a\": 1}"));
        let load =
            r#"{"message":{"role":"assistant","content":" "},"done":true,"done_reason":"load"}"#;
        assert!(matches!(fold_stream(load), Err(OllamaError::NoData)));
        assert!(matches!(fold_stream(""), Err(OllamaError::NoData)));
    }

    #[test]
    fn an_error_line_a_blank_line_and_a_list_are_three_different_ends() {
        let error = fold_stream(r#"{"error": "model 'x' not found"}"#);
        assert!(matches!(
            &error,
            Err(OllamaError::Response { error, status: -1 }) if error == "model 'x' not found"
        ));
        let chunk = r#"{"message":{"role":"assistant","content":"a"},"done":false}"#;
        assert!(matches!(
            fold_stream(&format!("{chunk}\n\n{chunk}\n")),
            Err(OllamaError::BadLine(_))
        ));
        assert!(matches!(
            fold_stream(r#"{"done": false}"#),
            Err(OllamaError::Invalid(m)) if m.contains("message Field required")
        ));
        assert!(matches!(
            fold_stream(r#"{"message": {"content": "a"}}"#),
            Err(OllamaError::Invalid(m)) if m.contains("message.role Field required")
        ));
        assert!(matches!(
            fold_stream("[1]"),
            Err(OllamaError::Malformed(m)) if m.contains("'list'")
        ));
    }

    #[test]
    fn an_error_status_names_the_error_field_or_the_raw_text() {
        assert_eq!(
            response_error(r#"{"error": "boom"}"#, 500).to_string(),
            "ollama._types.ResponseError: boom (status code: 500)"
        );
        assert_eq!(
            response_error("plain text", 502).to_string(),
            "ollama._types.ResponseError: plain text (status code: 502)"
        );
        assert_eq!(
            response_error(r#"{"detail": 1}"#, 400).to_string(),
            "ollama._types.ResponseError: {\"detail\": 1} (status code: 400)"
        );
    }

    #[test]
    fn the_request_carries_only_the_fields_that_are_set() {
        let messages = [Message {
            role: "user",
            content: "hi",
        }];
        let request = ChatRequest {
            model: "m",
            messages: &messages,
            format: Some(json!("json")),
            temperature: Some(0.0),
            num_ctx: Some(16384),
            think: Some(false),
        };
        assert_eq!(
            request.body().to_string(),
            r#"{"format":"json","messages":[{"content":"hi","role":"user"}],"model":"m","options":{"num_ctx":16384,"temperature":0.0},"stream":true,"think":false}"#
        );
        let bare = ChatRequest {
            format: None,
            temperature: None,
            num_ctx: None,
            think: None,
            ..request
        };
        assert_eq!(
            bare.body().to_string(),
            r#"{"messages":[{"content":"hi","role":"user"}],"model":"m","options":{},"stream":true}"#
        );
    }
}
