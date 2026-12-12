//! `drudge doctor-probe <name> …` — the pieces `scripts/doctor.sh` used to carry inside heredocs
//! and run through Python: the SessionEnd command lookup, the marker TTLs, the morning-card job id
//! and date judge, the hermes job failures, the hook command paths.
//!
//! Each prints the lines and exits with the code the shell snippet did (`UNREADABLE`, `ABSENT`,
//! `COUNT`, `FAIL`, `WORKTREE`/`MISSING`/`GUARDED`, rc 2 = could not read), because doctor builds
//! its ✓/✗ lines out of them. The exception names after `UNREADABLE` are Python's own
//! (`JSONDecodeError`, `AttributeError`, …): they are part of what a person reads on that line.
//! `tests/doctor_probe.rs` holds the answers the old snippets gave, case by case.

use crate::config::CollectConfig;
use crate::hook::pyfmt::{head_chars, py_str, splitlines, strip, truthy};
use crate::hook::repo_table::discover_config;
use crate::hook::{Env, Outcome};
use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, NaiveTime, TimeDelta, TimeZone as _};
use serde::Deserialize;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::{Map, Value, value::RawValue};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::time::SystemTime;

/// Python's `type(exc).__name__` for the reads doctor reports.
type Exc = &'static str;

fn out(stdout: String, exit: i32) -> Outcome {
    Outcome {
        stdout,
        stderr: String::new(),
        exit,
    }
}

/// An uncaught Python exception: no (further) stdout, exit 1.
fn traceback(stdout: String, why: &str) -> Outcome {
    Outcome {
        stdout,
        stderr: format!("[doctor-probe] {why}\n"),
        exit: 1,
    }
}

fn io_name(e: &std::io::Error) -> Exc {
    match e.kind() {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        std::io::ErrorKind::IsADirectory => "IsADirectoryError",
        _ => "OSError",
    }
}

/// `open(path, encoding="utf-8")` + `json.load`: the parsed text, or the exception class Python
/// would have named. A JSON syntax error and bad UTF-8 are both `ValueError`s there.
fn load_text(path: &str) -> Result<String, Exc> {
    let bytes = std::fs::read(path).map_err(|e| io_name(&e))?;
    String::from_utf8(bytes).map_err(|_| "UnicodeDecodeError")
}

fn load_json(path: &str) -> Result<Value, Exc> {
    serde_json::from_str(&load_text(path)?).map_err(|_| "JSONDecodeError")
}

/// Python's `json` takes `NaN`, `Infinity` and numbers past a float's range; serde refuses the whole
/// file over any of them. Each is swapped for `0.5` — a number no whole-number field accepts, as
/// NaN is not accepted by one — and `None` when there was nothing to swap.
fn python_only_numbers(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let (mut swapped, mut in_string, mut escaped) = (false, false, false);
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if in_string {
            escaped = !escaped && c == '\\';
            in_string = escaped || c != '"';
            if !in_string {
                escaped = false;
            }
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let word = ["-Infinity", "Infinity", "NaN"]
            .iter()
            .find(|w| rest.starts_with(**w));
        if let Some(word) = word {
            out.push_str("0.5");
            swapped = true;
            rest = &rest[word.len()..];
        } else if c == '-' || c.is_ascii_digit() {
            let run = rest
                .find(|ch: char| {
                    !(ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.' | 'e' | 'E'))
                })
                .unwrap_or(rest.len());
            let token = &rest[..run];
            if token.parse::<f64>().is_ok_and(f64::is_infinite) {
                out.push_str("0.5");
                swapped = true;
            } else {
                out.push_str(token);
            }
            rest = &rest[run..];
        } else {
            in_string = c == '"';
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    swapped.then_some(out)
}

/// `float(text)` as Python reads it: `_` between two digits is allowed (`1_000`), `inf` and `nan`
/// are numbers, surrounding space is not part of it.
fn py_float(raw: &str) -> Option<f64> {
    let text = strip(raw);
    let bytes = text.as_bytes();
    let bad_underscore = bytes.iter().enumerate().any(|(i, b)| {
        *b == b'_'
            && !(i > 0
                && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)
                && bytes[i - 1].is_ascii_digit())
    });
    if bad_underscore {
        return None;
    }
    text.replace('_', "").parse().ok()
}

/// `for x in value`: Python's iteration over a decoded JSON value. A dict yields its keys and a
/// string its characters (both strings, which nothing downstream can `.get` on).
fn py_iter(v: &Value) -> Result<Vec<Value>, Exc> {
    match v {
        Value::Array(items) => Ok(items.clone()),
        Value::Object(map) => Ok(map.keys().cloned().map(Value::String).collect()),
        Value::String(s) => Ok(s.chars().map(|c| Value::String(c.to_string())).collect()),
        _ => Err("TypeError"),
    }
}

/// `value.get(key, default)` where only a dict has `.get`.
fn py_get<'a>(v: &'a Value, key: &str) -> Result<Option<&'a Value>, Exc> {
    v.as_object().map(|m| m.get(key)).ok_or("AttributeError")
}

