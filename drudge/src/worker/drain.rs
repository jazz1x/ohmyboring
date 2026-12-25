//! The drain half of a tick: take the oldest queued sessions, check the day's budget and that the
//! door and the model can be reached, then distill each and settle its queue file by how the try
//! ended. Branches on [`DistillResult`], never on a process's exit code.
//!
//! A queue file goes only when its session is finished (done) or given up on (dead), and only if it
//! is still the file this tick read — `enqueue` may have put a newer tail into it since.

use super::knobs::Knobs;
use super::log;
use super::queue_files::{drain, read_current, remove_if_unchanged, same_item};
use crate::card_run::py_oserror;
use crate::distill::budget;
use crate::distill::model::Settings;
use crate::distill::run::{DistillResult, Session, distill_session};
use crate::hook::collect::write_door_closed_with;
use crate::hook::queue::{QueueItem, Since};
use crate::hook::{Crash, Env, Outcome, markers};
use futures_util::FutureExt as _;
use serde_json::json;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

/// How one queued session ended this tick.
#[derive(Debug, PartialEq, Eq)]
struct Settled {
    status: &'static str,
    reason: String,
}

fn settled(status: &'static str, reason: &str) -> Settled {
    Settled {
        status,
        reason: reason.to_owned(),
    }
}

/// The agents of the items, sorted and joined, as the deferred events name them.
fn agents(items: &[QueueItem]) -> String {
    let mut names: Vec<&str> = items.iter().map(|i| i.agent.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    names.join(",")
}

/// `_budget_defer_reason(_budget_state())` — a budget that cannot be read spends no try.
async fn budget_reason(env: &Env, out: &mut Outcome) -> Option<String> {
    if let Some(told) = knob_budget(env) {
        return (told != "within").then_some(told);
    }
    match budget::drain_reason(env, out).await {
        Ok(reason) => reason,
        Err(crash) => Some(format!("daily budget unmeasured: {}", crash.0)),
    }
}

/// What a socket to `url`'s host answers within five seconds: nothing, or why not.
async fn connects(label: &str, url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).ok();
    let host = parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .unwrap_or_default()
        .to_owned();
    let port = parsed
        .as_ref()
        .and_then(reqwest::Url::port_or_known_default)
        .unwrap_or(80);
    let attempt = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await;
    match attempt {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(format!(
            "{label} {host}:{port} unreachable: {}",
            py_oserror(&e, None)
        )),
        Err(_) => Err(format!("{label} {host}:{port} unreachable: timed out")),
    }
}

/// `_reachable` — the door's `/health` says it can write, the door and the model answer on their
/// sockets. `Ok(Some(why))`: not now, and the queue waits without a try spent.
async fn unreachable(env: &Env) -> Result<Option<String>, Crash> {
    if let Some(told) = knob_reachable(env) {
        return Ok((told != "yes").then_some(told));
    }
    if let Some(why) = write_door_closed_with(env, Duration::from_secs(15), 0).await? {
        return Ok(Some(why));
    }
    if let Err(why) = connects("door", &env.door_url()).await {
        return Ok(Some(why));
    }
    Ok(connects("llm", &Settings::from_env(env).base_url)
        .await
        .err())
}

/// `_attempt`, as the result type says it ended.
async fn attempt(
    env: &Env,
    item: &QueueItem,
    since: Option<f64>,
    out: &mut Outcome,
) -> DistillResult {
    let session = Session {
        text: &item.text,
        origin: &item.origin,
        repo: &item.repo,
        session_id: &item.session_id,
        since,
        until: item.until,
    };
    // A panic in one session's distill is that session's failed try, as Python's `except
    // Exception` makes it; it must not take the tick and the sessions behind it down.
    let run = async {
        if let Some(scripted) = knob_scripted(env, &item.session_id) {
            return scripted;
        }
        distill_session(env, session, out).await
    };
    match AssertUnwindSafe(run).catch_unwind().await {
        Ok(result) => result,
        Err(panic) => {
            let said = panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            DistillResult::Failed(format!("panic: {said}"))
        }
    }
}

/// A retry marker that cannot be read (not UTF-8) is thrown away and the count starts again, so one
/// broken file does not end the tick; `Err` only when no marker can be written at all.
pub(super) fn mark_retry_anyway(
    env: &Env,
    sid: &str,
    reason: &str,
    out: &mut Outcome,
) -> Result<(), Crash> {
    if markers::mark_retry(env, sid, reason, out).is_ok() {
        return Ok(());
    }
    let broken = markers::mark_dir(env).join(format!("{}.retry", markers::safe_id(sid)));
    out.warn(&format!(
        "[ingest-worker] {sid}: retry marker unreadable; counting from one again"
    ));
    let _ = std::fs::remove_file(broken);
    markers::mark_retry(env, sid, reason, out).map(|_| ())
}

