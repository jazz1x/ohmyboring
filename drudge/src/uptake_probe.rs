//! `drudge doctor-probe uptake-sensitivity | uptake-self-check | uptake-pipeline [ledger]` —
//! `agents/shared/uptake_core.py --sensitivity-probe | --self-check | --pipeline-probe`, answered
//! by the same scorer the SessionEnd hook runs (`hook::uptake`), not a copy of it.
//!
//! Each prints one line and exits 0, or 1 when the check ran and failed. A check that could not run
//! is `unknown` and exits 0, exactly as Python does; the doctor reads anything else as "cannot
//! measure". A ledger row or hit outside the schema its writers use is left out, counted on
//! stderr, and costs the probe nothing: the exit code never says "blind" because of it.

use crate::hook::transcript::{self, format_of};
use crate::hook::uptake::{self, Record, Skipped, rows_by_session};
use crate::hook::{Crash, Env, Outcome, ledger};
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

/// `outcome`, with the one stderr line that says what the ledger read left out.
fn noted(mut outcome: Outcome, skipped: Skipped) -> Outcome {
    if let Some(note) = skipped.line("doctor-probe") {
        outcome.stderr.push_str(&note);
        outcome.stderr.push('\n');
    }
    outcome
}

fn ts_of(row: &Record) -> f64 {
    row.ts
        .as_ref()
        .and_then(serde_json::Number::as_f64)
        .unwrap_or(0.0)
}

/// The session whose newest row is newest; the first one on a tie, as Python's `max` keeps it.
fn newest_session(by_session: &[(String, Vec<Record>)]) -> Option<&Vec<Record>> {
    let mut best: Option<(&Vec<Record>, f64)> = None;
    for (_, rows) in by_session {
        let top = rows.iter().map(ts_of).fold(f64::NEG_INFINITY, f64::max);
        if best.is_none_or(|(_, b)| top > b) {
            best = Some((rows, top));
        }
    }
    best.map(|(rows, _)| rows)
}

/// `uptake_core._probe_main`.
#[must_use]
pub fn sensitivity(env: &Env, ledger_path: Option<&str>) -> Outcome {
    let (by_session, skipped) = match rows_by_session(&ledger_arg(env, ledger_path)) {
        Ok(found) => found.unwrap_or_default(),
        Err(c) => return crashed(&c),
    };
    let Some(newest) = newest_session(&by_session) else {
        return noted(
            line("uptake_sensitivity=unknown reason=empty_ledger", 0),
            skipped,
        );
    };
    match uptake::sensitivity_probe(newest) {
        Err(c) => crashed(&c),
        Ok((ok, reason)) => {
            let state = match ok {
                Some(true) => "ok",
                Some(false) => "blind",
                None => "unknown",
            };
            noted(
                line(
                    format!(
                        "uptake_sensitivity={state} rows={} reason={reason}",
                        newest.len()
                    ),
                    i32::from(ok == Some(false)),
                ),
                skipped,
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
    let (by_session, skipped) = match rows_by_session(&ledger_arg(env, ledger_path)) {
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
        return noted(
            line(
                "uptake_self_check=unknown cross=0/0 reason=too_few_sessions_or_transcripts",
                0,
            ),
            skipped,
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
    noted(
        line(
            format!(
                "uptake_self_check={state} cross={used}/{total} rate={rate:.4} treatment={t_used}/{t_total}"
            ),
            i32::from(ok == Some(false)),
        ),
        skipped,
    )
}

/// `uptake_core._pipeline_probe_main`.
#[must_use]
pub fn pipeline(env: &Env, ledger_path: Option<&str>) -> Outcome {
    let (rows, skipped) = match uptake::all_rows(&ledger_arg(env, ledger_path)) {
        Ok(Some(found)) => found,
        Ok(None) => return line("uptake_pipeline_probe=unknown reason=no_ledger", 0),
        Err(c) => return crashed(&c),
    };
    if rows.is_empty() {
        return noted(
            line("uptake_pipeline_probe=unknown reason=empty_ledger", 0),
            skipped,
        );
    }
    let index = transcript_index(env);
    for record in rows.iter().rev() {
        let Some(path) = index.get(&record.session_id) else {
            continue;
        };
        let (ok, reason) = match uptake::pipeline_probe(env, std::slice::from_ref(record), path) {
            Ok(found) => found,
            Err(c) => return crashed(&c),
        };
        let Some(ok) = ok else { continue };
        let state = if ok { "ok" } else { "blind" };
        return noted(
            line(
                format!("uptake_pipeline_probe={state} reason={reason}"),
                i32::from(!ok),
            ),
            skipped,
        );
    }
    noted(
        line(
            "uptake_pipeline_probe=unknown reason=no_ledger_session_has_a_transcript",
            0,
        ),
        skipped,
    )
}
