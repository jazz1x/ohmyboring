//! `drudge doctor-probe uptake-sensitivity | uptake-self-check | uptake-pipeline [ledger]` —
//! `agents/shared/uptake_core.py --sensitivity-probe | --self-check | --pipeline-probe`, answered
//! by the same scorer the SessionEnd hook runs (`hook::uptake`), not a copy of it.
//!
//! Each prints one line and exits 0, or 1 when the check ran and failed. A check that could not run
//! is `unknown` and exits 0, exactly as Python does; the doctor reads anything else as "cannot
//! measure". A ledger row of a shape Python raises on is a crash here too: nothing on stdout, exit 1.

use crate::hook::transcript::{self, format_of};
use crate::hook::uptake::{self, rows_by_session};
use crate::hook::{Crash, Env, Outcome, ledger};
use serde_json::Value;
use std::collections::HashMap;

fn crashed(c: &Crash) -> Outcome {
    Outcome {
        stdout: String::new(),
        stderr: format!("[doctor-probe] {c}\n"),
        exit: 1,
    }
}

fn line(text: impl AsRef<str>, exit: i32) -> Outcome {
    Outcome {
        stdout: format!("{}\n", text.as_ref()),
        stderr: String::new(),
        exit,
    }
}

fn ledger_arg(env: &Env, ledger_path: Option<&str>) -> String {
    ledger_path.map_or_else(|| ledger::path(env), str::to_owned)
}

fn ts_of(row: &Value) -> Result<f64, Crash> {
    match row.get("ts") {
        None | Some(Value::Null) => Ok(0.0),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0)),
        Some(Value::Bool(b)) => Ok(f64::from(u8::from(*b))),
        Some(v) if !crate::hook::pyfmt::truthy(v) => Ok(0.0),
        Some(_) => Err(Crash("TypeError: ts is not a number".to_owned())),
    }
}

/// The session whose newest row is newest; the first one on a tie, as Python's `max` keeps it.
fn newest_session(by_session: &[(String, Vec<Value>)]) -> Result<&Vec<Value>, Crash> {
    let mut best: Option<(&Vec<Value>, f64)> = None;
    for (_, rows) in by_session {
        let mut top = f64::NEG_INFINITY;
        for r in rows {
            top = top.max(ts_of(r)?);
        }
        if best.is_none_or(|(_, b)| top > b) {
            best = Some((rows, top));
        }
    }
    best.map(|(rows, _)| rows)
        .ok_or_else(|| Crash("ValueError: max() of an empty sequence".to_owned()))
}

/// `uptake_core._probe_main`.
#[must_use]
pub fn sensitivity(env: &Env, ledger_path: Option<&str>) -> Outcome {
    let by_session = match rows_by_session(&ledger_arg(env, ledger_path)) {
        Ok(found) => found.unwrap_or_default(),
        Err(c) => return crashed(&c),
    };
    if by_session.is_empty() {
        return line("uptake_sensitivity=unknown reason=empty_ledger", 0);
    }
    let probed = newest_session(&by_session).and_then(|newest| {
        let (ok, reason) = uptake::sensitivity_probe(newest)?;
        Ok((newest.len(), ok, reason))
    });
    match probed {
        Err(c) => crashed(&c),
        Ok((rows, ok, reason)) => {
            let state = match ok {
                Some(true) => "ok",
                Some(false) => "blind",
                None => "unknown",
            };
            line(
                format!("uptake_sensitivity={state} rows={rows} reason={reason}"),
                i32::from(ok == Some(false)),
            )
        }
    }
}

/// Session id → transcript path over `~/.claude/projects` and `~/.codex/sessions`, the first path
/// in path order winning a name two transcripts share (Python leaves that to the file system).
#[must_use]
pub fn transcript_index(env: &Env) -> HashMap<String, String> {
    let mut found: Vec<std::path::PathBuf> = Vec::new();
    for root in [".claude/projects", ".codex/sessions"] {
        let walker = walkdir::WalkDir::new(env.under_home(root))
            .follow_links(true)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || !e.file_name().to_string_lossy().starts_with('.'));
        found.extend(
            walker
                .flatten()
                .filter(|e| e.file_type().is_file())
                .map(walkdir::DirEntry::into_path)
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl")),
        );
    }
    found.sort();
    let mut index = HashMap::new();
    for path in found {
        if let (Some(stem), Some(whole)) = (path.file_stem(), path.to_str()) {
            index
                .entry(stem.to_string_lossy().into_owned())
                .or_insert_with(|| whole.to_owned());
        }
    }
    index
}

