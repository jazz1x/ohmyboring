//! What the Python door did around `POST /repairs/split-subjects` once the engine had answered
//! (`door._split_merge_via_engine`): queue the reread, and settle the Slack card row with what the
//! merge came to. Switched on with `BORING_SPLIT_SETTLE=on`: while the Python door still fronts
//! this route it settles the row itself, and a second writer would reread twice, record
//! `subject_merged` twice and rewrite the card row twice.
//!
//! "The engine did not answer" (a timeout or a 502 from the engine) has no second process to
//! blame here, so it is the merge not finishing in `merge_timeout` (the door's `DOOR_TIMEOUT`,
//! 130 s) or the store refusing it. Either way the merge may have committed, so the reread is
//! queued without counts and the row says so, as the door's did. Only the wait has the deadline:
//! the merge keeps running on its own task and may still commit, as the engine's did once the
//! door's client had hung up; its end is one log line (`log_late_merge`).

use std::time::Duration;

use serde_json::{Value, json};

use super::AppState;
use crate::split_card::{self, CardOutcome, Lang, RowRef};
use crate::split_reread::{Merge, Outcome};

const DEFAULT_MERGE_TIMEOUT: Duration = Duration::from_secs(130);
const SLACK_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_SLACK_API: &str = "https://slack.com/api";

/// Process-wide settings of the settle step, read once at start.
#[derive(Clone)]
pub(crate) struct SplitSettle {
    /// This process queues the reread and settles the card row.
    pub(crate) enabled: bool,
    /// The bot token, as the door read `SLACK_BOT_TOKEN` (the first of a comma list).
    pub(crate) slack_token: Option<String>,
    pub(crate) slack_api: String,
    pub(crate) merge_timeout: Duration,
}

/// Hand-written: `slack_token` is a secret.
impl std::fmt::Debug for SplitSettle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SplitSettle")
            .field("enabled", &self.enabled)
            .field("slack_token", &self.slack_token.as_ref().map(|_| "***"))
            .field("slack_api", &self.slack_api)
            .field("merge_timeout", &self.merge_timeout)
            .finish()
    }
}

impl Default for SplitSettle {
    fn default() -> Self {
        Self {
            enabled: false,
            slack_token: None,
            slack_api: DEFAULT_SLACK_API.to_owned(),
            merge_timeout: DEFAULT_MERGE_TIMEOUT,
        }
    }
}

impl SplitSettle {
    pub(crate) fn from_env() -> Self {
        let env = |name: &str| crate::config::env_set(name);
        Self {
            enabled: env("BORING_SPLIT_SETTLE").as_deref() == Some("on"),
            slack_token: env("SLACK_BOT_TOKEN")
                .and_then(|list| list.split(',').next().map(|t| t.trim().to_owned()))
                .filter(|t| !t.is_empty()),
            slack_api: env("BORING_SLACK_API_URL").unwrap_or_else(|| DEFAULT_SLACK_API.to_owned()),
            merge_timeout: env("BORING_SPLIT_MERGE_TIMEOUT_SECS")
                .and_then(|v| v.parse().ok())
                .map_or(DEFAULT_MERGE_TIMEOUT, Duration::from_secs),
        }
    }
}

/// Why a merge got no answer — the words the card row carries.
pub(crate) enum Unanswered {
    /// The store refused the merge: the door saw `engine answered 502`.
    StoreFailed,
    /// The merge ran past `merge_timeout`: the door saw `engine unreachable: timed out`.
    TimedOut,
}

impl Unanswered {
    fn reason(&self) -> &'static str {
        match self {
            Self::StoreFailed => "engine answered 502",
            Self::TimedOut => "engine unreachable: timed out",
        }
    }
}

/// A committed merge: queue its reread and, when it came with a card row, settle the row once the
/// reread that covers it has ended.
pub(crate) fn after_merge(s: &AppState, merge: Merge, row: Option<RowRef>) {
    let answer = super::http::enqueue_reread(s, merge.clone());
    let Some(row) = row else { return };
    let settings = std::sync::Arc::clone(&s.split_settle);
    let lang = Lang::of(s.cfg.note_lang);
    tokio::spawn(async move {
        let outcome = answer.await.unwrap_or_else(|_| Outcome::Failed {
            error: json!({"error": "reread worker ended without an answer"}),
        });
        if let Outcome::Failed { error } = &outcome {
            eprintln!(
                "[door] reread after merging {:?} failed: {}",
                merge.subject,
                split_card::py_str(error)
            );
        }
        show_row(
            &settings,
            &row,
            &split_card::from_reread(&merge, &outcome, lang),
            lang,
        )
        .await;
    });
}

