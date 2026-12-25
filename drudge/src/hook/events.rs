//! One event out of a hook (`ohmyboring.adapters.events.try_append_event`): POSTed to the door's
//! `/events`, and spooled to a file when the door is not the (only) place it goes.
//!
//! The payload carries the same OpenTelemetry-shaped envelope the Python writer builds, with the
//! same trace/span ids (a SHA-256 of the run key), so a row written here and one written there
//! read the same to every consumer of `/events` and of the spool.

use super::pyfmt::{J, dumps};
use super::{Env, Outcome, pyfmt};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::Write as _;
use std::time::Duration;

const DEFAULT_EVENT_LOG: &str = ".cache/oh-my-boring/events.ndjson";
const NAMESPACE: &str = "oh-my-boring";

/// `BORING_EVENT_SINK`, with the legacy `BORING_EVENT_DB_MIRROR` fallback — `db` | `spool` | `both`.
pub(crate) fn sink_mode(env: &Env) -> &'static str {
    let raw = pyfmt::strip(env.get("BORING_EVENT_SINK").unwrap_or("")).to_lowercase();
    match raw.as_str() {
        "db" => return "db",
        "spool" => return "spool",
        "both" => return "both",
        _ => {}
    }
    let legacy = pyfmt::strip(env.get("BORING_EVENT_DB_MIRROR").unwrap_or("")).to_lowercase();
    match legacy.as_str() {
        "0" | "false" | "no" | "off" => "spool",
        "1" | "true" | "yes" | "on" => "both",
        _ => "db",
    }
}

pub(crate) fn sink_url(env: &Env) -> Option<String> {
    if sink_mode(env) == "spool" {
        return None;
    }
    if let Some(explicit) = env.nonempty("BORING_EVENT_SINK_URL") {
        return Some(explicit.to_owned());
    }
    Some(format!("{}/events", env.door_url().trim_end_matches('/')))
}

/// `always` | `on_failure` | `off` — when a row is also written to the spool file.
fn spool_mode(env: &Env, db_enabled: bool) -> &'static str {
    let raw = pyfmt::strip(env.get("BORING_EVENT_SPOOL").unwrap_or("")).to_lowercase();
    match raw.as_str() {
        "always" => return "always",
        "on_failure" => return "on_failure",
        "off" => return "off",
        _ => {}
    }
    if sink_mode(env) == "both" || !db_enabled {
        "always"
    } else {
        "on_failure"
    }
}

pub(crate) fn spool_path(env: &Env) -> String {
    let raw = env
        .nonempty("BORING_EVENT_LOG")
        .map_or_else(|| env.under_home(DEFAULT_EVENT_LOG), str::to_owned);
    // `pathlib.Path` drops doubled and trailing slashes, so a path written with one still names the file.
    pyfmt::path_str(&expand_user(env, &raw))
}

fn expand_user(env: &Env, raw: &str) -> String {
    match raw.strip_prefix("~/") {
        Some(rest) => env.under_home(rest),
        None if raw == "~" => env.home(),
        None => raw.to_owned(),
    }
}

fn severity(status: &str) -> (&'static str, i64) {
    match pyfmt::strip(status).to_lowercase().as_str() {
        "failed" | "failure" | "error" => ("ERROR", 17),
        "warn" | "warning" => ("WARN", 13),
        "debug" => ("DEBUG", 5),
        "trace" => ("TRACE", 1),
        _ => ("INFO", 9),
    }
}

fn trace_span(run_key: &str, component: &str, event: &str, status: &str) -> (J, J) {
    if run_key.is_empty() {
        return (J::Null, J::Null);
    }
    let seed = dumps(
        &J::obj([
            ("run_id", J::str(run_key)),
            ("component", J::str(component)),
            ("event", J::str(event)),
            ("status", J::str(status)),
        ]),
        false,
        true,
    );
    let digest = hex::encode(Sha256::digest(seed.as_bytes()));
    (J::str(&digest[..32]), J::str(&digest[32..48]))
}

