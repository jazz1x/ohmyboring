//! The drain half of a tick: take the oldest queued sessions, check the day's budget and that the
//! door and the model can be reached, then distill each and settle its queue file by how the try
//! ended. Branches on [`DistillResult`], never on a process's exit code.
//!
//! A queue file goes only when its session is finished (done) or given up on (dead), and only if it
//! is still the file this tick read — `enqueue` may have put a newer tail into it since.

use super::knobs::Knobs;
use super::lock::Tick;
use super::log;
use super::queue_files::{drain, remove_if_unchanged};
use crate::card_run::py_oserror;
use crate::distill::budget;
use crate::distill::model::Settings;
use crate::distill::run::{DistillResult, Session, distill_session};
use crate::hook::collect::write_door_closed_with;
use crate::hook::queue::QueueItem;
use crate::hook::{Crash, Env, Outcome, markers};
use serde_json::json;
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
async fn attempt(env: &Env, item: &QueueItem, out: &mut Outcome) -> DistillResult {
    if let Some(scripted) = knob_scripted(env, &item.session_id) {
        return scripted;
    }
    let session = Session {
        text: &item.text,
        origin: &item.origin,
        repo: &item.repo,
        session_id: &item.session_id,
        since: item.since.map(|s| s.secs),
        until: item.until,
    };
    distill_session(env, session, out).await
}

/// `_drain_one`.
async fn drain_one(env: &Env, item: &QueueItem, out: &mut Outcome) -> Result<Settled, Crash> {
    let sid = item.session_id.as_str();
    if markers::is_done(env, sid) {
        remove_if_unchanged(env, item)?;
        return Ok(settled("skipped", "already_done"));
    }
    knob_kill(env, "before_distill");
    match attempt(env, item, out).await {
        DistillResult::Ok => {
            knob_kill(env, "after_distill");
            knob_requeue(env, item);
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
            markers::mark_retry(env, sid, &reason, out)?;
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
pub async fn run(env: &Env, knobs: &Knobs, tick: &Tick, out: &mut Outcome) -> Result<(), Crash> {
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
        let result = drain_one(env, item, out).await?;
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
        tick.touch();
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

/// `DRUDGE_TEST_REQUEUE=<sid>`: a hook queues that session again (a later turn) while the worker
/// has it, so its queue file is no longer the item the worker read.
#[cfg(feature = "test-knobs")]
fn knob_requeue(env: &Env, item: &QueueItem) {
    if env.nonempty("DRUDGE_TEST_REQUEUE") == Some(item.session_id.as_str()) {
        let mut later = item.clone();
        later.enqueued_at = 1000.0;
        let path = crate::hook::queue::item_path(env, &item.session_id);
        let body = serde_json::json!({
            "session_id": later.session_id, "agent": later.agent, "origin": later.origin,
            "repo": later.repo, "text": later.text, "enqueued_at": later.enqueued_at,
            "since": null, "until": later.until,
        });
        let _ = std::fs::write(path, body.to_string());
    }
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