// ───────────────────────── (a1b) SessionEnd command ─────────────────────────

/// The first `SessionEnd` command running the distill hook (`distill-session.py` or
/// `<path>/drudge hook distill`): printed, exit 0; none: exit 1;
/// the file cannot be read as JSON: exit 2. Any other shape is a Python traceback, exit 1 — the
/// same as "none" to the caller.
pub fn session_end_command(settings: &str) -> Outcome {
    let Ok(doc) = load_json(settings) else {
        return out(String::new(), 2);
    };
    match first_distill_command(&doc) {
        Ok(Some(cmd)) => out(format!("{cmd}\n"), 0),
        Ok(None) => out(String::new(), 1),
        Err(why) => traceback(String::new(), why),
    }
}

/// The command runs the distill hook: the Python script, or `<path>/drudge hook distill`.
fn runs_distill(command: &str) -> bool {
    static DRUDGE_DISTILL: std::sync::LazyLock<Option<regex::Regex>> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"/drudge['"]?\s+hook\s+distill\b"#).ok());
    command.contains("distill-session.py")
        || DRUDGE_DISTILL
            .as_ref()
            .is_some_and(|re| re.is_match(command))
}

fn first_distill_command(doc: &Value) -> Result<Option<String>, Exc> {
    let hooks = match py_get(doc, "hooks")? {
        None => Value::Object(Map::new()),
        Some(v) => v.clone(),
    };
    let groups = py_get(&hooks, "SessionEnd")?
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or(Value::Array(Vec::new()));
    for group in py_iter(&groups)? {
        let inner = py_get(&group, "hooks")?
            .cloned()
            .unwrap_or(Value::Array(Vec::new()));
        for hook in py_iter(&inner)? {
            let cmd = py_get(&hook, "command")?
                .cloned()
                .unwrap_or(Value::String(String::new()));
            // `"distill-session.py" in cmd` on a list or dict is a membership test: no match when the
            // name is not an element or key, and a TypeError here when it is (the original printed
            // the container's repr, which is no command to replay).
            match cmd {
                Value::String(s) if runs_distill(&s) => return Ok(Some(s)),
                Value::String(_) => {}
                Value::Array(items) if !items.iter().any(|v| v == "distill-session.py") => {}
                Value::Object(map) if !map.contains_key("distill-session.py") => {}
                _ => return Err("TypeError"),
            }
        }
    }
    Ok(None)
}

// ───────────────────────── (d2b) marker TTLs ─────────────────────────

const COLLECT_KEYS: [(&str, i64, &[&str]); 5] = [
    ("window_hours", 1, &["COLLECT_WINDOW_HOURS"]),
    ("min_bytes", 0, &["COLLECT_MIN_KB"]),
    ("stable_age_seconds", 0, &["COLLECT_STABLE_AGE_SECONDS"]),
    (
        "pending_ttl_seconds",
        1,
        &["COLLECT_PENDING_TTL", "INGEST_PENDING_TTL"],
    ),
    (
        "retry_ttl_seconds",
        1,
        &["COLLECT_RETRY_TTL", "INGEST_RETRY_TTL"],
    ),
];

/// `config.collect()` for one field. Same reading as the Python parser: boring.json found the same
/// way (an unreadable or unparseable one warns and reads as empty), `collect` a plain object,
/// every value a whole number over its minimum, env numbers on top. The first problem is the
/// message on stderr and exit 1, with nothing on stdout.
pub fn collect_ttl(env: &Env, which: &str) -> Outcome {
    let mut stderr = String::new();
    match collect_value(env, which, &mut stderr) {
        Ok(ttl) => Outcome {
            stdout: format!("{ttl}\n"),
            stderr,
            exit: 0,
        },
        Err(why) => Outcome {
            stdout: String::new(),
            stderr: format!("{stderr}{why}\n"),
            exit: 1,
        },
    }
}

