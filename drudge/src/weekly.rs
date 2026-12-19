//! `drudge card weekly` — `agents/slack/weekly_card.py` and the graph behind it
//! (`src/ohmyboring/weekly/`): check_posted → read_week → render_trend | engine → render_engine →
//! payload → post → record, folded into an exit code and the lines to print.
//!
//! `tests/weekly_card_parity.rs` runs both against fake Slack, door and engine servers and
//! compares what they send, store and print. Only that test calls this today; the runner
//! (`card_runner.py`) moves over in S9-5.

pub mod render;
pub mod trend;

use crate::briefing::parse::{BriefDocument, parse_brief};
use crate::briefing::render::render_blocks_payload;
use crate::events_cli;
use crate::hook::events;
use crate::hook::pyfmt::{
    J, collapse, dumps, head_chars, py_str, py_type_name, strip, truthy, utf8_error_text,
};
use crate::hook::{Env, Outcome};
use chrono::{DateTime, Duration as Span, NaiveDateTime, Utc};
use render::{Board, EMPTY_MESSAGE, Intervention, render_weekly_blocks, render_weekly_mrkdwn};
use serde_json::{Map, Value, json};
use std::time::Duration;
use trend::{collect_week, label_trend, needs_intervention, scoreboard};

const TITLE: &str = "📅 주간 브리핑";
const WINDOW_DAYS: i64 = 7;
const WEEKLY_EVENT: &str = "weekly_card";
const ENGINE_TIMEOUT: Duration = Duration::from_secs(180);
const KST_HOURS: i64 = 9;

/// The run's whole-graph budget: room for a slow engine and no more, so a hung one becomes a
/// failure notice instead of a silent Monday.
pub const GENEROUS_TIMEOUT_S: u64 = 300;

/// Where "now" comes from. Production reads the system clock and nothing else; the pinned
/// variant exists only in builds with the `test-knobs` feature, which no shipped build enables.
#[derive(Debug, Clone, Copy)]
pub enum Clock {
    Real,
    #[cfg(feature = "test-knobs")]
    Pinned(DateTime<Utc>),
}

impl Clock {
    #[must_use]
    pub fn now(self) -> DateTime<Utc> {
        match self {
            Self::Real => Utc::now(),
            #[cfg(feature = "test-knobs")]
            Self::Pinned(at) => at,
        }
    }
}

/// The wall clock in Seoul (`datetime.now(KST)`), without a zone type: the card only ever reads
/// its date and its ISO week.
fn kst(at: DateTime<Utc>) -> NaiveDateTime {
    at.naive_utc() + Span::hours(KST_HOURS)
}

fn week_label(now: &NaiveDateTime) -> String {
    now.format("%G-W%V").to_string()
}

fn stamp(now: &NaiveDateTime) -> String {
    format!("{} · {}", week_label(now), now.format("%Y-%m-%d %a"))
}

fn header(now: &NaiveDateTime, body: &str) -> String {
    format!("*{TITLE}*\n`{}`\n\n{body}", stamp(now))
}

fn one_line(text: &str) -> String {
    collapse(text)
}

enum Ending {
    AlreadyPosted(String),
    NothingToSay,
    GenerationFailed(String),
    TimedOut,
    PostFailed(String),
    Posted {
        ts: Value,
        record_error: Option<String>,
    },
}

/// The graph's outcome as the exit code and the lines `weekly_card.py` prints; what the event
/// log said on the way (`diag`) comes first on stderr, as it was printed first.
fn report_of(ending: Ending, diag: Outcome) -> Outcome {
    let mut out = Outcome {
        stderr: diag.stderr,
        ..Outcome::default()
    };
    let say = |buf: &mut String, line: &str| {
        buf.push_str(line);
        buf.push('\n');
    };
    match ending {
        Ending::AlreadyPosted(ts) => {
            say(
                &mut out.stdout,
                &format!("[weekly] already posted this week (ts={ts})"),
            );
        }
        Ending::NothingToSay => say(
            &mut out.stdout,
            "[weekly] 올릴 브리핑 없음 — 이번 주는 새로 짚을 진행/막힘 항목이 회수되지 않았어요",
        ),
        Ending::GenerationFailed(reason) => {
            out.exit = 3;
            say(
                &mut out.stderr,
                &format!("[weekly] 주간 브리핑 생성 실패: {reason}"),
            );
        }
        Ending::TimedOut => {
            out.exit = 3;
            say(
                &mut out.stderr,
                &format!("[weekly] 주간 브리핑 생성 시간 초과 ({GENEROUS_TIMEOUT_S}초)"),
            );
        }
        Ending::PostFailed(reason) => {
            out.exit = 1;
            say(
                &mut out.stderr,
                &format!("[weekly] 슬랙 전송 실패: {reason}"),
            );
        }
        Ending::Posted { ts, record_error } => {
            say(
                &mut out.stdout,
                &format!("[weekly] posted ts={}", py_str(&ts)),
            );
            if let Some(line) = record_error {
                say(&mut out.stderr, &line);
            }
        }
    }
    out
}

