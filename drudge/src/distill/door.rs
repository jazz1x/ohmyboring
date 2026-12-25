//! The door's `remember` tool, called as `adapters/engine.call_remember` does: one JSON-RPC
//! `tools/call` POST to `{door}/mcp`, a bounded number of retries for a transient failure.

use super::note::Note;
use super::text::py_int;
use crate::hook::pyfmt::{J, dumps, py_type_name};
use crate::hook::{Crash, Env, Outcome};
use crate::verdict_window::py_repr;
use serde_json::Value;
use std::time::Duration;

const RETRIES_DEFAULT: i64 = 2;
const TIMEOUT_DEFAULT: i64 = 45;

/// `RememberOutcome(ok, status)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remembered {
    pub ok: bool,
    pub status: &'static str,
}

const FAILED: Remembered = Remembered {
    ok: false,
    status: "failed",
};

/// What a session adds to the note when it is remembered.
#[derive(Debug, Clone, Copy)]
pub struct SessionRef<'a> {
    pub session_id: &'a str,
    /// Transcript time the text starts after / ends at (`int()` of it goes to the door).
    pub since: Option<f64>,
    pub until: Option<f64>,
}

fn int_env(env: &Env, name: &str, default: i64) -> Result<i64, Crash> {
    match env.nonempty(name) {
        None => Ok(default),
        Some(raw) => py_int(raw).ok_or_else(|| {
            Crash(format!(
                "ValueError: invalid literal for int() with base 10: {}",
                py_repr(raw)
            ))
        }),
    }
}

/// `str(int(seconds))`.
fn whole_seconds(secs: f64) -> Result<String, Crash> {
    if secs.is_nan() {
        return Err(Crash(
            "ValueError: cannot convert float NaN to integer".to_owned(),
        ));
    }
    if secs.is_infinite() {
        return Err(Crash(
            "OverflowError: cannot convert float infinity to integer".to_owned(),
        ));
    }
    Ok(format!("{:.0}", secs.trunc()))
}

fn strings(items: &[String]) -> J {
    J::Arr(items.iter().map(J::str).collect())
}

/// The request body, in the key order Python's dict gives it.
fn request_body(
    note: &Note,
    origin: &str,
    repo: &str,
    session: &SessionRef<'_>,
) -> Result<String, Crash> {
    let note_json = note.json();
    let claims = match &note_json {
        J::Obj(pairs) => pairs
            .iter()
            .find(|(k, _)| k == "claims")
            .map_or(J::Arr(Vec::new()), |(_, v)| v.clone()),
        _ => J::Arr(Vec::new()),
    };
    let mut arguments = vec![
        ("title", J::str(&note.title)),
        ("body", J::str(&note.body)),
        ("origin", J::str(origin)),
        ("repo", J::str(repo)),
        ("tags", strings(&note.tags)),
        ("tools", strings(&note.tools)),
        ("concepts", strings(&note.concepts)),
        ("claims", claims),
    ];
    if !session.session_id.is_empty() {
        arguments.push(("omb_session_id", J::str(session.session_id)));
    }
    if let Some(since) = session.since {
        arguments.push(("omb_session_since", J::str(whole_seconds(since)?)));
    }
    if let Some(until) = session.until {
        arguments.push(("omb_session_until", J::str(whole_seconds(until)?)));
    }
    let body = J::obj([
        ("jsonrpc", J::str("2.0")),
        ("id", J::Int(1)),
        ("method", J::str("tools/call")),
        (
            "params",
            J::obj([
                ("name", J::str("remember")),
                (
                    "arguments",
                    J::Obj(
                        arguments
                            .into_iter()
                            .map(|(k, v)| (k.to_owned(), v))
                            .collect(),
                    ),
                ),
            ]),
        ),
    ]);
    Ok(dumps(&body, true, false))
}