/// `datetime.isoformat()` of a UTC instant: the six fractional digits are left out when they are
/// all zero, which only a pinned clock reaches.
pub(crate) fn iso(now: DateTime<Utc>) -> String {
    let form = if now.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    now.to_rfc3339_opts(form, false)
}

/// The row as `_event_payload` builds it: `ts`, `component`, `event`, `status`, the non-null
/// extra fields (`run_id` defaults to `session_id`), then the `otel` envelope.
fn payload(
    component: &str,
    event: &str,
    status: &str,
    fields: &[(&str, Value)],
    now: DateTime<Utc>,
) -> J {
    let mut normalized: Vec<(&str, &Value)> = fields
        .iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (*k, v))
        .collect();
    let session = fields
        .iter()
        .find(|(k, _)| *k == "session_id")
        .map(|(_, v)| v)
        .filter(|v| pyfmt::truthy(v));
    if !normalized.iter().any(|(k, _)| *k == "run_id")
        && let Some(sid) = session
    {
        normalized.push(("run_id", sid));
    }
    // `str(payload.get("run_id") or payload.get("session_id") or "")`
    let run_key = ["run_id", "session_id"]
        .iter()
        .find_map(|k| {
            normalized
                .iter()
                .find(|(nk, _)| nk == k)
                .map(|(_, v)| *v)
                .filter(|v| pyfmt::truthy(v))
        })
        .map(pyfmt::py_str)
        .unwrap_or_default();
    let normalized: Vec<(&str, J)> = normalized
        .iter()
        .map(|(k, v)| (*k, J::from_value(v)))
        .collect();
    build(component, event, status, &normalized, &run_key, now)
}

/// [`payload`] for fields that keep the order their caller gave them, nested objects included
/// (`from_value` sorts those). `run_id` / `session_id` are read as text, which is all a caller of
/// this has ever put there; a `session_id` names its `run_id` as it does in Python.
fn payload_ordered(
    component: &str,
    event: &str,
    status: &str,
    fields: &[(&str, J)],
    now: DateTime<Utc>,
) -> J {
    let mut normalized: Vec<(&str, J)> = fields
        .iter()
        .filter(|(_, v)| !matches!(v, J::Null))
        .map(|(k, v)| (*k, v.clone()))
        .collect();
    let text_of = |name: &str, rows: &[(&str, J)]| {
        rows.iter().find_map(|(k, v)| match v {
            J::Str(s) if *k == name && !s.is_empty() => Some(s.clone()),
            _ => None,
        })
    };
    // `if "run_id" not in normalized and normalized.get("session_id"): normalized["run_id"] = …`
    if !normalized.iter().any(|(k, _)| *k == "run_id")
        && let Some(session) = text_of("session_id", &normalized)
    {
        normalized.push(("run_id", J::Str(session)));
    }
    let run_key = text_of("run_id", &normalized)
        .or_else(|| text_of("session_id", &normalized))
        .unwrap_or_default();
    build(component, event, status, &normalized, &run_key, now)
}