// ─────────────────────────────── read_week ───────────────────────────────

/// `vault_note.split_frontmatter`: `---\nyaml\n---\nbody` into (frontmatter, body).
fn split_frontmatter(text: &str) -> Option<(String, String)> {
    if text.is_empty() {
        return None;
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let normalised = text.replace("\r\n", "\n");
    let (first, rest) = normalised.split_once('\n')?;
    if strip(first) != "---" {
        return None;
    }
    let lines: Vec<&str> = rest.split('\n').collect();
    let close = lines.iter().position(|l| strip(l) == "---")?;
    Some((lines[..close].join("\n"), lines[close + 1..].join("\n")))
}

/// The window's daily briefs, oldest first. A day with no readable file is absent; a file that
/// is not UTF-8 is the `UnicodeDecodeError` Python's `open().read()` raises, not an absence.
fn read_days(now: &NaiveDateTime, vault_dir: &str) -> Result<Vec<(String, BriefDocument)>, String> {
    let mut days = Vec::new();
    for back in (0..WINDOW_DAYS).rev() {
        let date = (*now - Span::days(back)).format("%Y-%m-%d").to_string();
        let path = format!("{vault_dir}/wiki/daily-brief-{date}.md");
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let text = std::str::from_utf8(&bytes)
            .map_err(|e| format!("UnicodeDecodeError: {}", utf8_error_text(&bytes, &e)))?;
        // Text mode reads `\r\n` and a lone `\r` as `\n`.
        let raw = text.replace("\r\n", "\n").replace('\r', "\n");
        let body = split_frontmatter(&raw).map_or(raw, |(_, body)| body);
        days.push((date, parse_brief(&body)));
    }
    Ok(days)
}

fn vault_dir(env: &Env) -> String {
    env.nonempty("BORING_VAULT_DIR").map_or_else(
        || {
            let home = env
                .nonempty("BORING_HOME")
                .map_or_else(|| env.under_home("oh-my-boring"), str::to_owned);
            format!("{home}/vault")
        },
        str::to_owned,
    )
}

// ─────────────────────────────── check_posted ───────────────────────────────

/// The ts of the card already posted this ISO week, from the `weekly_card` events this poster
/// records. `Err` is what Python raises on the way (a bad sink timeout, an unreadable spool).
async fn posted_ts(env: &Env, week: &str, diag: &mut Outcome) -> Result<Option<String>, String> {
    if events::sink_url(env).is_some() {
        events::sink_timeout(env)?;
    }
    let rows = events_cli::recent_events(env, 20, WEEKLY_EVENT, diag).await?;
    let mut newest = None;
    for row in &rows {
        let of_week = row
            .get("week")
            .filter(|v| truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if of_week == week
            && let Some(ts) = row.get("ts").filter(|v| truthy(v))
        {
            newest = Some(py_str(ts));
        }
    }
    Ok(newest)
}

// ─────────────────────────────── render ───────────────────────────────

fn print_payload(payload: &Value) -> String {
    dumps(&J::from_value(payload), false, true)
}

fn render_trend(
    now: &NaiveDateTime,
    days: &[(String, BriefDocument)],
    projects: &[trend::ProjectWeek],
) -> String {
    let span = days.len();
    let intervention: Vec<Intervention<'_>> = needs_intervention(projects)
        .into_iter()
        .map(|(w, label, count)| (w, label, count, span))
        .collect();
    let board: Vec<Board<'_>> = scoreboard(projects)
        .into_iter()
        .map(|w| (w, span))
        .collect();
    let trend = label_trend(days);
    let heading = format!("{} · 스냅샷 {span}/{WINDOW_DAYS}일", stamp(now));
    let blocks = render_weekly_blocks(TITLE, &heading, &intervention, &board, &trend);
    let text = render_weekly_mrkdwn(TITLE, &heading, &intervention, &board, &trend);
    print_payload(&json!({
        "text": text,
        "blocks": blocks,
        "unfurl_links": false,
        "unfurl_media": false,
    }))
}

fn render_engine(now: &NaiveDateTime, answer: &str) -> String {
    print_payload(&render_blocks_payload(
        TITLE,
        &stamp(now),
        answer,
        EMPTY_MESSAGE,
    ))
}

// ─────────────────────────────── engine ───────────────────────────────

enum Engine {
    /// A notice written as the briefing's stdout (a dead engine, an unparseable or empty reply).
    Stdout(String),
    Answer(String),
    /// What Python raises past the node's `except`s: the run fails.
    Crashed(String),
}

async fn engine(door_url: &str, now: &NaiveDateTime) -> Engine {
    let notice = |why: &str| {
        Engine::Stdout(header(
            now,
            &format!("⚠️ ohmyboring(RAG) 응답 없음 — 엔진 가동 확인 필요. ({why})"),
        ))
    };
    let client = match reqwest::Client::builder()
        .connect_timeout(ENGINE_TIMEOUT)
        .read_timeout(ENGINE_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(e) => return notice(&e.to_string()),
    };
    let sent = client
        .post(format!("{door_url}/weekly"))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await;
    let response = match sent {
        Ok(r) => r,
        Err(e) if e.is_timeout() => return notice("timed out"),
        Err(e) => return notice(&format!("<urlopen error {e}>")),
    };
    let status = response.status();
    if !status.is_success() {
        return notice(&format!(
            "HTTP Error {}: {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or_default()
        ));
    }
    let bytes = match response.bytes().await {
        Ok(b) => b,
        Err(e) if e.is_timeout() => return notice("timed out"),
        Err(e) => return notice(&e.to_string()),
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(t) => t,
        Err(e) => {
            return Engine::Crashed(format!(
                "UnicodeDecodeError: {}",
                utf8_error_text(&bytes, &e)
            ));
        }
    };
    let Ok(data) = serde_json::from_str::<Value>(text) else {
        return Engine::Stdout(header(now, "⚠️ 응답 파싱 실패 — ohmyboring 점검 필요."));
    };
    let Value::Object(reply) = &data else {
        return Engine::Crashed(format!(
            "AttributeError: '{}' object has no attribute 'get'",
            py_type_name(&data)
        ));
    };
    let answer = match reply.get("answer").filter(|v| truthy(v)) {
        None => String::new(),
        Some(Value::String(s)) => strip(s).to_owned(),
        Some(other) => {
            return Engine::Crashed(format!(
                "AttributeError: '{}' object has no attribute 'strip'",
                py_type_name(other)
            ));
        }
    };
    if answer.is_empty() {
        return Engine::Stdout(header(now, EMPTY_MESSAGE));
    }
    Engine::Answer(answer)
}

// ─────────────────────────────── payload ───────────────────────────────

enum Built {
    Payload(Map<String, Value>),
    NothingToSay,
    Failed(String),
}

/// The blocks-mode stdout as a postable payload. The briefing prints its empty message as plain
/// text even in blocks mode; any other non-JSON output is its own failure line.
fn build_payload(stdout: &str) -> Built {
    match serde_json::from_str::<Value>(stdout) {
        Err(_) if stdout.contains(EMPTY_MESSAGE) => Built::NothingToSay,
        Err(_) => Built::Failed(one_line(stdout)),
        Ok(Value::Object(map)) if map.get("blocks").is_some_and(Value::is_array) => {
            Built::Payload(map)
        }
        Ok(_) => Built::Failed(format!(
            "blocks 페이로드 아님: {}",
            head_chars(&one_line(stdout), 120)
        )),
    }
}

// ─────────────────────────────── the graph ───────────────────────────────

async fn run_graph(env: &Env, clock: Clock, now: &NaiveDateTime, diag: &mut Outcome) -> Ending {
    let week = week_label(now);
    match posted_ts(env, &week, diag).await {
        Err(reason) => return Ending::GenerationFailed(one_line(&reason)),
        Ok(Some(ts)) => return Ending::AlreadyPosted(ts),
        Ok(None) => {}
    }

    let days = match read_days(now, &vault_dir(env)) {
        Ok(days) => days,
        Err(reason) => return Ending::GenerationFailed(one_line(&reason)),
    };
    let projects = if days.len() >= 2 {
        collect_week(&days)
    } else {
        Vec::new()
    };

    let stdout = if projects.is_empty() {
        let door = env
            .nonempty("BORING_DOOR_URL")
            .unwrap_or("http://boring-door:7710");
        match engine(door, now).await {
            Engine::Crashed(reason) => return Ending::GenerationFailed(one_line(&reason)),
            Engine::Stdout(text) => text,
            Engine::Answer(answer) => render_engine(now, &answer),
        }
    } else {
        render_trend(now, &days, &projects)
    };

    let payload = match build_payload(&stdout) {
        Built::Payload(payload) => payload,
        Built::NothingToSay => return Ending::NothingToSay,
        Built::Failed(reason) => return Ending::GenerationFailed(reason),
    };
    let ts = match crate::slack::post_payload(env, &payload).await {
        Ok(ts) => ts,
        Err(failed) => return Ending::PostFailed(one_line(&failed.text)),
    };

    // The card is out; a ledger row that cannot be written does not undo it.
    let recorded = events::append_at(
        env,
        "slack-card",
        WEEKLY_EVENT,
        "ok",
        &[("week", Value::String(week)), ("ts", ts.clone())],
        diag,
        clock.now(),
    )
    .await;
    let record_error = recorded.err().map(|e| {
        format!(
            "[weekly] {WEEKLY_EVENT} event not recorded: {}",
            one_line(&e.to_string())
        )
    });
    Ending::Posted { ts, record_error }
}

/// Run the weekly through to Slack. `budget` is how long the whole run may take
/// ([`GENEROUS_TIMEOUT_S`] in production).
pub async fn deliver_week(env: &Env, clock: Clock, budget: Duration) -> Outcome {
    let now = kst(clock.now());
    let mut diag = Outcome::default();
    let finished = tokio::time::timeout(budget, run_graph(env, clock, &now, &mut diag)).await;
    report_of(finished.unwrap_or(Ending::TimedOut), diag)
}

/// `weekly_card.main()`: the two settings the card cannot post without, then the run.
pub async fn run(env: &Env, clock: Clock, budget: Duration) -> Outcome {
    let missing = |line: &str| Outcome {
        stderr: format!("{line}\n"),
        exit: 2,
        ..Outcome::default()
    };
    if env.nonempty("SLACK_BOT_TOKEN").is_none() {
        return missing("[weekly] SLACK_BOT_TOKEN must be set (see .env.example)");
    }
    if env.nonempty("SLACK_CARD_CHANNEL").is_none() {
        return missing(
            "[weekly] SLACK_CARD_CHANNEL must be set — the channel id the weekly card posts to (see .env.example)",
        );
    }
    deliver_week(env, clock, budget).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_week_label_is_the_iso_week_and_the_stamp_names_the_day() {
        let monday = NaiveDateTime::parse_from_str("2026-09-28 09:00:00", "%Y-%m-%d %H:%M:%S");
        let Ok(monday) = monday else { return };
        assert_eq!(stamp(&monday), "2026-W40 · 2026-09-28 Mon");
        assert_eq!(week_label(&(monday - Span::days(1))), "2026-W39");
    }

    #[test]
    fn frontmatter_splits_through_a_bom_and_crlf_and_loose_fences() {
        assert_eq!(
            split_frontmatter("\u{feff}--- \r\nid: x\r\n---\r\nbody\r\nmore"),
            Some(("id: x".to_owned(), "body\nmore".to_owned()))
        );
        assert_eq!(split_frontmatter("no fence"), None);
        assert_eq!(split_frontmatter("---\nnever closed"), None);
    }

    #[test]
    fn a_payload_needs_blocks_and_the_empty_message_is_nothing_to_say() {
        assert!(matches!(
            build_payload(r#"{"blocks": []}"#),
            Built::Payload(_)
        ));
        assert!(matches!(
            build_payload(&header(&NaiveDateTime::default(), EMPTY_MESSAGE)),
            Built::NothingToSay
        ));
        assert!(
            matches!(build_payload("[1]"), Built::Failed(r) if r.starts_with("blocks 페이로드 아님"))
        );
        assert!(matches!(build_payload("*x* notice"), Built::Failed(_)));
    }
}