#[allow(clippy::too_many_lines)] // one linear read of file, env and the effective value
fn collect_value(env: &Env, which: &str, stderr: &mut String) -> Result<i64, String> {
    if which != "pending" && which != "retry" {
        return Err(format!("unknown ttl {which:?}"));
    }
    let doc = match discover_config(env) {
        None => Value::Object(Map::new()),
        Some(path) => match load_json(&path.to_string_lossy()).or_else(|name| {
            // A file serde cannot read but Python can is not an empty policy: its non-finite
            // number is what the field check below reports.
            load_text(&path.to_string_lossy())
                .ok()
                .and_then(|text| python_only_numbers(&text))
                .and_then(|text| serde_json::from_str(&text).ok())
                .ok_or(name)
        }) {
            Ok(doc) => doc,
            Err(name) => {
                let tail = if name == "JSONDecodeError" || name == "UnicodeDecodeError" {
                    "is not valid JSON"
                } else {
                    "cannot be read"
                };
                let _ = writeln!(
                    stderr,
                    "[boring_config] {} {tail} — using empty policy",
                    path.display()
                );
                Value::Object(Map::new())
            }
        },
    };
    let root = doc
        .as_object()
        .ok_or_else(|| "boring.json is not an object".to_owned())?;
    let given = match root.get("collect") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(other) => {
            return Err(format!(
                "boring.json collect must be an object, got {other}"
            ));
        }
    };
    for key in given.keys() {
        if !COLLECT_KEYS.iter().any(|(k, ..)| k == key) {
            let _ = writeln!(
                stderr,
                "[boring_config] warning: unknown field '{key}' in boring.json collect"
            );
        }
    }
    let mut from_file: HashMap<&str, Option<u64>> = HashMap::new();
    // Fields whose env number is NaN or infinite: Python accepts it and only `int()` of the field
    // asked for dies on it.
    let mut unusable: HashSet<&str> = HashSet::new();
    let mut from_env: HashSet<&str> = HashSet::new();
    // Fields given as null: Python keeps them as None (env may still fill them), and `int(None)`
    // of min_bytes or of the TTL asked for dies.
    let mut null_in_file: HashSet<&str> = HashSet::new();
    for (key, minimum, names) in COLLECT_KEYS {
        let file = match given.get(key) {
            Some(Value::Null) => {
                null_in_file.insert(key);
                None
            }
            None if key == "retry_ttl_seconds" => None,
            None => Some(match key {
                "window_hours" => 720,
                "min_bytes" => 20480,
                _ => 1800,
            }),
            Some(v) => match v.as_i64() {
                Some(n) if n >= minimum => u64::try_from(n).ok(),
                _ => {
                    return Err(format!(
                        "boring.json collect.{key} must be an integer >= {minimum}, got {v}"
                    ));
                }
            },
        };
        from_file.insert(key, file);
        for name in names {
            let Some(raw) = env.get(name).filter(|r| !strip(r).is_empty()) else {
                continue;
            };
            let number =
                py_float(raw).ok_or_else(|| format!("{name} must be a number, got {raw:?}"))?;
            if number < 0.0 || (number == 0.0 && name.ends_with("_HOURS")) {
                return Err(format!("{name} must be > 0, got {raw:?}"));
            }
            from_env.insert(key);
            if !number.is_finite() {
                unusable.insert(key);
            }
            break;
        }
    }
    let file_of = |k: &str| from_file.get(k).copied().flatten().unwrap_or_default();
    let config = CollectConfig {
        window_hours: file_of("window_hours"),
        min_bytes: file_of("min_bytes"),
        stable_age_seconds: file_of("stable_age_seconds"),
        pending_ttl_seconds: file_of("pending_ttl_seconds"),
        retry_ttl_seconds: from_file.get("retry_ttl_seconds").copied().flatten(),
    };
    // `1_000` is 1000 to Python's `float`; the engine's own env reader stops at the underscore.
    let (effective, _) = config.effective(&|name| {
        env.nonempty(name).map(|raw| {
            py_float(raw).map_or_else(|| raw.to_owned(), |_| strip(raw).replace('_', ""))
        })
    });
    let field = if which == "pending" {
        "pending_ttl_seconds"
    } else {
        "retry_ttl_seconds"
    };
    let none_left = |k: &str| null_in_file.contains(k) && !from_env.contains(k);
    if none_left("min_bytes") {
        return Err("collect.min_bytes is null".to_owned());
    }
    if unusable.contains("min_bytes") {
        return Err("collect.min_bytes is NaN or infinite".to_owned());
    }
    let follows_pending = field == "retry_ttl_seconds"
        && !from_env.contains(field)
        && from_file.get(field).copied().flatten().is_none();
    if (field == "pending_ttl_seconds" || follows_pending) && none_left("pending_ttl_seconds") {
        return Err(format!("collect.{field} is null"));
    }
    if unusable.contains(field) || (follows_pending && unusable.contains("pending_ttl_seconds")) {
        return Err(format!("collect.{field} is NaN or infinite"));
    }
    let value = &effective[field];
    if let Some(n) = value.as_i64() {
        return Ok(n);
    }
    // `int(value)` truncates a float. Python's int has no ceiling, so a value past i64 is the one
    // answer this cannot give: it is not guessed, and doctor reads it as unreadable.
    #[allow(clippy::cast_possible_truncation)]
    value
        .as_f64()
        .filter(|f| f.abs() < 9.2e18)
        .map(|f| f as i64)
        .ok_or_else(|| format!("collect.{field} does not fit in a 64-bit integer"))
}

