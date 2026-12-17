//! What a press does to the outside world (`card_effects._live_*` and `card_delegate.fetch_events`):
//! the event log, the door's `/consumption` · `/handover` · `/repairs/*` · `/events`, and the
//! Slack calls that edit the card. One request each, no retry, the clocks the Python ones have.

use super::types::{Effect, OWNER, Record, RepairResult, RowRef};
use crate::card::door::quote;
use crate::card::py::Py;
use crate::card::pyjson::loads;
use crate::card::types::RepairKind;
use crate::card::wire::{Full, Reply, Wire, decode};
use crate::card::{Stop, env_float};
use crate::hook::events;
use crate::hook::pyfmt::{J, dumps};
use crate::hook::{Env, Outcome};
use chrono::{DateTime, Utc};

/// `/events`' own page limit.
const EVENTS_LIMIT: u32 = 1000;
const COMPONENT: &str = "slack-card";
const OWNER_TOKEN_HEADER: &str = "X-Boring-Owner-Token";

pub struct Live<'a> {
    pub env: &'a Env,
    pub now: DateTime<Utc>,
    engine: Wire,
    repair: Wire,
    /// `omb_env.door_url()`, as given.
    raw: String,
    /// The same with its trailing slashes cut.
    base: String,
}

fn stop_text(stop: Stop) -> String {
    match stop {
        Stop::Refused(why) | Stop::Crashed(why) => why,
    }
}

impl<'a> Live<'a> {
    pub fn new(env: &'a Env, now: DateTime<Utc>) -> Result<Self, String> {
        let engine = env_float(env, "CARD_ENGINE_TIMEOUT", 30.0)?;
        let repair = env_float(env, "CARD_REPAIR_TIMEOUT", 600.0)?;
        Self::with_timeouts(env, now, engine, repair)
    }