/// `_read_remember_reply`: what the door said, as ok and a status.
fn read_reply(data: &Value, out: &mut Outcome) -> Result<Remembered, Crash> {
    let Some(data) = data.as_object() else {
        return Err(Crash(format!(
            "AttributeError: '{}' object has no attribute 'get'",
            py_type_name(data)
        )));
    };
    if let Some(error) = data.get("error").filter(|e| crate::hook::pyfmt::truthy(e)) {
        out.warn(&format!(
            "[distill-session] remember error: {}",
            crate::hook::pyfmt::py_repr_value(error)
        ));
        let refused = error
            .get("data")
            .and_then(|d| d.get("outcome"))
            .and_then(Value::as_str)
            == Some("refused");
        return Ok(Remembered {
            ok: false,
            status: if refused { "refused" } else { "failed" },
        });
    }
    let empty = serde_json::Map::new();
    let result = match data.get("result") {
        None => &empty,
        Some(Value::Object(map)) => map,
        Some(other) => {
            return Err(Crash(format!(
                "AttributeError: '{}' object has no attribute 'get'",
                py_type_name(other)
            )));
        }
    };
    let mut text = String::new();
    if let Some(Value::Array(content)) = result.get("content") {
        for item in content {
            let Some(item) = item.as_object() else {
                continue;
            };
            if item.get("type").and_then(Value::as_str) != Some("text") {
                continue;
            }
            match item.get("text") {
                None => {}
                Some(Value::String(s)) => text.push_str(s),
                Some(other) => {
                    return Err(Crash(format!(
                        "TypeError: can only concatenate str (not \"{}\") to str",
                        py_type_name(other)
                    )));
                }
            }
        }
    }
    out.warn(&format!("[distill-session] {text}"));
    if text.contains("skipped — duplicate") {
        return Ok(Remembered {
            ok: true,
            status: "duplicate",
        });
    }
    if text.contains("remembered") {
        return Ok(Remembered {
            ok: true,
            status: "remembered",
        });
    }
    Ok(FAILED)
}

enum Attempt {
    Reply(Value),
    /// A transient failure: wait and try again if any try is left.
    Transient(String),
    /// Anything else the transport can say: not worth another try.
    Final,
}

async fn post_once(client: &reqwest::Client, url: &str, body: &str, out: &mut Outcome) -> Attempt {
    let sent = client
        .post(url)
        .header("content-type", "application/json")
        .body(body.to_owned())
        .send()
        .await;
    let resp = match sent {
        Ok(r) => r,
        Err(e) => return Attempt::Transient(e.to_string()),
    };
    let status = resp.status();
    if status.is_server_error() {
        return Attempt::Transient(format!("HTTP {}", status.as_u16()));
    }
    if !status.is_success() {
        out.warn(&format!(
            "[distill-session] remember call failed: HTTP Error {}: {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or_default()
        ));
        return Attempt::Final;
    }
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) if e.is_timeout() => return Attempt::Transient(e.to_string()),
        Err(e) => {
            out.warn(&format!("[distill-session] remember call failed: {e}"));
            return Attempt::Final;
        }
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) => Attempt::Reply(v),
        Err(e) => {
            out.warn(&format!("[distill-session] remember call failed: {e}"));
            Attempt::Final
        }
    }
}

/// `call_remember`: write the note through the door. Retries 5xx, connection errors and timeouts
/// `DISTILL_REMEMBER_RETRIES` times (2), waiting 1 s, 2 s, …; a 4xx, a JSON-RPC error or a reply
/// that does not say "remembered" is not retried.
pub async fn call_remember(
    env: &Env,
    out: &mut Outcome,
    note: &Note,
    origin: &str,
    repo: &str,
    session: &SessionRef<'_>,
) -> Result<Remembered, Crash> {
    let body = request_body(note, origin, repo, session)?;
    let url = format!("{}/mcp", env.door_url().trim_end_matches('/'));
    let max_retries = int_env(env, "DISTILL_REMEMBER_RETRIES", RETRIES_DEFAULT)?;
    let timeout = int_env(env, "DISTILL_REMEMBER_TIMEOUT", TIMEOUT_DEFAULT)?;
    let span = Duration::from_secs(u64::try_from(timeout).unwrap_or(0));
    let client = reqwest::Client::builder()
        .connect_timeout(span)
        .read_timeout(span)
        .build()
        .map_err(|e| Crash(format!("RuntimeError: http client: {e}")))?;
    let mut attempt = 0_i64;
    while attempt <= max_retries {
        match post_once(&client, &url, &body, out).await {
            Attempt::Reply(data) => return read_reply(&data, out),
            Attempt::Final => return Ok(FAILED),
            Attempt::Transient(why) if attempt < max_retries => {
                out.warn(&format!(
                    "[distill-session] remember attempt {} failed transiently ({why}), retrying...",
                    attempt + 1
                ));
                tokio::time::sleep(Duration::from_secs(1_u64 << attempt)).await;
                attempt += 1;
            }
            Attempt::Transient(why) => {
                out.warn(&format!(
                    "[distill-session] remember call failed after {} attempts: {why}",
                    max_retries + 1
                ));
                return Ok(FAILED);
            }
        }
    }
    Ok(FAILED)
}
