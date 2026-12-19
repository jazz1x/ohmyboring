//! What the worker reads before it touches a session: the `collect` and `schedule` blocks of
//! `boring.json` with their env overrides (`config.collect()`, `config.schedule()`), and the
//! transcript format. Python does all of it when the module is imported, so a refusal ends the
//! process before the tick starts.

use crate::hook::collect::Settings;
use crate::hook::pyfmt::{py_repr_value, strip};
use crate::hook::repo_table::{import_time_format, load_doc};
use crate::hook::{Crash, Env};
use serde_json::{Map, Value};
use std::fmt::Write as _;

/// Why the worker did not start: the config refused (`sys.exit("[ingest-worker] …")`), or the file
/// had a shape Python dies on with a traceback.
#[derive(Debug)]
pub enum StartError {
    Refused(String),
    Crash(Crash),
}

impl StartError {
    /// The stderr line of the failed start.
    #[must_use]
    pub fn line(&self) -> String {
        match self {
            Self::Refused(reason) => format!("[ingest-worker] {reason}"),
            Self::Crash(c) => format!("[ingest-worker] crashed: {c}"),
        }
    }
}

/// Everything the tick needs from the config.
#[derive(Debug, Clone)]
pub struct Knobs {
    pub collect: Settings,
    /// `schedule.queue_per_tick` — how many sessions one tick queues and drains.
    pub queue_per_tick: i64,
    /// `TRANSCRIPT_FORMAT` — what every transcript is read as, whatever folder it is in.
    pub format: String,
}

/// `schedule`'s keys and the least value the file accepts for each.
const SCHEDULE_KEYS: [(&str, i64); 4] = [
    ("sync_hours", 1),
    ("compact_hours", 1),
    ("ingest_tick_minutes", 1),
    ("queue_per_tick", 1),
];

/// `schedule`'s defaults, in the order `_resolve` walks them.
fn schedule_default(key: &str) -> i64 {
    match key {
        "sync_hours" => 4,
        "compact_hours" => 24,
        "ingest_tick_minutes" => 20,
        _ => 3,
    }
}

fn schedule_env(key: &str) -> Option<&'static str> {
    match key {
        "sync_hours" => Some("BORING_SYNC_HOURS"),
        "compact_hours" => Some("BORING_COMPACT_HOURS"),
        "queue_per_tick" => Some("BORING_QUEUE_PER_TICK"),
        _ => None,
    }
}

/// `config.schedule()` reduced to what the worker uses. The whole block is checked, as Python
/// checks it, so a bad `brief_hour` stops this worker too.
fn queue_per_tick(env: &Env, stderr: &mut String) -> Result<i64, StartError> {
    let cfg = match load_doc(env, stderr) {
        None => Map::new(),
        Some(Value::Object(m)) => m,
        Some(_) => {
            return Err(StartError::Crash(Crash(
                "AttributeError: boring.json is not an object".to_owned(),
            )));
        }
    };
    let given = match cfg.get("schedule") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(other) => {
            return Err(StartError::Refused(format!(
                "boring.json schedule must be an object, got {}",
                py_repr_value(other)
            )));
        }
    };
    let mut unknown: Vec<&String> = given
        .keys()
        .filter(|k| k.as_str() != "brief_hour" && SCHEDULE_KEYS.iter().all(|(n, _)| n != k))
        .collect();
    unknown.sort();
    for key in unknown {
        let _ = writeln!(
            stderr,
            "[boring_config] warning: unknown field '{key}' in boring.json schedule"
        );
    }
    let mut per_tick = 0;
    for (key, min) in SCHEDULE_KEYS {
        let file = match given.get(key) {
            None => Some(schedule_default(key)),
            Some(Value::Number(n)) => n.as_i64().filter(|n| *n >= min),
            Some(_) => None,
        };
        let Some(mut value) = file else {
            let shown = given
                .get(key)
                .map_or_else(|| schedule_default(key).to_string(), py_repr_value);
            return Err(StartError::Refused(format!(
                "boring.json schedule.{key} must be an integer >= {min}, got {shown}"
            )));
        };
        if let Some(name) = schedule_env(key)
            && let Some(raw) = env.get(name).filter(|r| !strip(r).is_empty())
        {
            let number = strip(raw).parse::<f64>().map_err(|_| {
                StartError::Refused(format!(
                    "{name} must be a number, got {}",
                    crate::verdict_window::py_repr(raw)
                ))
            })?;
            if number < 0.0 {
                return Err(StartError::Refused(format!(
                    "{name} must be > 0, got {}",
                    crate::verdict_window::py_repr(raw)
                )));
            }
            // Python keeps it a float here and then cannot slice the queue with it; a whole number
            // is what anyone who sets it means.
            value = whole(number).ok_or_else(|| {
                StartError::Refused(format!(
                    "{name} must be a whole number, got {}",
                    crate::verdict_window::py_repr(raw)
                ))
            })?;
        }
        if key == "queue_per_tick" {
            per_tick = value;
        }
    }
    brief_hour(&given, env)?;
    Ok(per_tick)
}

