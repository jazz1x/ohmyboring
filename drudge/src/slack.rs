//! The one Slack client the cards share: `adapters/slack.py` `post_payload` (a `chat.postMessage`)
//! and `WebClient.auth_test()`, each the way `slack_sdk` sends it.
//!
//! The post body is `json.dumps(kwargs)` (ASCII-escaped, insertion order) with the keys the SDK's
//! `chat_postMessage` names in its own order; `auth.test` is an empty form POST. A refusal reads
//! like the `SlackApiError` text, and says which Python exception class it stands for, because
//! the morning card's `main` catches `ValueError` and `OSError` but not the rest.

use crate::card::pyjson::{JsonError, loads};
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
fn body_of(channel: &str, payload: &[(String, J)]) -> J {
    let mut pairs: Vec<(String, J)> = payload
        .iter()
        .filter(|(k, v)| !NAMED.contains(&k.as_str()) && !matches!(v, J::Null))
        .cloned()
        .collect();
    for name in NAMED {
        let value = if name == "channel" {
            Some(J::str(channel))
        } else {
            payload
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
                .filter(|v| !matches!(v, J::Null))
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

/// Which Python exception a failure stands for — `main` of the morning card catches `ValueError`
/// and `OSError` (exit 3) and nothing else (a traceback, exit 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// `URLError`, `TimeoutError`: no answer.
    Os,
    /// `UnicodeDecodeError`, `JSONDecodeError`: an answer that cannot be read.
    Value,
    /// `SlackApiError` and the attribute errors of a reply of the wrong shape.
    Other,
}

/// What a call raised: `str(e)` and the class it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackError {
    pub class: Class,
    pub text: String,
}

impl SlackError {
    fn of(class: Class, text: impl Into<String>) -> Self {
        Self {
            class,
            text: text.into(),
        }
    }
}

/// What the SDK makes of one answer: the object Slack sent, or what it raises. A 200 whose body
/// starts with `{` is parsed by the retry handler first, so a broken one is the bare
/// `JSONDecodeError` and never the SDK's own message.
fn judge(url: &str, status: u16, body: &str) -> Result<Map<String, Value>, SlackError> {
    let refused = |data: &str| SlackError::of(Class::Other, refusal(url, data));
    if status == 200
        && body.starts_with('{')
        && let Err(JsonError::Decode { text, .. }) = loads(body)
    {
        return Err(SlackError::of(Class::Value, text));
    }
    let Ok(parsed) = serde_json::from_str::<Value>(body) else {
        let data = format!(
            "{{'ok': False, 'error': {}}}",
            py_repr(&non_json_message(body))
        );
        return Err(refused(&data));
    };
    let ordered = serde_json::from_str::<Ordered>(body).ok();
    let shown = match &ordered {
        Some(Ordered(pairs)) => dict_repr(pairs),
        None => py_repr_value(&parsed),
    };
    if status != 200 || !truthy(&parsed) {
        return Err(refused(&shown));
    }
    let Value::Object(data) = parsed else {
        return Err(SlackError::of(
            Class::Other,
            format!("'{}' object has no attribute 'get'", py_type_name(&parsed)),
        ));
    };
    if !data.get("ok").is_some_and(truthy) {
        return Err(refused(&shown));
    }
    Ok(data)
}

/// What one request carries: a JSON body (`chat.postMessage`) or none (`auth.test`, a form POST
/// with no fields).
enum Body {
    Json(String),
    Empty,
    /// A GET with its query string (`conversations.history`).
    Query(String),
}

/// Which part of `SLACK_BOT_TOKEN` a call sends. The morning and weekly cards hand the whole value
/// to `WebClient(token=…)`; the press plugin (`boring-card`) reads a comma list as hermes's
/// multi-workspace setting and sends its first token. Each keeps what its Python does.
#[derive(Clone, Copy)]
enum Token {
    Whole,
    First,
}

/// The first non-empty, trimmed token of a comma list (`""` when there is none).
fn first_token(raw: &str) -> &str {
    raw.split(',')
        .map(str::trim)
        .find(|t| !t.is_empty())
        .unwrap_or("")
}

/// One Web API call: the retry-once-on-a-connection-error, the wording of a refusal, the class of
/// every failure. The callers have checked the token.
async fn call(
    env: &Env,
    token: Token,
    method: &str,
    body: Body,
) -> Result<Map<String, Value>, SlackError> {
    call_text(env, token, method, body)
        .await
        .map(|(data, _)| data)
}

/// [`call`], and the answer's own text as well, for the caller that keeps the order of its keys.
async fn call_text(
    env: &Env,
    which: Token,
    method: &str,
    body: Body,
) -> Result<(Map<String, Value>, String), SlackError> {
    let raw = env.get("SLACK_BOT_TOKEN").unwrap_or_default();
    let token = match which {
        Token::Whole => raw,
        Token::First => first_token(raw),
    };
    let api = env.nonempty("BORING_SLACK_API_URL").unwrap_or(DEFAULT_API);
    let url = format!("{}/{method}", api.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .connect_timeout(TIMEOUT)
        .read_timeout(TIMEOUT)
        .build()
        .map_err(|e| SlackError::of(Class::Other, e.to_string()))?;
    let mut attempt = 0;
    let response = loop {
        let request = match &body {
            Body::Json(text) => client
                .post(&url)
                .bearer_auth(token)
                .header("content-type", "application/json;charset=utf-8")
                .body(text.clone()),
            Body::Empty => client
                .post(&url)
                .bearer_auth(token)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(String::new()),
            Body::Query(query) => client.get(format!("{url}?{query}")).bearer_auth(token),
        };
        match request.send().await {
            Ok(r) => break r,
            Err(e) if e.is_timeout() => return Err(SlackError::of(Class::Os, "timed out")),
            Err(_) if attempt == 0 => {
                attempt += 1;
                tokio::time::sleep(RETRY_PAUSE).await;
            }
            Err(e) => {
                return Err(SlackError::of(Class::Os, format!("<urlopen error {e}>")));
            }
        }
    };
    let status = response.status().as_u16();
    let bytes = response
        .bytes()
        .await
        .map_err(|e| SlackError::of(Class::Os, e.to_string()))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| SlackError::of(Class::Value, utf8_error_text(&bytes, &e)))?;
    judge(&url, status, text).map(|data| (data, text.to_owned()))
}

/// `chat_update(channel=, ts=, blocks=)`: the blocks as given, in the order given.
pub async fn chat_update(
    env: &Env,
    channel: &str,
    ts: &str,
    blocks: &[J],
) -> Result<(), SlackError> {
    let body = J::obj([
        ("channel", J::str(channel)),
        ("ts", J::str(ts)),
        ("blocks", J::Arr(blocks.to_vec())),
    ]);
    call(
        env,
        Token::First,
        "chat.update",
        Body::Json(dumps(&body, true, false)),
    )
    .await
    .map(|_| ())
}

/// `views_open(trigger_id=, view=)`.
pub async fn views_open(env: &Env, trigger_id: &str, view: &J) -> Result<(), SlackError> {
    let body = J::obj([("trigger_id", J::str(trigger_id)), ("view", view.clone())]);
    call(
        env,
        Token::First,
        "views.open",
        Body::Json(dumps(&body, true, false)),
    )
    .await
    .map(|_| ())
}

/// `chat_postMessage(channel=, blocks=, text=)` to the channel the press came from; the answer's
/// `ts`.
pub async fn post_to(
    env: &Env,
    channel: &str,
    blocks: &[J],
    text: &str,
) -> Result<Value, SlackError> {
    let body = J::obj([
        ("channel", J::str(channel)),
        ("text", J::str(text)),
        ("blocks", J::Arr(blocks.to_vec())),
    ]);
    let data = call(
        env,
        Token::First,
        "chat.postMessage",
        Body::Json(dumps(&body, true, false)),
    )
    .await?;
    Ok(data.get("ts").cloned().unwrap_or(Value::Null))
}

/// `conversations_history(channel=, latest=ts, inclusive=True, limit=1)`: the answer's own text,
/// for a reader that keeps the order of its keys.
pub async fn history_text(env: &Env, channel: &str, latest: &str) -> Result<String, SlackError> {
    let query = format!(
        "channel={}&inclusive=1&limit=1&latest={}",
        crate::card::door::quote_but(channel, ""),
        crate::card::door::quote_but(latest, "")
    );
    call_text(
        env,
        Token::First,
        "conversations.history",
        Body::Query(query),
    )
    .await
    .map(|(_, text)| text)
}

/// Post one payload to `SLACK_CARD_CHANNEL`; the callers have checked the token and the channel.
/// The answer's `ts`: `resp["ts"]` is `data.get`, so an answer without one is a ts of null.
pub async fn post_payload(env: &Env, payload: &Map<String, Value>) -> Result<Value, SlackError> {
    let pairs: Vec<(String, J)> = payload
        .iter()
        .map(|(k, v)| (k.clone(), J::from_value(v)))
        .collect();
    post_ordered(env, &pairs).await
}

/// [`post_payload`] for a payload whose keys, nested ones included, keep the order its caller
/// built them in — the bytes of a card are compared as they were written.
pub async fn post_ordered(env: &Env, payload: &[(String, J)]) -> Result<Value, SlackError> {
    let channel = env.get("SLACK_CARD_CHANNEL").unwrap_or_default();
    let body = dumps(&body_of(channel, payload), true, false);
    let data = call(env, Token::Whole, "chat.postMessage", Body::Json(body)).await?;
    Ok(data.get("ts").cloned().unwrap_or(Value::Null))
}

/// `WebClient(token=…).auth_test()`: the token is good, or the call says why not.
pub async fn auth_test(env: &Env) -> Result<(), SlackError> {
    call(env, Token::Whole, "auth.test", Body::Empty)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_token_list_sends_its_first_non_empty_token() {
        assert_eq!(first_token("xoxb-a"), "xoxb-a");
        assert_eq!(first_token(" xoxb-a , xoxb-b"), "xoxb-a");
        // the plugin sends an empty token here; sending the next one is the better answer
        assert_eq!(first_token(" , xoxb-b"), "xoxb-b");
        assert_eq!(first_token(",,"), "");
        assert_eq!(first_token(""), "");
    }

    #[test]
    fn the_body_puts_unnamed_keys_first_and_drops_nulls() {
        let payload =
            json!({"blocks": [], "extra": 1, "text": "t", "unfurl_media": false, "gone": null});
        let Value::Object(map) = payload else { return };
        let pairs: Vec<(String, J)> = map
            .iter()
            .map(|(k, v)| (k.clone(), J::from_value(v)))
            .collect();
        assert_eq!(
            dumps(&body_of("C1", &pairs), true, false),
            r#"{"extra": 1, "channel": "C1", "text": "t", "blocks": [], "unfurl_media": false}"#
        );
    }

    #[test]
    fn a_refusal_reads_like_the_sdk_error() {
        let refused = |text: &str| Err(SlackError::of(Class::Other, text));
        assert_eq!(
            judge(
                "http://h/chat.postMessage",
                200,
                r#"{"ok": false, "error": "channel_not_found"}"#
            ),
            refused(
                "The request to the Slack API failed. (url: http://h/chat.postMessage)\nThe server responded with: {'ok': False, 'error': 'channel_not_found'}"
            )
        );
        assert_eq!(
            judge("u", 200, r#"{"ok": true, "ts": "1.5"}"#)
                .ok()
                .and_then(|d| d.get("ts").cloned()),
            Some(json!("1.5"))
        );
        assert_eq!(
            judge("u", 200, "[1]"),
            refused("'list' object has no attribute 'get'")
        );
        assert!(judge("u", 500, r#"{"ok": true, "ts": "1"}"#).is_err());
    }

    #[test]
    fn a_broken_object_on_a_200_is_the_json_error_and_other_text_is_the_sdk_message() {
        let broken = judge("u", 200, "{broken");
        assert_eq!(
            broken,
            Err(SlackError::of(
                Class::Value,
                "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)"
            ))
        );
        let html = judge("http://h/auth.test", 200, "<html>");
        assert_eq!(html.err().map(|e| e.class), Some(Class::Other));
        assert_eq!(
            judge("http://h/auth.test", 500, "{broken")
                .err()
                .map(|e| e.class),
            Some(Class::Other)
        );
    }
}