fn build(
    component: &str,
    event: &str,
    status: &str,
    normalized: &[(&str, J)],
    run_key: &str,
    now: DateTime<Utc>,
) -> J {
    let mut pairs: Vec<(String, J)> = vec![
        ("ts".to_owned(), J::str(iso(now))),
        ("component".to_owned(), J::str(component)),
        ("event".to_owned(), J::str(event)),
        ("status".to_owned(), J::str(status)),
    ];
    // `payload.update(normalized)`: a key already there (`ts`) keeps its place and takes the value.
    for (key, value) in normalized {
        upsert(&mut pairs, key, value.clone());
    }
    let attributes = J::Obj(pairs.clone());
    let (sev_text, sev_num) = severity(status);
    let (trace_id, span_id) = trace_span(run_key, component, event, status);
    // `int(now.timestamp() * 1e9)`: the float detour is Python's, kept so the value is the same.
    #[allow(clippy::cast_precision_loss)]
    let nanos = (now.timestamp_micros() as f64 / 1e6) * 1e9;
    #[allow(clippy::cast_possible_truncation)]
    let nanos = nanos as i64;
    let otel = J::obj([
        ("observed_timestamp", J::str(iso(now))),
        ("time_unix_nano", J::Int(nanos)),
        ("severity_text", J::str(sev_text)),
        ("severity_number", J::Int(sev_num)),
        (
            "body",
            J::obj([("event.name", J::str(event)), ("status", J::str(status))]),
        ),
        ("attributes", attributes),
        (
            "resource",
            J::obj([(
                "attributes",
                J::obj([
                    ("service.name", J::str(component)),
                    ("service.namespace", J::str(NAMESPACE)),
                ]),
            )]),
        ),
        ("trace_id", trace_id),
        ("span_id", span_id),
        ("event_name", J::str(event)),
    ]);
    upsert(&mut pairs, "otel", otel);
    J::Obj(pairs)
}

fn upsert(pairs: &mut Vec<(String, J)>, key: &str, value: J) {
    match pairs.iter_mut().find(|(k, _)| k == key) {
        Some(slot) => slot.1 = value,
        None => pairs.push((key.to_owned(), value)),
    }
}

fn append_line(path: &str, row: &J) -> std::io::Result<()> {
    let path = std::path::Path::new(path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let mut line = dumps(row, false, true);
    line.push('\n');
    file.write_all(line.as_bytes())
}

/// POST the row to the sink; `false` when it did not land (and one stderr line says why).
async fn store_in_engine(env: &Env, row: &J, out: &mut Outcome) -> std::io::Result<bool> {
    let Some(url) = sink_url(env) else {
        return Ok(false);
    };
    let timeout = sink_timeout(env).map_err(std::io::Error::other)?;
    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs_f64(timeout))
        .read_timeout(Duration::from_secs_f64(timeout))
        .build()
    else {
        return Ok(false);
    };
    let sent = client
        .post(&url)
        .header("content-type", "application/json")
        .body(dumps(row, false, false))
        .send()
        .await;
    Ok(match sent {
        Ok(r) if r.status().is_success() => true,
        Ok(r) => {
            out.warn(&format!(
                "[event-log] DB sink failed: HTTP Error {}: {}",
                r.status().as_u16(),
                r.status().canonical_reason().unwrap_or_default()
            ));
            false
        }
        Err(e) => {
            out.warn(&format!("[event-log] DB sink failed: {e}"));
            false
        }
    })
}

pub(crate) async fn send_to_engine(
    client: &reqwest::Client,
    url: &str,
    (component, event, status): (&str, &str, &str),
    fields: &[(&str, Value)],
    wait: Duration,
) -> Result<(), String> {
    let row = payload(component, event, status, fields, Utc::now());
    let reply = client
        .post(url)
        .timeout(wait)
        .header("content-type", "application/json")
        .body(dumps(&row, false, false))
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if reply.status().is_success() {
        Ok(())
    } else {
        Err(format!("HTTP {}", reply.status().as_u16()))
    }
}

/// `float(os.environ.get("BORING_EVENT_SINK_TIMEOUT") or "0.5")`: text that is not a number is the
/// `ValueError` Python raises there; a number that cannot be a timeout falls back to 0.5.
pub(crate) fn sink_timeout(env: &Env) -> Result<f64, String> {
    let Some(raw) = env.nonempty("BORING_EVENT_SINK_TIMEOUT") else {
        return Ok(0.5);
    };
    let text = pyfmt::strip(raw);
    let parsed = text
        .parse::<f64>()
        .map_err(|_| format!("ValueError: could not convert string to float: '{raw}'"))?;
    Ok(if parsed.is_finite() && parsed > 0.0 {
        parsed
    } else {
        0.5
    })
}