// ───────────────────────── (a2e) morning card ─────────────────────────

/// The id of the `morning-card` job: printed (empty when it has none); `UNREADABLE` when the file
/// is not a readable JSON object. A shape Python's loop trips on is a traceback, exit 1.
pub fn card_job(jobs_json: &str) -> Outcome {
    let jobs = match load_json(jobs_json) {
        Ok(Value::Object(doc)) => doc.get("jobs").cloned().unwrap_or(Value::Array(Vec::new())),
        _ => return out("UNREADABLE\n".to_owned(), 0),
    };
    let items = match py_iter(&jobs) {
        Ok(items) => items,
        Err(name) => return traceback(String::new(), name),
    };
    for job in items {
        let name = match py_get(&job, "name") {
            Ok(n) => n.cloned(),
            Err(name) => return traceback(String::new(), name),
        };
        if name == Some(Value::String("morning-card".to_owned())) {
            let id = job
                .get("id")
                .filter(|v| truthy(v))
                .map(py_str)
                .unwrap_or_default();
            return out(format!("{id}\n"), 0);
        }
    }
    out(String::new(), 0)
}

/// `stale=` / `threshold=` / `run=` for the newest card output named `YYYY-MM-DD_HH-MM-SS`
/// (local time) against 08:05 of the day `now` (`%Y-%m-%dT%H:%M:%S%z`, or the clock when empty) is
/// in. Only calendar dates are compared, so a run late on the same day is still on time.
pub fn card_judge(stem: &str, now: &str) -> Outcome {
    let Ok(naive) = NaiveDateTime::parse_from_str(stem, "%Y-%m-%d_%H-%M-%S") else {
        return traceback(String::new(), "run time does not match %Y-%m-%d_%H-%M-%S");
    };
    let Some(run) = Local.from_local_datetime(&naive).earliest() else {
        return traceback(String::new(), "run time does not exist in this time zone");
    };
    let now: DateTime<FixedOffset> = if now.is_empty() {
        Local::now().fixed_offset()
    } else {
        let text = now
            .strip_suffix('Z')
            .map_or_else(|| now.to_owned(), |head| format!("{head}+0000"));
        match DateTime::parse_from_str(&text, "%Y-%m-%dT%H:%M:%S%z") {
            Ok(parsed) => parsed,
            Err(e) => return traceback(String::new(), &format!("BORING_NOW: {e}")),
        }
    };
    let Some(clock) = NaiveTime::from_hms_opt(8, 5, 0) else {
        return traceback(String::new(), "08:05");
    };
    let Some(today) = now
        .timezone()
        .from_local_datetime(&now.date_naive().and_time(clock))
        .single()
    else {
        return traceback(String::new(), "08:05 does not exist in that offset");
    };
    let threshold = if now >= today {
        today
    } else {
        today - TimeDelta::days(1)
    };
    let stale = i32::from(run.date_naive() < threshold.date_naive());
    out(
        format!(
            "stale={stale}\nthreshold={}\nrun={}\n",
            threshold.format("%Y-%m-%dT%H:%M:%S%:z"),
            run.format("%Y-%m-%dT%H:%M:%S%:z"),
        ),
        0,
    )
}

