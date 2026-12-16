//! `adapters/slack.py` `post_payload` — one `chat.postMessage` the way `slack_sdk` sends it.
//!
//! The body is `json.dumps(kwargs)` (ASCII-escaped, insertion order) with the keys the SDK's
//! `chat_postMessage` names in its own order; a refusal reads like the `SlackApiError` text.

use crate::hook::Env;
use crate::hook::pyfmt::{J, dumps, py_repr_value, py_type_name, truthy, utf8_error_text};
use crate::verdict_window::py_repr;
use serde::Deserialize;
use serde::de::{MapAccess, Visitor};
use serde_json::{Map, Value};
use std::time::Duration;

const DEFAULT_API: &str = "https://slack.com/api";
const TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_PAUSE: Duration = Duration::from_millis(500);

/// The parameters `WebClient.chat_postMessage` names, in the order it puts them in the body.
const NAMED: [&str; 18] = [
    "channel",
    "text",
    "as_user",
    "attachments",
    "blocks",
    "thread_ts",
    "reply_broadcast",
    "unfurl_links",
    "unfurl_media",
    "container_id",
    "icon_emoji",
    "icon_url",
    "mrkdwn",
    "link_names",
    "username",
    "parse",
    "metadata",
    "markdown_text",
];

/// `chat_postMessage(channel=channel, **payload)`: keys it does not name come first, then the
/// named ones in its order; a null is dropped.
fn body_of(channel: &str, payload: &Map<String, Value>) -> J {
    let mut pairs: Vec<(String, J)> = payload
        .iter()
        .filter(|(k, v)| !NAMED.contains(&k.as_str()) && !v.is_null())
        .map(|(k, v)| (k.clone(), J::from_value(v)))
        .collect();
    for name in NAMED {
        let value = if name == "channel" {
            Some(J::str(channel))
        } else {
            payload
                .get(name)
                .filter(|v| !v.is_null())
                .map(J::from_value)
        };
        if let Some(value) = value {
            pairs.push((name.to_owned(), value));
        }
    }
    J::Obj(pairs)
}

/// The top-level object with its keys in the order the server wrote them; `repr(dict)` shows
/// that order and `serde_json::Map` would sort it.
struct Ordered(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Pairs;
        impl<'de> Visitor<'de> for Pairs {
            type Value = Ordered;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Ordered, A::Error> {
                let mut pairs: Vec<(String, Value)> = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, Value>()? {
                    // A repeated key keeps its first place and takes the last value, as a dict does.
                    match pairs.iter_mut().find(|(seen, _)| *seen == k) {
                        Some(slot) => slot.1 = v,
                        None => pairs.push((k, v)),
                    }
                }
                Ok(Ordered(pairs))
            }
        }
        d.deserialize_map(Pairs)
    }
}

fn dict_repr(pairs: &[(String, Value)]) -> String {
    let body: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{}: {}", py_repr(k), py_repr_value(v)))
        .collect();
    format!("{{{}}}", body.join(", "))
}

/// `_build_unexpected_body_error_message` — what the SDK says of a body that is not JSON.
fn non_json_message(body: &str) -> String {
    let joined: String = body
        .replace('\r', "\n")
        .split('\n')
        .map(|l| crate::hook::pyfmt::strip(l).to_owned())
        .collect();
    let shown = if joined.chars().count() > 100 {
        format!("{}...", joined.chars().take(100).collect::<String>())
    } else {
        joined
    };
    format!("Received a response in a non-JSON format: {shown}")
}

fn refusal(url: &str, data: &str) -> String {
    format!("The request to the Slack API failed. (url: {url})\nThe server responded with: {data}")
}

/// What the SDK makes of one answer: the `ts` of a posted message, or the text it raises with.
fn judge(url: &str, status: u16, body: &str) -> Result<Value, String> {
    let Ok(parsed) = serde_json::from_str::<Value>(body) else {
        let data = format!(
            "{{'ok': False, 'error': {}}}",
            py_repr(&non_json_message(body))
        );
        return Err(refusal(url, &data));
    };
    let ordered = serde_json::from_str::<Ordered>(body).ok();
    let shown = match &ordered {
        Some(Ordered(pairs)) => dict_repr(pairs),
        None => py_repr_value(&parsed),
    };
    if status != 200 || !truthy(&parsed) {
        return Err(refusal(url, &shown));
    }
    let Value::Object(data) = &parsed else {
        return Err(format!(
            "'{}' object has no attribute 'get'",
            py_type_name(&parsed)
        ));
    };
    if !data.get("ok").is_some_and(truthy) {
        return Err(refusal(url, &shown));
    }
    // `SlackResponse.__getitem__` is `data.get`, so an answer without a ts is a ts of None.
    Ok(data.get("ts").cloned().unwrap_or(Value::Null))
}

/// Post one payload to `SLACK_CARD_CHANNEL`; the callers have checked the token and the channel.
/// A connection error is tried once more, as the SDK's default retry handler does.
pub async fn post_payload(env: &Env, payload: &Map<String, Value>) -> Result<Value, String> {
    let channel = env.get("SLACK_CARD_CHANNEL").unwrap_or_default();
    let token = env.get("SLACK_BOT_TOKEN").unwrap_or_default();
    let api = env.nonempty("BORING_SLACK_API_URL").unwrap_or(DEFAULT_API);
    let url = format!("{}/chat.postMessage", api.trim_end_matches('/'));
    let body = dumps(&body_of(channel, payload), true, false);
    let client = reqwest::Client::builder()
        .connect_timeout(TIMEOUT)
        .read_timeout(TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let mut attempt = 0;
    let response = loop {
        let sent = client
            .post(&url)
            .header("content-type", "application/json;charset=utf-8")
            .bearer_auth(token)
            .body(body.clone())
            .send()
            .await;
        match sent {
            Ok(r) => break r,
            Err(e) if e.is_timeout() => return Err("timed out".to_owned()),
            Err(_) if attempt == 0 => {
                attempt += 1;
                tokio::time::sleep(RETRY_PAUSE).await;
            }
            Err(e) => return Err(format!("<urlopen error {e}>")),
        }
    };
    let status = response.status().as_u16();
    let bytes = response.bytes().await.map_err(|e| e.to_string())?;
    let text = std::str::from_utf8(&bytes).map_err(|e| utf8_error_text(&bytes, &e))?;
    judge(&url, status, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_body_puts_unnamed_keys_first_and_drops_nulls() {
        let payload =
            json!({"blocks": [], "extra": 1, "text": "t", "unfurl_media": false, "gone": null});
        let Value::Object(map) = payload else { return };
        assert_eq!(
            dumps(&body_of("C1", &map), true, false),
            r#"{"extra": 1, "channel": "C1", "text": "t", "blocks": [], "unfurl_media": false}"#
        );
    }

    #[test]
    fn a_refusal_reads_like_the_sdk_error() {
        assert_eq!(
            judge("http://h/chat.postMessage", 200, r#"{"ok": false, "error": "channel_not_found"}"#),
            Err("The request to the Slack API failed. (url: http://h/chat.postMessage)\nThe server responded with: {'ok': False, 'error': 'channel_not_found'}".to_owned())
        );
        assert_eq!(judge("u", 200, r#"{"ok": true}"#), Ok(Value::Null));
        assert_eq!(
            judge("u", 200, r#"{"ok": true, "ts": "1.5"}"#),
            Ok(json!("1.5"))
        );
        assert_eq!(
            judge("u", 200, "[1]"),
            Err("'list' object has no attribute 'get'".to_owned())
        );
        assert!(judge("u", 500, r#"{"ok": true, "ts": "1"}"#).is_err());
    }
}