/// `events.try_append_event(component, event, status, **fields)` — never raises, never costs the
/// prompt. `fields` are the keyword arguments; a `None`-valued one is dropped.
pub async fn try_append(
    env: &Env,
    component: &str,
    event: &str,
    status: &str,
    fields: &[(&str, Value)],
    out: &mut Outcome,
) {
    if let Err(e) = append(env, component, event, status, fields, out).await {
        out.warn(&format!("[event-log] write failed: {e}"));
    }
}

/// `events.append_event(...)`: the spool write is the one thing that can raise — `Err` is that
/// `OSError`, which `try_append` turns into a warning and `drudge events record` into exit 1.
pub async fn append(
    env: &Env,
    component: &str,
    event: &str,
    status: &str,
    fields: &[(&str, Value)],
    out: &mut Outcome,
) -> std::io::Result<()> {
    append_at(env, component, event, status, fields, out, Utc::now()).await
}

/// [`append`] with the row's instant handed in, for the caller that owns a clock (the weekly card).
pub async fn append_at(
    env: &Env,
    component: &str,
    event: &str,
    status: &str,
    fields: &[(&str, Value)],
    out: &mut Outcome,
    now: DateTime<Utc>,
) -> std::io::Result<()> {
    let row = payload(component, event, status, fields, now);
    store(env, &row, out).await
}

/// [`append_at`] for a caller whose fields are ordered JSON: the order they give is the order the
/// door's `/events` POST carries (the spool sorts its keys either way).
pub async fn append_ordered_at(
    env: &Env,
    component: &str,
    event: &str,
    status: &str,
    fields: &[(&str, J)],
    out: &mut Outcome,
    now: DateTime<Utc>,
) -> std::io::Result<()> {
    let row = payload_ordered(component, event, status, fields, now);
    store(env, &row, out).await
}

async fn store(env: &Env, row: &J, out: &mut Outcome) -> std::io::Result<()> {
    // A test that points BORING_EVENT_LOG at its own file and sets BORING_EVENT_ISOLATED_LOG reads
    // its events back from there; only the default spool is swapped for the isolated file.
    if let Some(isolated) = env.nonempty("BORING_EVENT_ISOLATED_LOG") {
        let own = spool_path(env);
        let default = env.under_home(DEFAULT_EVENT_LOG);
        let target = if own == default {
            isolated.to_owned()
        } else {
            own
        };
        return append_line(&target, row);
    }
    let db_enabled = sink_url(env).is_some();
    let stored = store_in_engine(env, row, out).await?;
    let mode = spool_mode(env, db_enabled);
    if mode == "always" || (mode == "on_failure" && !stored) {
        return append_line(&spool_path(env), row);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_ids_are_the_sha256_halves_python_derives() {
        // sha256 of the seed Python builds for run_id=s1, component=rules, event=rule_fired, status=ok.
        let seed =
            r#"{"component": "rules", "event": "rule_fired", "run_id": "s1", "status": "ok"}"#;
        let digest = hex::encode(Sha256::digest(seed.as_bytes()));
        let (t, s) = trace_span("s1", "rules", "rule_fired", "ok");
        assert_eq!(t, J::str(&digest[..32]));
        assert_eq!(s, J::str(&digest[32..48]));
    }

    #[test]
    fn sink_defaults_to_the_door_and_spool_only_on_failure() {
        let env = Env::from_pairs(&[("HOME", "/h")]);
        assert_eq!(
            sink_url(&env).as_deref(),
            Some("http://localhost:7710/events")
        );
        assert_eq!(spool_mode(&env, true), "on_failure");
        let spool_only = Env::from_pairs(&[("BORING_EVENT_SINK", "spool")]);
        assert_eq!(sink_url(&spool_only), None);
        assert_eq!(spool_mode(&spool_only, false), "always");
    }
}