// ───────────────────────── (d7b) hermes job failures ─────────────────────────

/// `ABSENT` / `UNREADABLE\t<class>` / `FAIL\t<name>\t<id>\t<first error line>`… / `COUNT\t<enabled>\t<judged>`.
pub fn cron_failures(jobs_json: &str, out_root: &str) -> Outcome {
    let doc = match load_json(jobs_json) {
        Ok(doc) => doc,
        Err("FileNotFoundError") => return out("ABSENT\n".to_owned(), 0),
        Err(name) => return out(format!("UNREADABLE\t{name}\n"), 0),
    };
    let jobs = match py_get(&doc, "jobs") {
        Ok(jobs) => jobs.cloned().unwrap_or(Value::Array(Vec::new())),
        Err(name) => return out(format!("UNREADABLE\t{name}\n"), 0),
    };
    let items = match py_iter(&jobs) {
        Ok(items) => items,
        Err(name) => return traceback(String::new(), name),
    };
    let (Ok(failed_status), Ok(error_line)) = (
        regex::Regex::new(r"(?m)^\*\*Status:\*\*\s*script failed"),
        regex::Regex::new("Error|Exception"),
    ) else {
        return traceback(String::new(), "regex");
    };
    let (mut enabled, mut judged) = (0u32, 0u32);
    let mut stdout = String::new();
    for job in items {
        let flag = match py_get(&job, "enabled") {
            Ok(f) => f.is_some_and(truthy),
            Err(name) => return traceback(stdout, name),
        };
        if !flag {
            continue;
        }
        enabled += 1;
        let id = job.get("id").map_or_else(String::new, py_str);
        let Some(files) = newest_three(&Path::new(out_root).join(&id)) else {
            continue;
        };
        if files.len() < 3 {
            continue;
        }
        judged += 1;
        let texts: Vec<String> = files
            .iter()
            .map_while(|p| {
                std::fs::read(p)
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
            })
            .collect();
        if texts.len() < 3 || !texts.iter().all(|t| failed_status.is_match(t)) {
            continue;
        }
        let after = texts[0]
            .split_once("stderr:")
            .map_or(texts[0].as_str(), |(_, rest)| rest);
        let lines: Vec<&str> = splitlines(after)
            .into_iter()
            .map(strip)
            .filter(|l| !l.is_empty())
            .collect();
        let first = lines
            .iter()
            .find(|l| error_line.is_match(l))
            .or_else(|| lines.first())
            .map_or("no stderr", |l| *l);
        let name = job.get("name").map_or_else(|| "?".to_owned(), py_str);
        let shown_id = job.get("id").map_or_else(|| "?".to_owned(), py_str);
        let _ = writeln!(
            stdout,
            "FAIL\t{name}\t{shown_id}\t{}",
            head_chars(first, 200)
        );
    }
    let _ = writeln!(stdout, "COUNT\t{enabled}\t{judged}");
    out(stdout, 0)
}

/// The three newest regular files of a folder, newest first (ties by path, descending);
/// `None` when the folder cannot be listed.
fn newest_three(dir: &Path) -> Option<Vec<std::path::PathBuf>> {
    let mut files: Vec<(f64, std::path::PathBuf)> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter_map(|p| {
            let age = std::fs::metadata(&p).ok()?.modified().ok()?;
            let secs = age
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or_else(|e| -e.duration().as_secs_f64(), |d| d.as_secs_f64());
            Some((secs, p))
        })
        .collect();
    files.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    files.truncate(3);
    Some(files.into_iter().map(|(_, p)| p).collect())
}

// ───────────────────────── (d7c) hook command paths ─────────────────────────

/// A JSON object read in file order — `serde_json::Value` sorts keys, but the lines doctor prints
/// follow the order the events are written in settings.json.
struct Ordered(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Ordered;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Ordered, A::Error> {
                let mut pairs: Vec<(String, Value)> = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, Value>()? {
                    match pairs.iter_mut().find(|(pk, _)| *pk == k) {
                        Some(slot) => slot.1 = v,
                        None => pairs.push((k, v)),
                    }
                }
                Ok(Ordered(pairs))
            }
        }
        d.deserialize_map(V)
    }
}