/// The session was queued again while this item was distilled (the file is not the item that was
/// read): rewrite the file at once as the item the end hook would have queued had it run after the
/// done marker — the text after what was just distilled, `since` the time the done marker gets.
/// Nothing new, or less than the hook's floor: the file goes. A new text that does not begin with
/// the old one keeps its text and only learns the `since`. The distill of the first part failing
/// never gets here, so the new file stays as it is and holds everything.
async fn carry_the_tail(env: &Env, item: &QueueItem, out: &mut Outcome) -> Result<(), Crash> {
    let Some(now) = read_current(env, &item.session_id) else {
        return Ok(()); // gone, or something nothing can read: not ours to rewrite
    };
    if same_item(&now, item) {
        return Ok(());
    }
    let mut tail = now.clone();
    tail.since = Some(Since::float(item.enqueued_at));
    if let Some(rest) = now.text.strip_prefix(item.text.as_str()) {
        if rest.trim_start_matches('\n').chars().count() < crate::hook::distill::MIN_CHARS {
            remove_if_unchanged(env, &now)?;
            return Ok(());
        }
        // The turns are joined by a line end; the hook's text for the same turns has none in front.
        rest.trim_start_matches('\n').clone_into(&mut tail.text);
    }
    crate::hook::queue::enqueue(env, &tail, out).await?;
    Ok(())
}

/// A queue file whose item was queued before the session's done time is that note's own: done. One
/// queued after it is a later turn and not done, whatever marker is there.
fn already_done(env: &Env, item: &QueueItem) -> bool {
    markers::done_time(env, &item.session_id).is_some_and(|at| item.enqueued_at <= at + SAME_MOMENT)
}

/// The done marker holds a time that went through a file's clock: a few hundredths of a second
/// either way is the same moment.
const SAME_MOMENT: f64 = 0.01;

/// `_drain_one`.
async fn drain_one(env: &Env, item: &QueueItem, out: &mut Outcome) -> Result<Settled, Crash> {
    let sid = item.session_id.as_str();
    if already_done(env, item) {
        remove_if_unchanged(env, item)?;
        return Ok(settled("skipped", "already_done"));
    }
    knob_kill(env, "before_distill");
    match attempt(env, item, item.since.map(|s| s.secs), out).await {
        DistillResult::Ok => {
            knob_kill(env, "after_distill");
            knob_requeue(env, item);
            // The file first, the marker second. A kill between them leaves the file already
            // holding only the part that is not in memory, with its own `since`; the marker is
            // missing, which costs nothing (the next tick distills that part and writes it).
            // The other order would leave a file holding everything beside a marker that says part
            // of it is done, and the part would be written twice or dropped as a duplicate.
            carry_the_tail(env, item, out).await?;
            markers::mark_done(env, sid, Some(item.enqueued_at))?;
            knob_kill(env, "after_marker");
            remove_if_unchanged(env, item)?;
            Ok(settled("ok", ""))
        }
        DistillResult::Deferred(reason) => Ok(Settled {
            status: "deferred",
            reason,
        }),
        DistillResult::Failed(reason) => {
            knob_requeue(env, item);
            mark_retry_anyway(env, sid, &reason, out)?;
            if markers::is_dead(env, sid) {
                remove_if_unchanged(env, item)?;
                return Ok(Settled {
                    status: "dead",
                    reason,
                });
            }
            Ok(Settled {
                status: "failed",
                reason,
            })
        }
    }
}

/// `_drain_queue`. The budget is asked again before each session: the one before this one may have
/// spent what was left of the day.
pub async fn run(env: &Env, knobs: &Knobs, out: &mut Outcome) -> Result<(), Crash> {
    if knob_no_drain(env) {
        return Ok(());
    }
    let items = drain(
        env,
        Some(usize::try_from(knobs.queue_per_tick).unwrap_or(0)),
        out,
    )?;
    if items.is_empty() {
        return Ok(());
    }
    let mut left = items.as_slice();
    let mut reachable_checked = false;
    while let Some((item, rest)) = left.split_first() {
        if let Some(reason) = budget_reason(env, out).await {
            out.warn(&format!("[ingest-worker] queue deferred: {reason}"));
            log::queue(
                env,
                "deferred",
                &reason,
                vec![
                    ("agent", json!(agents(left))),
                    ("queued", json!(left.len())),
                ],
                out,
            )
            .await;
            return Ok(());
        }
        if !reachable_checked {
            reachable_checked = true;
            if let Some(why) = unreachable(env).await? {
                out.warn(&format!("[ingest-worker] queue deferred: {why}"));
                log::queue(
                    env,
                    "deferred",
                    &format!("unreachable: {why}"),
                    vec![
                        ("agent", json!(agents(left))),
                        ("queued", json!(left.len())),
                    ],
                    out,
                )
                .await;
                return Ok(());
            }
        }
        // One session's trouble is that session's: it stays queued and the others go on.
        let result = match drain_one(env, item, out).await {
            Ok(result) => result,
            Err(crash) => {
                out.warn(&format!("[ingest-worker] {}: {crash}", item.session_id));
                settled("failed", &crash.0)
            }
        };
        log::queue(
            env,
            result.status,
            &result.reason,
            vec![
                ("agent", json!(item.agent)),
                ("session_id", json!(item.session_id)),
            ],
            out,
        )
        .await;
        left = rest;
    }
    Ok(())
}