#[allow(clippy::cast_possible_truncation)]
fn whole(number: f64) -> Option<i64> {
    (number.fract() == 0.0 && number <= 1e9).then_some(number as i64)
}

/// `config._brief_hour` — only what can make the schedule refuse.
fn brief_hour(given: &Map<String, Value>, env: &Env) -> Result<(), StartError> {
    if env
        .get("BORING_BRIEF_HOUR")
        .is_some_and(|r| !strip(r).is_empty())
    {
        return Ok(());
    }
    match given.get("brief_hour") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Number(n)) if n.as_i64().is_some_and(|h| (0..=23).contains(&h)) => Ok(()),
        Some(other) => Err(StartError::Refused(format!(
            "boring.json schedule.brief_hour must be an integer 0..=23 or null, got {}",
            py_repr_value(other)
        ))),
    }
}

impl Knobs {
    /// What the module-level code of `ingest-worker.py` reads, in its order: the LLM adapter's
    /// constants, the transcript format, `collect`, `schedule`. Each step reads `boring.json`
    /// again, as the Python helpers each do, so a file that does not parse is said so as often.
    pub fn load(env: &Env, stderr: &mut String) -> Result<Self, StartError> {
        crate::hook::distill::import_knobs(env).map_err(StartError::Crash)?;
        // The engine's own module-level read: a value `int()` cannot read stops the worker too.
        crate::distill::settings::section_min_content_chars(env).map_err(StartError::Crash)?;
        let format =
            import_time_format(env, stderr).map_err(|why| StartError::Crash(Crash(why)))?;
        let collect = Settings::load(env, stderr).map_err(|why| match why {
            crate::hook::collect::LoadError::Refused(reason) => StartError::Refused(reason),
            crate::hook::collect::LoadError::Crash(c) => StartError::Crash(c),
        })?;
        let queue_per_tick = queue_per_tick(env, stderr)?;
        Ok(Self {
            collect,
            queue_per_tick,
            format,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn load(json: &str, pairs: &[(&str, &str)]) -> Result<Knobs, String> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("boring.json");
        std::fs::write(&path, json).unwrap();
        let mut all = vec![("BORING_CONFIG", path.to_str().unwrap()), ("HOME", "/h")];
        all.extend_from_slice(pairs);
        let mut stderr = String::new();
        Knobs::load(&Env::from_pairs(&all), &mut stderr).map_err(|e| e.line())
    }

    #[test]
    fn the_defaults_are_three_sessions_a_tick_and_claude_json() {
        let knobs = load("{}", &[]).unwrap();
        assert_eq!(knobs.queue_per_tick, 3);
        assert_eq!(knobs.format, "claude-json");
    }

    #[test]
    fn a_bad_schedule_refuses_the_worker_in_pythons_words() {
        assert_eq!(
            load(r#"{"schedule": {"queue_per_tick": 0}}"#, &[]).unwrap_err(),
            "[ingest-worker] boring.json schedule.queue_per_tick must be an integer >= 1, got 0"
        );
        assert_eq!(
            load(r#"{"schedule": {"queue_per_tick": true}}"#, &[]).unwrap_err(),
            "[ingest-worker] boring.json schedule.queue_per_tick must be an integer >= 1, got True"
        );
        assert_eq!(
            load(r#"{"schedule": {"brief_hour": 25}}"#, &[]).unwrap_err(),
            "[ingest-worker] boring.json schedule.brief_hour must be an integer 0..=23 or null, got 25"
        );
        assert_eq!(
            load(r#"{"schedule": 3}"#, &[]).unwrap_err(),
            "[ingest-worker] boring.json schedule must be an object, got 3"
        );
        assert_eq!(
            load("{}", &[("BORING_QUEUE_PER_TICK", "many")]).unwrap_err(),
            "[ingest-worker] BORING_QUEUE_PER_TICK must be a number, got 'many'"
        );
    }

    #[test]
    fn the_env_takes_over_the_file() {
        let knobs = load(r#"{"schedule": {"queue_per_tick": 5}}"#, &[]).unwrap();
        assert_eq!(knobs.queue_per_tick, 5);
        let knobs = load(
            r#"{"schedule": {"queue_per_tick": 5}}"#,
            &[("BORING_QUEUE_PER_TICK", "2")],
        )
        .unwrap();
        assert_eq!(knobs.queue_per_tick, 2);
    }
}
