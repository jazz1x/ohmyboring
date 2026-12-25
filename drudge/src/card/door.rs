//! The door as the card's Python reaches it: one base URL read two ways, JSON GETs, the engine
//! register POSTs (`{"project": …}`) and the `/events` windows.
//!
//! `BORING_DOOR_URL` is used as given by `omb_env.door_url()` (the events read keeps a trailing
//! slash) and with its trailing slashes cut by `_door_url()` and `DrudgeClient` (everything else).

use super::Stop;
use super::py::Py;
use super::wire::{Wire, door_json, engine_post};
use crate::hook::Env;
use crate::hook::pyfmt::{J, dumps};

/// `/events`' own page limit.
const EVENTS_LIMIT: u32 = 1000;

/// `retriever._TIMEOUT`: `/search` has a clock of its own.
const SEARCH_TIMEOUT_SECS: f64 = 30.0;

pub struct Door {
    wire: Wire,
    search_wire: Wire,
    /// `omb_env.door_url()`.
    raw: String,
    /// `_door_url()`: no trailing slash.
    base: String,
}

/// `urllib.parse.quote(text)`: letters, digits and `_.-~/` stay, the rest is `%XX` of its UTF-8.
pub fn quote(text: &str) -> String {
    quote_but(text, "/")
}

/// `urllib.parse.quote(text, safe=safe)`: letters, digits, `_.-~` and the bytes of `safe` stay.
pub fn quote_but(text: &str, safe: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(char::from(byte));
            }
            other if safe.as_bytes().contains(&other) => out.push(char::from(other)),
            other => {
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

impl Door {
    /// `timeout_secs` is `CARD_ENGINE_TIMEOUT`.
    pub fn new(env: &Env, timeout_secs: f64) -> Result<Self, String> {
        let raw = env.door_url();
        let base = raw.trim_end_matches('/').to_owned();
        Ok(Self {
            wire: Wire::new(timeout_secs)?,
            search_wire: Wire::new(SEARCH_TIMEOUT_SECS)?,
            raw,
            base,
        })
    }

    pub fn wire(&self) -> &Wire {
        &self.wire
    }

    pub fn search_wire(&self) -> &Wire {
        &self.search_wire
    }

    /// The door's base with its trailing slashes cut (`_door_url()`).
    pub fn base(&self) -> &str {
        &self.base
    }

    /// `_door_json(f"{_door_url()}{path}")`.
    pub async fn json(&self, path: &str) -> Result<Py, Stop> {
        door_json(&self.wire, &format!("{}{path}", self.base)).await
    }

    /// `_live_fetch(path, project)`: the engine register POST. The project is always sent, even
    /// empty: the engine reads `""` as "unassigned documents only".
    pub async fn fetch(&self, path: &str, project: &str) -> Result<Py, Stop> {
        let body = dumps(&J::obj([("project", J::str(project))]), true, false);
        engine_post(&self.wire, &format!("{}{path}", self.base), body).await
    }

    /// `_live_events(name, hours)`: the entries of `GET /events`; a window the door says it
    /// clipped is a refusal.
    pub async fn events(&self, name: &str, hours: i64) -> Result<Py, Stop> {
        let url = format!(
            "{}/events?event={}&since_hours={hours}&limit={EVENTS_LIMIT}",
            self.raw,
            quote(name)
        );
        let payload = door_json(&self.wire, &url).await?;
        if payload
            .get("maybe_truncated")
            .map_err(super::py::Exc::crash)?
            .is_some_and(Py::truthy)
        {
            return Err(Stop::Refused(format!(
                "/events?event={name}&since_hours={hours} maybe_truncated=true — a clipped judged-history window cannot ground 판정 suppression"
            )));
        }
        payload
            .item("entries")
            .cloned()
            .map_err(super::py::Exc::crash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_leaves_the_slash_and_escapes_the_rest() {
        assert_eq!(quote("a b/c~d"), "a%20b/c~d");
        assert_eq!(quote("한&+"), "%ED%95%9C%26%2B");
        assert_eq!(quote_but("a/b c", ""), "a%2Fb%20c");
    }
}