/// `uptake_core._self_check_main`.
#[must_use]
pub fn self_check(env: &Env, ledger_path: Option<&str>) -> Outcome {
    let by_session = match rows_by_session(&ledger_arg(env, ledger_path)) {
        Ok(found) => found.unwrap_or_default(),
        Err(c) => return crashed(&c),
    };
    let index = transcript_index(env);
    // A transcript Python cannot read (`OSError`, `ValueError`) is "no text"; any other failure
    // stops the probe the way Python's uncaught exception does.
    let stopped: std::cell::RefCell<Option<Crash>> = std::cell::RefCell::new(None);
    let transcript_for = |sid: &str| -> String {
        let Some(path) = index.get(sid) else {
            return String::new();
        };
        match transcript::extract(path, format_of(path), env) {
            Ok(read) => read.text,
            Err(c) if transcript::is_read_failure(&c) => String::new(),
            Err(c) => {
                stopped.borrow_mut().get_or_insert(c);
                String::new()
            }
        }
    };
    let rates = uptake::cross_session_rate(&by_session, &transcript_for, 12);
    if let Some(c) = stopped.into_inner() {
        return crashed(&c);
    }
    let ((used, total), (t_used, t_total)) = match rates {
        Ok(r) => r,
        Err(c) => return crashed(&c),
    };
    if total == 0 {
        return line(
            "uptake_self_check=unknown cross=0/0 reason=too_few_sessions_or_transcripts",
            0,
        );
    }
    #[allow(clippy::cast_precision_loss)]
    let rate = used as f64 / total as f64;
    #[allow(clippy::cast_precision_loss)]
    let treatment = (t_total != 0).then(|| t_used as f64 / t_total as f64);
    let ok = uptake::self_check_verdict(rate, treatment);
    let state = match ok {
        Some(true) => "ok",
        Some(false) => "contaminated",
        None => "unknown",
    };
    line(
        format!(
            "uptake_self_check={state} cross={used}/{total} rate={rate:.4} treatment={t_used}/{t_total}"
        ),
        i32::from(ok == Some(false)),
    )
}

/// `uptake_core._pipeline_probe_main`.
#[must_use]
pub fn pipeline(env: &Env, ledger_path: Option<&str>) -> Outcome {
    let rows = match uptake::all_rows(&ledger_arg(env, ledger_path)) {
        Ok(Some(rows)) => rows,
        Ok(None) => return line("uptake_pipeline_probe=unknown reason=no_ledger", 0),
        Err(c) => return crashed(&c),
    };
    if rows.is_empty() {
        return line("uptake_pipeline_probe=unknown reason=empty_ledger", 0);
    }
    let index = transcript_index(env);
    for record in rows.iter().rev() {
        let Some(obj) = record.as_object() else {
            return crashed(&Crash(
                "AttributeError: row has no attribute 'get'".to_owned(),
            ));
        };
        let Some(path) = obj
            .get("session_id")
            .and_then(Value::as_str)
            .and_then(|sid| index.get(sid))
        else {
            continue;
        };
        let (ok, reason) = match uptake::pipeline_probe(env, std::slice::from_ref(record), path) {
            Ok(found) => found,
            Err(c) => return crashed(&c),
        };
        let Some(ok) = ok else { continue };
        let state = if ok { "ok" } else { "blind" };
        return line(
            format!("uptake_pipeline_probe={state} reason={reason}"),
            i32::from(!ok),
        );
    }
    line(
        "uptake_pipeline_probe=unknown reason=no_ledger_session_has_a_transcript",
        0,
    )
}