/// A merge that outlived its deadline keeps running; when it ends nobody is waiting, as nobody was
/// waiting on the engine once the door's client had hung up. Its end is one line on stderr — the
/// reread without counts is already queued, so no `subject_merged` states counts nobody saw.
pub(crate) fn log_late_merge(
    subject: String,
    merging: tokio::task::JoinHandle<anyhow::Result<Option<crate::split_subjects::Merged>>>,
) {
    tokio::spawn(async move {
        let end = match merging.await {
            Ok(Ok(Some(merged))) => format!(
                "committed ({} rows deleted, {} notes reread)",
                merged.deleted_rows, merged.reread_notes
            ),
            Ok(Ok(None)) => "found no group".to_owned(),
            Ok(Err(e)) => format!("failed: {e:#}"),
            Err(e) => format!("task ended: {e}"),
        };
        eprintln!("[door] merge of {subject:?} ended after its answer was given up on — {end}");
        #[cfg(test)]
        LATE_MERGE_ENDED.notify_one();
    });
}

/// Tests wait on it for the late merge's end; a permit is kept if it ended first.
#[cfg(test)]
static LATE_MERGE_ENDED: tokio::sync::Notify = tokio::sync::Notify::const_new();

#[cfg(test)]
pub(super) async fn late_merge_ended() {
    LATE_MERGE_ENDED.notified().await;
}

/// A merge nobody saw the end of: reread all the same, without counts, and say 응답 없음 on the row.
pub(crate) fn after_unanswered(s: &AppState, subject: &str, row: Option<RowRef>, why: &Unanswered) {
    drop(super::http::enqueue_reread(
        s,
        Merge {
            subject: subject.to_owned(),
            deleted_rows: None,
            reread_notes: None,
            owner_held: Vec::new(),
        },
    ));
    let Some(row) = row else { return };
    let settings = std::sync::Arc::clone(&s.split_settle);
    let lang = Lang::of(s.cfg.note_lang);
    let outcome = split_card::unanswered(why.reason(), lang);
    tokio::spawn(async move { show_row(&settings, &row, &outcome, lang).await });
}

/// One row rewrite at a time, so two settles do not read the same message and overwrite each other.
static ROW_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Rewrite one row of the card message from the message as Slack holds it now (`door._show_row`).
/// Every failure is one stderr line: the merge is done either way.
async fn show_row(settings: &SplitSettle, row: &RowRef, outcome: &CardOutcome, lang: Lang) {
    let Some(token) = settings.slack_token.as_deref() else {
        eprintln!(
            "[door] no SLACK_BOT_TOKEN — card row {} not settled",
            row.idx
        );
        return;
    };
    let _row = ROW_LOCK.lock().await;
    if let Err(why) = rewrite_row(settings, token, row, outcome, lang).await {
        eprintln!("[door] card row {} not settled — {why}", row.idx);
    }
}

async fn rewrite_row(
    settings: &SplitSettle,
    token: &str,
    row: &RowRef,
    outcome: &CardOutcome,
    lang: Lang,
) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(SLACK_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let api = settings.slack_api.trim_end_matches('/');
    let url = reqwest::Url::parse_with_params(
        &format!("{api}/conversations.history"),
        [
            ("channel", row.channel.as_str()),
            ("latest", row.card_ts.as_str()),
            ("inclusive", "true"),
            ("limit", "1"),
        ],
    )
    .map_err(|e| e.to_string())?;
    let history = slack_answer(client.get(url).bearer_auth(token)).await?;
    let messages = history
        .get("messages")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let blocks = split_card::row_after(messages, row, outcome, lang)?;
    slack_answer(
        client
            .post(format!("{api}/chat.update"))
            .bearer_auth(token)
            .json(&json!({"channel": row.channel, "ts": row.card_ts, "blocks": blocks})),
    )
    .await?;
    Ok(())
}

/// A Slack Web API answer that said `ok`.
async fn slack_answer(request: reqwest::RequestBuilder) -> Result<Value, String> {
    let answer: Value = request
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    if answer.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(answer)
    } else {
        Err(format!(
            "slack answered {}",
            answer
                .get("error")
                .map_or_else(|| "no ok".to_owned(), split_card::py_str)
        ))
    }
}