/// Every hook command of a settings.json, in file order. `Err` is the exception class Python's
/// comprehension raised.
fn hook_commands(text: &str) -> Result<Vec<Value>, Exc> {
    let doc: Value = serde_json::from_str(text).map_err(|_| "JSONDecodeError")?;
    let hooks = py_get(&doc, "hooks")?.filter(|v| truthy(v));
    let Some(hooks) = hooks else {
        return Ok(Vec::new());
    };
    if !hooks.is_object() {
        return Err("AttributeError");
    }
    let raw: HashMap<String, Box<RawValue>> =
        serde_json::from_str(text).map_err(|_| "JSONDecodeError")?;
    let ordered: Ordered = raw
        .get("hooks")
        .and_then(|r| serde_json::from_str(r.get()).ok())
        .ok_or("AttributeError")?;
    let mut commands = Vec::new();
    for (_, groups) in &ordered.0 {
        for group in py_iter(groups)? {
            let inner = py_get(&group, "hooks")?
                .cloned()
                .unwrap_or(Value::Array(Vec::new()));
            for hook in py_iter(&inner)? {
                commands.push(
                    py_get(&hook, "command")?
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                );
            }
        }
    }
    Ok(commands)
}

/// `(?:^|(?<=[\s'"=(]))(/(?:[\w.@+-]+/)*[\w.@+-]+)`: absolute paths written into a command.
fn absolute_paths(cmd: &str) -> Vec<String> {
    let Ok(re) = fancy_regex::Regex::new(r#"(?:^|(?<=[\s'"=(]))(/(?:[\w.@+-]+/)*[\w.@+-]+)"#)
    else {
        return Vec::new();
    };
    re.captures_iter(cmd)
        .filter_map(Result::ok)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_owned()))
        .collect()
}

/// Does the command itself test for the path (`[ -r <path> ]`, or through a variable it was
/// assigned to), so that a missing file is the designed fallback?
fn guarded(cmd: &str, path: &str) -> bool {
    let quoted = regex::escape(path);
    let probe = r#"-[efrxs]\s+["']?"#;
    let direct = regex::Regex::new(&format!("{probe}{quoted}")).is_ok_and(|re| re.is_match(cmd));
    if direct {
        return true;
    }
    let var = regex::Regex::new(&format!(r#"(\w+)=["']?{quoted}"#))
        .ok()
        .and_then(|re| {
            re.captures(cmd)
                .and_then(|c| c.get(1).map(|m| m.as_str().to_owned()))
        });
    var.is_some_and(|name| {
        regex::Regex::new(&format!(r"{probe}\$\{{?{}\b", regex::escape(&name)))
            .is_ok_and(|re| re.is_match(cmd))
    })
}

/// `WORKTREE\t<path>` / `MISSING\t<path>` / `GUARDED\t<path>` per distinct absolute path in a
/// hook command, then `COUNT\t<n>`; `UNREADABLE\t<class>` when settings.json cannot be read.
pub fn hook_paths(settings: &str) -> Outcome {
    let commands = match load_text(settings).and_then(|t| hook_commands(&t)) {
        Ok(commands) => commands,
        Err(name) => return out(format!("UNREADABLE\t{name}\n"), 0),
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut stdout = String::new();
    for cmd in commands {
        // `re.findall(None)` is a TypeError outside the try block: the run dies after what it printed.
        let Value::String(cmd) = cmd else {
            return traceback(stdout, "expected string or bytes-like object");
        };
        for path in absolute_paths(&cmd) {
            if !seen.insert(path.clone()) {
                continue;
            }
            if path.contains("/.claude/worktrees/") {
                let _ = writeln!(stdout, "WORKTREE\t{path}");
            } else if !Path::new(&path).exists() {
                let kind = if guarded(&cmd, &path) {
                    "GUARDED"
                } else {
                    "MISSING"
                };
                let _ = writeln!(stdout, "{kind}\t{path}");
            }
        }
    }
    let _ = writeln!(stdout, "COUNT\t{}", seen.len());
    out(stdout, 0)
}
