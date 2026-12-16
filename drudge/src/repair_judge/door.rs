//! The run's three reads of the door (`_live_groups` · `_live_events` · `_live_samples`).
//!
//! A door that does not answer, answers with an error status or with something that is not the
//! promised JSON is a refusal (`OSError` in Python), never an empty list: a judgment window read
//! as empty would send every group to the model a second time. The URL is the base as given — a
//! trailing slash stays, as in Python.

use super::{DOOR_GROUP_LIMIT, EVENTS_LIMIT, Group, Stop};
use crate::events_cli::{in_progress_text, refused_timeout};
use crate::hook::pyfmt::{py_repr_value, py_type_name, truthy, utf8_error_text};
use serde_json::{Map, Value};
use std::fmt::Write as _;
use std::time::Duration;

pub(super) struct Door {
    base: String,
    /// The client, or what a request must say instead: a timeout the socket layer cannot take.
    client: Result<reqwest::Client, String>,
}

/// `urllib.parse.quote_plus`: letters, digits and `_.-~` stay, a space is `+`, the rest `%XX`.
fn quote_plus(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            other => {
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

fn no_get(payload: &Value) -> Stop {
    Stop::Crashed(format!(
        "AttributeError: '{}' object has no attribute 'get'",
        py_type_name(payload)
    ))
}

fn object(payload: &Value) -> Result<&Map<String, Value>, Stop> {
    payload.as_object().ok_or_else(|| no_get(payload))
}

impl Door {
    /// `timeout_secs` is `CARD_ENGINE_TIMEOUT`; a value a socket cannot take fails the first
    /// request the way Python's does.
    pub(super) fn new(base: &str, timeout_secs: f64) -> Result<Self, String> {
        let client = match refused_timeout(timeout_secs) {
            Ok(false) => {
                let span = Duration::from_secs_f64(timeout_secs);
                Ok(reqwest::Client::builder()
                    .connect_timeout(span)
                    .read_timeout(span)
                    .build()
                    .map_err(|e| e.to_string())?)
            }
            Ok(true) => Err(in_progress_text()),
            Err(why) => Err(why),
        };
        Ok(Self {
            base: base.to_owned(),
            client,
        })
    }

    async fn get(&self, url: &str) -> Result<Value, Stop> {
        let client = match &self.client {
            Ok(client) => client,
            Err(why) if why.starts_with("OverflowError") => {
                return Err(Stop::Crashed(why.clone()));
            }
            Err(why) => {
                let text = why.strip_prefix("ValueError: ").unwrap_or(why);
                return Err(Stop::Refused(format!("{url}: {text}")));
            }
        };
        let why = |text: String| Stop::Refused(format!("{url}: {text}"));
        let timed_out = |e: &reqwest::Error, otherwise: String| {
            if e.is_timeout() {
                "timed out".to_owned()
            } else {
                otherwise
            }
        };
        let response = client
            .get(url)
            .send()
            .await
            .map_err(|e| why(timed_out(&e, format!("<urlopen error {e}>"))))?;
        let status = response.status();
        if !status.is_success() {
            return Err(why(format!(
                "HTTP Error {}: {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or_default()
            )));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| why(timed_out(&e, e.to_string())))?;
        let text = std::str::from_utf8(&bytes).map_err(|e| why(utf8_error_text(&bytes, &e)))?;
        serde_json::from_str(text).map_err(|e| why(e.to_string()))
    }

    /// `GET /repairs/split-subjects`: the groups, most rows first, the dict ones only.
    pub(super) async fn groups(&self) -> Result<Vec<Group>, Stop> {
        let url = format!(
            "{}/repairs/split-subjects?limit={DOOR_GROUP_LIMIT}",
            self.base
        );
        let payload = self.get(&url).await?;
        match object(&payload)?.get("groups") {
            Some(Value::Array(items)) => {
                Ok(items.iter().filter_map(Value::as_object).cloned().collect())
            }
            _ => Err(Stop::Refused(format!(
                "{url}: groups 가 없다: {}",
                py_repr_value(&payload)
            ))),
        }
    }

    /// `GET /events` of one event name over the last `hours`. A window the door says it clipped
    /// is a refusal.
    pub(super) async fn events(&self, name: &str, hours: u32) -> Result<Vec<Value>, Stop> {
        let url = format!(
            "{}/events?event={name}&since_hours={hours}&limit={EVENTS_LIMIT}",
            self.base
        );
        let payload = self.get(&url).await?;
        let map = object(&payload)?;
        if map.get("maybe_truncated").is_some_and(truthy) {
            return Err(Stop::Refused(format!(
                "/events?event={name}&since_hours={hours} maybe_truncated=true — a clipped judgment window cannot tell judged groups from fresh ones"
            )));
        }
        match map.get("entries") {
            Some(Value::Array(items)) => Ok(items.clone()),
            _ => Err(Stop::Refused(format!(
                "{url}: entries 가 없다: {}",
                py_repr_value(&payload)
            ))),
        }
    }

    /// `GET /repairs/split-subjects/samples`: the facts under one group's spellings.
    pub(super) async fn samples(&self, variants: &[String]) -> Result<Vec<Value>, Stop> {
        let query: Vec<String> = variants
            .iter()
            .map(|v| format!("variant={}", quote_plus(v)))
            .collect();
        let url = format!(
            "{}/repairs/split-subjects/samples?{}",
            self.base,
            query.join("&")
        );
        let payload = self.get(&url).await?;
        match object(&payload)?.get("samples") {
            Some(Value::Array(items)) => Ok(items.clone()),
            _ => Err(Stop::Refused(format!(
                "{url}: samples 가 없다: {}",
                py_repr_value(&payload)
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_value_is_quoted_the_way_urlencode_quotes_it() {
        assert_eq!(quote_plus("next step"), "next+step");
        assert_eq!(quote_plus("a&b=c/d~e_f.g-h"), "a%26b%3Dc%2Fd~e_f.g-h");
        assert_eq!(quote_plus("한글+x"), "%ED%95%9C%EA%B8%80%2Bx");
    }
}
