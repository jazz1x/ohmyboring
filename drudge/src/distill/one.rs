//! `drudge distill one <queue item file>`: what the ingest worker's drain does for one session —
//! ask the daily budget, then distill — without its marker and queue bookkeeping.

use super::budget;
use super::run::{DistillResult, Session, distill_session};
use super::settings;
use crate::hook::queue::parse_item;
use crate::hook::{Env, Outcome};
use std::path::Path;

fn refuse(mut out: Outcome, why: &str) -> Outcome {
    out.warn(&format!("[distill-one] {why}"));
    out.exit = 2;
    out
}

/// Distill the session the file holds. Prints `ok`, `failed: <reason>` or `deferred: <reason>`;
/// exits 1 only for a failed try (a deferred one is not a failure: the item waits).
pub async fn run(env: &Env, file: &Path) -> Outcome {
    let mut out = Outcome::default();
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) => return refuse(out, &format!("cannot read {}: {e}", file.display())),
    };
    // `json.load(open(path, encoding="utf-8"))` raises on bad bytes, which makes the item unreadable;
    // replacing them would distill a text nobody wrote.
    let Ok(text) = String::from_utf8(bytes) else {
        return refuse(out, &format!("{} is not UTF-8", file.display()));
    };
    let Some(item) = parse_item(&text) else {
        return refuse(out, &format!("{} is not a queue item", file.display()));
    };
    let session = Session {
        text: &item.text,
        origin: &item.origin,
        repo: &item.repo,
        session_id: &item.session_id,
        since: item.since.map(|s| s.secs),
        until: item.until,
    };
    // Python's worker cannot start on a value `int()` cannot read, so not even the budget is asked
    let result = if let Err(crash) = settings::section_min_content_chars(env) {
        DistillResult::Failed(crash.0)
    } else {
        match budget::drain_reason(env, &mut out).await {
            // a budget that cannot be read spends no try: the item waits
            Err(crash) => DistillResult::Deferred(format!("daily budget unmeasured: {}", crash.0)),
            Ok(Some(reason)) => DistillResult::Deferred(reason),
            Ok(None) => distill_session(env, session, &mut out).await,
        }
    };
    out.stdout = match result {
        DistillResult::Ok => "ok\n".to_owned(),
        DistillResult::Deferred(reason) => format!("deferred: {reason}\n"),
        DistillResult::Failed(reason) => {
            out.exit = 1;
            format!("failed: {reason}\n")
        }
    };
    out
}