// What a test script can say instead of the model, the budget and the sockets. Compiled only into
// test builds; the shipped binary has none of it.
#[cfg(feature = "test-knobs")]
fn knob_scripted(env: &Env, sid: &str) -> Option<DistillResult> {
    let rules = env.nonempty("DRUDGE_TEST_DISTILL")?;
    let line = rules
        .split(';')
        .find_map(|rule| rule.strip_prefix(&format!("{sid}=")))
        .unwrap_or("ok");
    assert!(line != "panic", "DRUDGE_TEST_DISTILL: {sid} panics");
    Some(match line.split_once(':') {
        Some(("failed", why)) => DistillResult::Failed(why.to_owned()),
        Some(("deferred", why)) => DistillResult::Deferred(why.to_owned()),
        _ => DistillResult::Ok,
    })
}

#[cfg(not(feature = "test-knobs"))]
fn knob_scripted(_env: &Env, _sid: &str) -> Option<DistillResult> {
    None
}

/// `DRUDGE_TEST_NO_DRAIN`: a test that compares only the offer scan leaves the queue alone.
#[cfg(feature = "test-knobs")]
fn knob_no_drain(env: &Env) -> bool {
    env.nonempty("DRUDGE_TEST_NO_DRAIN").is_some()
}

#[cfg(not(feature = "test-knobs"))]
fn knob_no_drain(_env: &Env) -> bool {
    false
}

/// `DRUDGE_TEST_BUDGET`: `within`, or the reason the day is closed.
#[cfg(feature = "test-knobs")]
fn knob_budget(env: &Env) -> Option<String> {
    env.nonempty("DRUDGE_TEST_BUDGET").map(str::to_owned)
}

#[cfg(not(feature = "test-knobs"))]
fn knob_budget(_env: &Env) -> Option<String> {
    None
}

/// `DRUDGE_TEST_REACHABLE`: `yes`, or why not.
#[cfg(feature = "test-knobs")]
fn knob_reachable(env: &Env) -> Option<String> {
    env.nonempty("DRUDGE_TEST_REACHABLE").map(str::to_owned)
}

#[cfg(not(feature = "test-knobs"))]
fn knob_reachable(_env: &Env) -> Option<String> {
    None
}

/// `DRUDGE_TEST_KILL=<point>`: leave the process at that point, as a killed tick does.
#[cfg(feature = "test-knobs")]
fn knob_kill(env: &Env, point: &str) {
    if env.nonempty("DRUDGE_TEST_KILL") == Some(point) {
        std::process::exit(137);
    }
}

#[cfg(not(feature = "test-knobs"))]
fn knob_kill(_env: &Env, _point: &str) {}

/// `DRUDGE_TEST_REQUEUE=<sid>=<transcript>`: the real end hook runs on that transcript, as one does
/// when a session gets a later turn, while the worker has the session: its queue file is then no
/// longer the item the worker read.
#[cfg(feature = "test-knobs")]
fn knob_requeue(env: &Env, item: &QueueItem) {
    use std::io::Write as _;
    let Some(rule) = env.nonempty("DRUDGE_TEST_REQUEUE") else {
        return;
    };
    let Some((sid, transcript)) = rule.split_once('=') else {
        return;
    };
    if sid != item.session_id {
        return;
    }
    let payload = serde_json::json!({
        "transcript_path": transcript, "cwd": "", "session_id": sid,
        "hook_event_name": "SessionEnd",
    });
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Ok(mut child) = std::process::Command::new(exe)
        .args(["hook", "distill"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.to_string().as_bytes());
    }
    let _ = child.wait();
}

#[cfg(not(feature = "test-knobs"))]
fn knob_requeue(_env: &Env, _item: &QueueItem) {}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[tokio::test]
    async fn a_socket_that_answers_is_reachable_and_one_that_does_not_is_named() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(
            connects("llm", &format!("http://127.0.0.1:{port}/v1")).await,
            Ok(())
        );
        drop(listener);
        let why = connects("llm", &format!("http://127.0.0.1:{port}/v1"))
            .await
            .unwrap_err();
        assert!(
            why.starts_with(&format!("llm 127.0.0.1:{port} unreachable: [Errno ")),
            "{why}"
        );
    }
}
