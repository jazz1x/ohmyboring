//! A distillation's result as a `distill_resolution` event (`distill/resolution_event.py`).
//!
//! One row per session whose run reached a verdict, plus the skip-shaped rows: a skip the model
//! chose, a transcript with no evidence word, and a run that spent tokens and ended with no note
//! (see [`log_unfinished`]).

use super::model::Usage;
use super::polish::PolishResult;
use super::resolution::Report;
use crate::hook::{Crash, Env, Outcome, events};
use crate::workflow::{MEMORY_INGEST_GRAPH, WorkflowNode, WorkflowOutcome};
use serde_json::{Value, json};

/// The `reason`s of [`log_unfinished`]'s rows. Doctor's d4 skips them when it picks a session's
/// last verdict (`events.UNFINISHED_REASONS` in Python is the same list).
pub const UNFINISHED_REASONS: [&str; 4] = [
    "draft_unusable",
    "note_unusable",
    "budget_stopped",
    "run_crashed",
];

/// Who a row is about.
#[derive(Debug, Clone, Copy)]
pub struct Subject<'a> {
    pub session_id: &'a str,
    pub origin: &'a str,
    pub repo: &'a str,
}

fn workflow_fields(node: WorkflowNode, outcome: WorkflowOutcome) -> [(&'static str, Value); 3] {
    [
        ("workflow", json!(MEMORY_INGEST_GRAPH.name)),
        ("workflow_node", json!(node.as_str())),
        ("workflow_outcome", json!(outcome.as_str())),
    ]
}

/// `workflow_contract.resolution_fields`: the graph node and outcome a verdict projects to.
fn resolution_fields(
    verifier_status: &str,
    remember_status: &str,
) -> Result<[(&'static str, Value); 3], Crash> {
    let (node, outcome) = match (verifier_status, remember_status) {
        ("pass" | "repaired", "remembered") => {
            (WorkflowNode::RememberRequested, WorkflowOutcome::Pass)
        }
        ("pass" | "repaired", "duplicate") => {
            (WorkflowNode::RememberRequested, WorkflowOutcome::Duplicate)
        }
        ("pass" | "repaired", "failed" | "refused") => {
            (WorkflowNode::RememberRequested, WorkflowOutcome::Fail)
        }
        ("failed", "not_called") => (WorkflowNode::ResolutionRepaired, WorkflowOutcome::Fail),
        _ => {
            return Err(Crash(format!(
                "ValueError: unknown resolution workflow projection: \
                 verifier_status={} remember_status={}",
                crate::verdict_window::py_repr(verifier_status),
                crate::verdict_window::py_repr(remember_status)
            )));
        }
    };
    Ok(workflow_fields(node, outcome))
}

fn polish_fields(polish: Option<&PolishResult>) -> (Value, Value) {
    match polish {
        None => (Value::Null, Value::Null),
        Some(PolishResult::Polished(_)) => (json!("polished"), Value::Null),
        Some(PolishResult::Kept(kept)) => (json!("kept"), json!(kept.reason)),
    }
}

/// `log_resolution_event`: the verdict of a note that was drafted — remembered, or given up on.
pub async fn log_resolution_event(
    env: &Env,
    out: &mut Outcome,
    subject: Subject<'_>,
    report: &Report,
    (verifier_status, remember_status): (&str, &str),
    polish: Option<&PolishResult>,
    usage: Usage,
) -> Result<(), Crash> {
    let ok = matches!(verifier_status, "pass" | "repaired")
        && matches!(remember_status, "remembered" | "duplicate");
    let (polish_status, polish_reason) = polish_fields(polish);
    let mut fields: Vec<(&str, Value)> = vec![
        ("session_id", json!(subject.session_id)),
        ("origin", json!(subject.origin)),
        ("repo", json!(subject.repo)),
        ("resolution", json!(report.resolution)),
        ("verifier_status", json!(verifier_status)),
        ("missing_fields", json!(report.missing)),
        ("claim_count", json!(report.claim_count)),
        ("numbers_seen", json!(report.evidence_tokens_seen.len())),
        ("numbers_kept", json!(report.evidence_tokens_kept.len())),
        ("remember_status", json!(remember_status)),
        ("polish_status", polish_status),
        ("polish_reason", polish_reason),
    ];
    fields.extend(usage.fields());
    fields.extend(resolution_fields(verifier_status, remember_status)?);
    if let Err(e) = events::append(
        env,
        "distill-session",
        "distill_resolution",
        if ok { "ok" } else { "failed" },
        &fields,
        out,
    )
    .await
    {
        out.warn(&format!("[distill-session] event log write failed: {e}"));
    }
    Ok(())
}

/// `log_skip_event`: a session that ends without a note, named. `usage` is `Some` where the model
/// was called, so the row carries the tokens the run spent.
pub async fn log_skip_event(
    env: &Env,
    out: &mut Outcome,
    subject: Subject<'_>,
    resolution: &str,
    reason: &str,
    usage: Option<Usage>,
) {
    let mut fields: Vec<(&str, Value)> = vec![
        ("session_id", json!(subject.session_id)),
        ("origin", json!(subject.origin)),
        ("repo", json!(subject.repo)),
        ("resolution", json!(resolution)),
        ("verifier_status", json!("skipped")),
        ("missing_fields", json!([])),
        ("claim_count", json!(0)),
        ("numbers_seen", json!(0)),
        ("numbers_kept", json!(0)),
        ("remember_status", json!("skipped")),
        ("reason", json!(reason)),
    ];
    if let Some(usage) = usage {
        fields.extend(usage.fields());
    }
    fields.extend(workflow_fields(
        WorkflowNode::Skipped,
        WorkflowOutcome::Skip,
    ));
    events::try_append(
        env,
        "distill-session",
        "distill_resolution",
        "ok",
        &fields,
        out,
    )
    .await;
}

/// A run that called the model and ended with no row of its own (the model gave nothing usable, the
/// answer made no note, the day's budget stopped it, or the run crashed). Python wrote none, so the
/// tokens it spent never reached the day's sum and the budget leaked.
///
/// The row is the skip's shape — `status ok`, `verifier_status skipped` — so it is not a failed
/// verdict (`drudge events recent-resolution-failures` counts only `failed`), and it carries the
/// usage fields the budget sums. `reason` says which way the run ended.
pub async fn log_unfinished(
    env: &Env,
    out: &mut Outcome,
    subject: Subject<'_>,
    resolution: &str,
    reason: &str,
    usage: Usage,
) {
    if usage.calls == 0 {
        return;
    }
    log_skip_event(env, out, subject, resolution, reason, Some(usage)).await;
}
