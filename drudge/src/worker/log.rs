//! The worker's two events (`hermes-ingest-worker`): `ingest_offer` for what the scan did with a
//! session, `ingest_queue` for what the drain did with one. `doctor` reads the second.

use crate::hook::collect::workflow;
use crate::hook::{Env, Outcome, events};
use crate::workflow::{WorkflowNode, WorkflowOutcome};
use serde_json::{Value, json};

const COMPONENT: &str = "hermes-ingest-worker";

/// `ingest_offer`'s three statuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Queued,
    Skipped,
    Ok,
}

impl Offer {
    fn name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Skipped => "skipped",
            Self::Ok => "ok",
        }
    }

    /// `workflow_contract.worker_fields("ingest_offer", status)`.
    fn node(self) -> (WorkflowNode, WorkflowOutcome) {
        match self {
            Self::Queued => (WorkflowNode::TranscriptPrepared, WorkflowOutcome::Continue),
            Self::Skipped => (WorkflowNode::Skipped, WorkflowOutcome::Skip),
            Self::Ok => (WorkflowNode::ReadinessProjected, WorkflowOutcome::Pass),
        }
    }
}

/// `_log_worker_event("ingest_offer", status, agent=…, **fields)`.
pub async fn offer(
    env: &Env,
    status: Offer,
    agent: &str,
    fields: Vec<(&'static str, Value)>,
    out: &mut Outcome,
) {
    let (node, outcome) = status.node();
    let mut all: Vec<(&str, Value)> = vec![("agent", json!(agent))];
    all.extend(workflow(node, outcome));
    all.extend(fields);
    events::try_append(env, COMPONENT, "ingest_offer", status.name(), &all, out).await;
}

/// `_log_queue(status, reason, **fields)`: `ok`, `failed`, `dead`, `skipped` or `deferred`.
pub async fn queue(
    env: &Env,
    status: &str,
    reason: &str,
    fields: Vec<(&'static str, Value)>,
    out: &mut Outcome,
) {
    let mut all: Vec<(&str, Value)> = vec![("reason", json!(reason))];
    all.extend(fields);
    events::try_append(env, COMPONENT, "ingest_queue", status, &all, out).await;
}