    /// [`Live::new`] for a press that is already refused for a bad setting: the settings that do
    /// not parse fall back to their defaults, so the refusal can still be recorded as a 사건.
    pub fn lenient(env: &'a Env, now: DateTime<Utc>) -> Result<Self, String> {
        let sane = |name: &str, default: f64| {
            env_float(env, name, default)
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 3600.0)
                .unwrap_or(default)
        };
        let engine = sane("CARD_ENGINE_TIMEOUT", 30.0);
        let repair = sane("CARD_REPAIR_TIMEOUT", 600.0);
        Self::with_timeouts(env, now, engine, repair)
    }

    fn with_timeouts(
        env: &'a Env,
        now: DateTime<Utc>,
        engine: f64,
        repair: f64,
    ) -> Result<Self, String> {
        let raw = env.door_url();
        Ok(Self {
            env,
            now,
            engine: Wire::new(engine)?,
            repair: Wire::new(repair)?,
            base: raw.trim_end_matches('/').to_owned(),
            raw,
        })
    }

    /// `event_log.append_event("slack-card", event, "ok", **fields)`.
    pub async fn record(&self, record: &Record, out: &mut Outcome) -> std::io::Result<()> {
        let pairs: Vec<(&str, J)> = record
            .fields
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        events::append_ordered_at(
            self.env,
            COMPONENT,
            &record.event,
            "ok",
            &pairs,
            out,
            self.now,
        )
        .await
    }

    /// `fetch_events`: `GET /events` one name at a time, loud about a dead door, a bad body or a
    /// clipped page — never an empty list in their place. `hours` is printed as given.
    pub async fn fetch_events(&self, name: &str, hours: &str) -> Result<Py, String> {
        let url = format!(
            "{}/events?event={}&since_hours={hours}&limit={EVENTS_LIMIT}",
            self.raw,
            quote(name)
        );
        let payload = match self.engine.get(&url).await.map_err(stop_text)? {
            Reply::Body(bytes) => decode(&bytes).map_err(|e| format!("{url}: {}", stop_text(e)))?,
            Reply::Status(code, reason) => {
                return Err(format!("{url}: HTTP Error {code}: {reason}"));
            }
            Reply::Down(text) => return Err(format!("{url}: {text}")),
        };
        let entries = match payload.get("entries") {
            Ok(Some(entries @ Py::List(_))) => entries.clone(),
            _ => return Err(format!("{url}: entries 가 없다")),
        };
        if payload
            .get("maybe_truncated")
            .ok()
            .flatten()
            .is_some_and(Py::truthy)
        {
            return Err(format!(
                "{url}: maybe_truncated=true — a clipped page cannot be read as the whole"
            ));
        }
        Ok(entries)
    }

    /// `_live_events`: the same read where a dead door, a bad body or no list is an empty list.
    pub async fn events_or_empty(&self, name: &str, hours: &str) -> Py {
        let url = format!(
            "{}/events?event={}&since_hours={hours}&limit={EVENTS_LIMIT}",
            self.raw,
            quote(name)
        );
        let Ok(Reply::Body(bytes)) = self.engine.get(&url).await else {
            return Py::List(Vec::new());
        };
        match decode(&bytes)
            .ok()
            .and_then(|p| p.get("entries").ok().flatten().cloned())
        {
            Some(entries @ Py::List(_)) => entries,
            _ => Py::List(Vec::new()),
        }
    }

    fn owner_header(&self, judge: &str) -> Vec<(&'static str, String)> {
        match self.env.nonempty("BORING_OWNER_TOKEN") {
            Some(token) if judge == OWNER => vec![(OWNER_TOKEN_HEADER, token.to_owned())],
            _ => Vec::new(),
        }
    }

    async fn engine_post(
        &self,
        path: &str,
        body: &J,
        headers: &[(&'static str, String)],
    ) -> Result<(), String> {
        let url = format!("{}{path}", self.base);
        let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        match self
            .engine
            .post_with(&url, dumps(body, true, false), &headers)
            .await
            .map_err(stop_text)?
        {
            Reply::Body(bytes) => decode(&bytes).map(|_| ()).map_err(stop_text),
            Reply::Status(code, reason) => Err(format!("HTTP Error {code}: {reason}")),
            Reply::Down(text) => Err(text),
        }
    }

    /// `_live_handover`: what the page's advice rows handed to the session they live under.
    pub async fn handover(&self, session: &str, paths: &[String]) -> Result<(), String> {
        let body = J::obj([
            ("session_id", J::str(session)),
            ("observed_at", J::str(events::iso(self.now))),
            ("paths", J::Arr(paths.iter().map(J::str).collect())),
        ]);
        self.engine_post("/handover", &body, &[]).await
    }

    /// `_live_consumption`: a verdict edge onto a session. Row-level: a button judges the note its
    /// row cited and only that one.
    pub async fn consumption(
        &self,
        session: &str,
        kind: &str,
        paths: &[String],
        judge: Option<&str>,
    ) -> Result<(), String> {
        let judge = judge.unwrap_or(OWNER);
        let list = |mine: bool| {
            J::Arr(if mine {
                paths.iter().map(J::str).collect()
            } else {
                Vec::new()
            })
        };
        let body = J::obj([
            ("session_id", J::str(session)),
            ("observed_at", J::str(events::iso(self.now))),
            ("judge", J::str(judge)),
            ("used", list(kind == "used")),
            ("contested", list(kind != "used")),
        ]);
        self.engine_post("/consumption", &body, &self.owner_header(judge))
            .await
    }

    /// `_live_execute_repair`: the door's merge. A failure with counts, one without and one that
    /// never answered each come home as their own value — never a fabricated zero.
    pub async fn execute_repair(
        &self,
        subject: &str,
        row: Option<&RowRef>,
        kind: RepairKind,
    ) -> Result<RepairResult, String> {
        let Some(door) = self.env.get("BORING_DOOR_URL") else {
            return Err("'BORING_DOOR_URL'".to_owned());
        };
        let door = door.trim_end_matches('/');
        if kind == RepairKind::Concept {
            return self.concept_repair(door, subject).await;
        }
        let mut fields = vec![("subject", J::str(subject)), ("judge", J::str(OWNER))];
        if let Some(row) = row {
            fields.push((
                "row",
                J::obj([
                    ("channel", J::str(&row.channel)),
                    ("card_ts", J::str(&row.card_ts)),
                    ("idx", J::Int(row.idx)),
                ]),
            ));
        }
        let body = J::Obj(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect());
        let headers = self.owner_header(OWNER);
        let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let url = format!("{door}/repairs/split-subjects");
        match self
            .repair
            .post_full(&url, dumps(&body, true, false), &headers)
            .await
            .map_err(stop_text)?
        {
            Full::Body(bytes) => {
                let payload = loads(std::str::from_utf8(&bytes).map_err(|e| e.to_string())?)
                    .map_err(|e| e.text().to_owned())?;
                let count = |key: &str| match payload.item(key) {
                    Ok(Py::Int(i)) => Ok(*i),
                    Ok(other) => Err(format!("{key} is {}", other.repr())),
                    Err(e) => Err(e.text),
                };
                // A 200 that carries no counts is not a failure the owner can merge again from: the
                // merge may be committed. It is shown as unknown (the plugin raises here and shows
                // ✕ 실패 with the button back — a deliberate difference).
                match (count("deleted_rows"), count("reread_notes")) {
                    (Ok(deleted_rows), Ok(reread_notes)) => Ok(RepairResult::Done {
                        deleted_rows,
                        reread_notes,
                        owner_held: owner_held(&payload),
                        kind: RepairKind::Subject,
                        rewritten_notes: None,
                    }),
                    (Err(e), _) | (_, Err(e)) => Ok(RepairResult::Unanswered {
                        reason: format!("door answered without counts: {e}"),
                    }),
                }
            }
            Full::Status(code, _, body) => Ok(door_failure(code, &body)),
            Full::Down(text) => Ok(RepairResult::Unanswered {
                reason: format!("door unreachable: {text}"),
            }),
        }
    }

    async fn concept_repair(&self, door: &str, subject: &str) -> Result<RepairResult, String> {
        let body = J::obj([("canonical", J::str(subject)), ("judge", J::str(OWNER))]);
        let headers = self.owner_header(OWNER);
        let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let url = format!("{door}/repairs/concept-variants");
        let unanswered = |reason: String| Ok(RepairResult::Unanswered { reason });
        match self
            .repair
            .post_full(&url, dumps(&body, true, false), &headers)
            .await
            .map_err(stop_text)?
        {
            Full::Status(code, _, body) => {
                let error = std::str::from_utf8(&body)
                    .ok()
                    .and_then(|t| loads(t).ok())
                    .and_then(|p| match p.get("error") {
                        Ok(Some(Py::Str(e))) if !e.is_empty() => Some(e.clone()),
                        _ => None,
                    });
                unanswered(format!(
                    "door answered {code}{}",
                    error.map_or_else(String::new, |e| format!(": {e}"))
                ))
            }
            Full::Down(text) => unanswered(format!("door unreachable: {text}")),
            Full::Body(bytes) => {
                let Some(payload) = std::str::from_utf8(&bytes).ok().and_then(|t| loads(t).ok())
                else {
                    return unanswered("door unreachable: the answer is not JSON".to_owned());
                };
                let count = |key: &str| match payload.item(key) {
                    Ok(Py::Int(i)) => Ok(*i),
                    Ok(other) => Err(other.repr()),
                    Err(e) => Err(e.text),
                };
                match (count("reread_notes"), count("rewritten_notes")) {
                    (Ok(reread_notes), Ok(rewritten)) => Ok(RepairResult::Done {
                        deleted_rows: 0,
                        reread_notes,
                        owner_held: owner_held(&payload),
                        kind: RepairKind::Concept,
                        rewritten_notes: Some(rewritten),
                    }),
                    (Err(e), _) | (_, Err(e)) => {
                        unanswered(format!("door answered without counts: {e}"))
                    }
                }
            }
        }
    }

    /// Fold one effect through its collaborator. A repair comes home as a value, the rest as `()`.
    pub async fn apply(
        &self,
        effect: &Effect,
        row: &RowRef,
        out: &mut Outcome,
    ) -> Result<Option<RepairResult>, String> {
        match effect {
            Effect::Record(record) => self
                .record(record, out)
                .await
                .map(|()| None)
                .map_err(|e| e.to_string()),
            Effect::Consumption {
                session,
                kind,
                paths,
                judge,
            } => self
                .consumption(session, kind, paths, judge.as_deref())
                .await
                .map(|()| None),
            Effect::ExecuteRepair { subject, kind } => self
                .execute_repair(subject, Some(row), *kind)
                .await
                .map(Some),
        }
    }
}

fn owner_held(payload: &Py) -> Vec<String> {
    match payload.get("owner_held") {
        Ok(Some(Py::List(items))) => items.iter().map(Py::text).collect(),
        _ => Vec::new(),
    }
}

/// `_door_failure`: the door's HTTP-error body — counts reported is a failure with counts,
/// anything else is unanswered (the rows may already be committed, an unknown count is never 0).
fn door_failure(code: u16, body: &[u8]) -> RepairResult {
    let unanswered = |reason: String| RepairResult::Unanswered { reason };
    let parsed = std::str::from_utf8(body).ok().and_then(|t| loads(t).ok());
    let Some(payload @ Py::Dict(_)) = parsed else {
        return unanswered(format!("door answered {code}"));
    };
    let deleted = payload
        .get("deleted_rows")
        .ok()
        .flatten()
        .filter(|v| **v != Py::None);
    let reread = payload
        .get("reread_notes")
        .ok()
        .flatten()
        .filter(|v| **v != Py::None);
    let (Some(deleted), Some(reread)) = (deleted, reread) else {
        let mut reason = format!("door answered {code}");
        if let Ok(Some(Py::Str(error))) = payload.get("error")
            && !error.is_empty()
        {
            reason = format!("{reason}: {error}");
        }
        return unanswered(reason);
    };
    let int = |v: &Py| match v {
        Py::Int(i) => Some(*i),
        #[allow(clippy::cast_possible_truncation)]
        Py::Float(f) => Some(*f as i64),
        Py::Bool(b) => Some(i64::from(*b)),
        Py::Str(s) => s.trim().parse().ok(),
        _ => None,
    };
    let (Some(deleted_rows), Some(reread_notes)) = (int(deleted), int(reread)) else {
        return unanswered(format!("door answered {code}"));
    };
    let reason = match payload.get("sync") {
        Ok(Some(sync @ Py::Dict(_))) => match sync.get("error") {
            Ok(Some(error)) if *error != Py::None => error.text(),
            _ => format!("door answered {code}"),
        },
        _ => format!("door answered {code}"),
    };
    RepairResult::Failed {
        deleted_rows,
        reread_notes,
        reason,
        owner_held: owner_held(&payload),
    }
}
