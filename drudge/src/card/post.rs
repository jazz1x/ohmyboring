//! `python agents/slack/card.py` in its live mode (`card.main` → `build_graph`): the 08:00 card
//! posted to Slack. The same reads as the render-only half ([`super::morning`]), then the advice
//! the advice step stored, the resolve step, and `post_card` — the claim pairs of every note, the
//! fit, the post, and the card's own ledger: a `card_row` per row, `verdict_sample_shown`,
//! `card_fit`, `/handover`, a `card_proposal` per advice row shown and `card_confirmation`.
//!
//! The ledger is what the once-a-day guard reads, so its order is the contract: a card posted and
//! then refused (a dead `/handover`) is already "posted today" to the next runner, as in Python.
//! The only caller today is `tests/morning_post_parity.rs`; the runner (`card_runner.py`) moves
//! over in S9-5.

use super::cross_check::{Resolver, cross_check};
use super::door::Door;
use super::history::past_verdicts;
use super::morning::{NO_DOOR, floats, read_lanes};
use super::pytime::{KST_HOURS, Moment, from_iso};
use super::resolve::resolve;
use super::types::{Pairs, Proposal};
use super::verdicts::{
    SUPPRESS_WINDOW_HOURS, handover_paths, proposal_event_fields, sample_shown_fields,
};
use super::view::{Card, Fitted, fit_card};
use super::wire::engine_post;
use super::{Stop, config, pairs, pyd, stored, vault, write_failed};
use crate::events_cli::recent_events;
use crate::hook::events;
use crate::hook::pyfmt::{J, collapse, dumps, py_str, truthy};
use crate::hook::{Env, Outcome};
use crate::llm::ollama::OllamaChat;
use crate::slack::{self, Class, SlackError};
use crate::weekly::Clock;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

/// What a posted card leaves behind, and so what the once-a-day guard reads.
const LEDGER_EVENTS: [&str; 4] = [
    "card_proposal",
    "card_confirmation",
    "verdict_sample_shown",
    "card_fit",
];
/// How many of each ledger event the guard looks back over.
const LEDGER_LIMIT: u32 = 50;
const COMPONENT: &str = "slack-card";
const NO_HEAD: &str = "아침 카드";

fn said(text: &str) -> String {
    format!("[card] {text}\n")
}

fn ended(exit: i32, stderr: String) -> Outcome {
    Outcome {
        stderr,
        exit,
        ..Outcome::default()
    }
}

fn int(n: usize) -> J {
    J::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

/// What `build_graph()` raises (outside `main`'s `try`) is a traceback whatever its class.
fn uncaught(stop: Stop) -> Stop {
    match stop {
        Stop::Refused(why) => Stop::Crashed(why),
        crashed @ Stop::Crashed(_) => crashed,
    }
}

/// The failure of a Slack call as `main` meets it: no answer and an answer that cannot be read
/// are `OSError` and `ValueError`; the rest is nobody's to catch.
fn slack_stop(failed: SlackError) -> Stop {
    match failed.class {
        Class::Os | Class::Value => Stop::Refused(failed.text),
        Class::Other => Stop::Crashed(failed.text),
    }
}

/// `_parse_event_ts`: an event's `ts` as a moment (an offsetless one read as UTC), or none.
fn event_moment(raw: Option<&Value>) -> Option<DateTime<Utc>> {
    let raw = raw.filter(|v| truthy(v))?;
    match from_iso(&py_str(raw).replace('Z', "+00:00")).ok()? {
        Moment::Aware(at) => Some(at),
        Moment::Naive(at) => Some(at.and_utc()),
    }
}

/// `_posted_today_ts`: the ts of the card already posted today (KST), from the card's own events.
/// launchd and the hermes cron both fire the same tool during the handover; whichever goes second
/// stops here. The guard is outside `main`'s `try`: a spool that cannot be read is a traceback.
async fn posted_today(
    env: &Env,
    now: DateTime<Utc>,
    out: &mut Outcome,
) -> Result<Option<String>, Stop> {
    let today = (now + Duration::hours(KST_HOURS)).date_naive();
    let mut newest: Option<(DateTime<Utc>, String)> = None;
    for name in LEDGER_EVENTS {
        for event in recent_events(env, LEDGER_LIMIT, name, out)
            .await
            .map_err(Stop::Crashed)?
        {
            let Some(at) = event_moment(event.get("ts")) else {
                continue;
            };
            let Some(card_ts) = event.get("card_ts").filter(|v| truthy(v)) else {
                continue;
            };
            if (at + Duration::hours(KST_HOURS)).date_naive() != today {
                continue;
            }
            if newest.as_ref().is_none_or(|(seen, _)| at > *seen) {
                newest = Some((at, py_str(card_ts)));
            }
        }
    }
    Ok(newest.map(|(_, ts)| ts))
}

/// `value` as the `Py` pydantic would have been handed, for the error text of a field it refuses.
fn py_of(value: &Value) -> super::py::Py {
    use super::py::Py;
    match value {
        Value::Null => Py::None,
        Value::Bool(b) => Py::Bool(*b),
        Value::Number(n) => n
            .as_i64()
            .map_or_else(|| Py::Float(n.as_f64().unwrap_or_default()), Py::Int),
        Value::String(s) => Py::str(s),
        Value::Array(items) => Py::List(items.iter().map(py_of).collect()),
        Value::Object(map) => Py::Dict(map.iter().map(|(k, v)| (k.clone(), py_of(v))).collect()),
    }
}

/// `head = blocks[0].get("text") or {}`, then `head.get("text") or "아침 카드"`.
fn head_text(blocks: &[J]) -> String {
    let field = |j: Option<&J>, name: &str| -> Option<J> {
        match j {
            Some(J::Obj(fields)) => fields
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone()),
            _ => None,
        }
    };
    let head = field(blocks.first(), "text");
    match field(head.as_ref(), "text") {
        Some(J::Str(text)) if !text.is_empty() => text,
        _ => NO_HEAD.to_owned(),
    }
}

/// What one run holds while it posts.
struct Run<'a> {
    env: &'a Env,
    clock: Clock,
    door: &'a Door,
}

impl Run<'_> {
    /// `collabs.record(event, fields)`: one row in the card's own ledger.
    async fn record(
        &self,
        event: &str,
        fields: &[(&str, J)],
        out: &mut Outcome,
    ) -> Result<(), Stop> {
        events::append_ordered_at(
            self.env,
            COMPONENT,
            event,
            "ok",
            fields,
            out,
            self.clock.now(),
        )
        .await
        .map_err(|e| write_failed(&e))
    }

    /// `_live_handover`: `POST /handover` — what was handed to the session the card names.
    async fn handover(&self, session: &str, paths: &[String]) -> Result<(), Stop> {
        let body = J::obj([
            ("session_id", J::str(session)),
            ("observed_at", J::str(events::iso(self.clock.now()))),
            ("paths", J::Arr(paths.iter().map(J::str).collect())),
        ]);
        let url = format!("{}/handover", self.door.base());
        engine_post(self.door.wire(), &url, dumps(&body, true, false))
            .await
            .map(|_| ())
    }
}

/// Everything `post_card` needs from the nodes before it.
struct Posting<'a> {
    run: &'a Run<'a>,
    lang: &'a str,
    lanes: &'a super::morning::Lanes,
    confirmation: Option<&'a super::cross_check::Confirmation>,
    proposals: &'a [Proposal],
}

/// `post_card`: the pairs, the fit, the post, then the ledger in Python's order.
async fn post_card(posting: &Posting<'_>, out: &mut Outcome) -> Result<String, Stop> {
    let Posting {
        run,
        lang,
        lanes,
        confirmation,
        proposals,
    } = posting;
    let env = run.env;
    let notes: BTreeSet<&str> = proposals
        .iter()
        .map(|p| p.note.as_str())
        .chain(lanes.reviews.iter().map(|r| r.note.as_str()))
        .filter(|note| !note.is_empty())
        .collect();
    let mut looked_up: HashMap<String, Pairs> = HashMap::new();
    for note in notes {
        looked_up.insert(note.to_owned(), pairs::read(run.door, note, out).await?);
    }
    let note_links = config::note_links(env, out)?;
    let fitted = fit_card(&Card {
        proposals,
        confirmation: *confirmation,
        repairs: &lanes.execute.repairs,
        repairs_total_groups: lanes.execute.total_groups,
        merged_yesterday_rows: lanes.execute.merged_yesterday,
        reviews: &lanes.reviews,
        lang,
        note_links: &note_links,
        score: Some(lanes.score),
        samples: &lanes.samples,
        pairs: &looked_up,
    })?;

    let payload = [
        ("blocks".to_owned(), J::Arr(fitted.blocks.clone())),
        ("text".to_owned(), J::str(head_text(&fitted.blocks))),
    ];
    let ts = slack::post_ordered(env, &payload)
        .await
        .map_err(slack_stop)?;
    // `PostedCard(channel=…, ts=ts)`: an answer without a text ts is not a card
    let card_ts = match &ts {
        Value::String(text) => text.clone(),
        other => {
            let error = pyd::string(&["ts".to_owned()], &py_of(other), 0).err();
            return Err(Stop::Refused(pyd::render(
                "PostedCard",
                &error.into_iter().collect::<Vec<_>>(),
            )));
        }
    };
    leave_ledger(posting, &fitted, &card_ts, out).await?;
    Ok(card_ts)
}

/// What the posted card leaves behind, in Python's order; the handover sits between the fit and
/// the proposals, so a refused handover leaves the rows and the fit but no proposal.
async fn leave_ledger(
    posting: &Posting<'_>,
    fitted: &Fitted,
    card_ts: &str,
    out: &mut Outcome,
) -> Result<(), Stop> {
    let Posting {
        run,
        lang,
        lanes,
        confirmation,
        proposals,
    } = posting;
    let channel = run.env.get("SLACK_CARD_CHANNEL").unwrap_or_default();
    let n_repairs = lanes.execute.repairs.len();
    for row in &fitted.report.rows {
        run.record("card_row", &row.fields(card_ts), out).await?;
    }
    for sample in &fitted.samples {
        run.record(
            "verdict_sample_shown",
            &sample_shown_fields(sample, card_ts),
            out,
        )
        .await?;
    }
    let report = &fitted.report;
    let left_out = report.left_out;
    run.record(
        "card_fit",
        &[
            ("card_ts", J::str(card_ts)),
            ("chars", int(report.chars)),
            ("text_max", int(report.text_max)),
            ("left_out_advice", int(left_out.advice)),
            ("left_out_repairs", int(left_out.repairs)),
            ("left_out_reviews", int(left_out.reviews)),
            ("samples_asked", int(lanes.samples.len())),
            ("samples_shown", int(fitted.samples.len())),
        ],
        out,
    )
    .await?;

    let mut shown: Vec<usize> = report.advice_shown.clone();
    shown.sort_unstable();
    let shown_rows: Vec<&Proposal> = shown.iter().map(|&idx| &proposals[idx]).collect();
    run.handover(
        &format!("slack:{channel}:{card_ts}"),
        &handover_paths(&shown_rows),
    )
    .await?;
    for (&idx, proposal) in shown.iter().zip(&shown_rows) {
        let slot = i64::try_from(n_repairs + idx).unwrap_or(i64::MAX);
        run.record(
            "card_proposal",
            &proposal_event_fields(proposal, lang, card_ts, slot),
            out,
        )
        .await?;
    }
    if let Some(confirmation) = confirmation {
        let mut fields = vec![
            ("done", int(confirmation.done.len())),
            ("pending", int(confirmation.pending.len())),
            (
                "session",
                confirmation.session.as_deref().map_or(J::Null, J::str),
            ),
            ("card_ts", J::str(card_ts)),
        ];
        if !confirmation.unknown.is_empty() {
            fields.push(("unknown", int(confirmation.unknown.len())));
        }
        run.record("card_confirmation", &fields, out).await?;
    }
    Ok(())
}

/// The nodes in order, then the ts of the card posted.
async fn graph(
    env: &Env,
    clock: Clock,
    timeout: f64,
    answerable_hours: f64,
    out: &mut Outcome,
) -> Result<String, Stop> {
    // `build_graph()` runs before `main`'s `try`: the model client, then the language
    OllamaChat::from_host(env.get("OLLAMA_HOST").unwrap_or("")).map_err(Stop::Crashed)?;
    let lang = config::note_lang(env, out).map_err(uncaught)?;
    let door = Door::new(env, timeout).map_err(Stop::Crashed)?;
    let vault_dir = vault::vault_dir(env);
    let now = clock.now();
    let day: NaiveDate = (now + Duration::hours(KST_HOURS)).date_naive();

    let lanes = read_lanes(&door, &vault_dir, day, out).await?;
    let mut resolver = Resolver::new(&door);
    let checked = cross_check(&door, &mut resolver, &lanes.all).await?;
    let history = past_verdicts(&door, SUPPRESS_WINDOW_HOURS, answerable_hours).await?;
    let written = stored::read(&door, now).await?;
    if written.is_empty() {
        out.warn("[card] 오늘 미리 쓴 조언이 없다 — 조언 칸을 비운다");
    }
    let resolution = resolve(&mut resolver, written, &history, clock.now()).await?;
    let run = Run {
        env,
        clock,
        door: &door,
    };
    post_card(
        &Posting {
            run: &run,
            lang: &lang,
            lanes: &lanes,
            confirmation: checked.confirmation.as_ref(),
            proposals: &resolution.kept,
        },
        out,
    )
    .await
}

/// `card.main()` without `CARD_RENDER_ONLY`: 2 for a missing setting, 0 for a card posted (or one
/// already posted today), 1 for an `auth.test` that fails or what nothing catches, 3 for a card
/// refused (`ValueError`, `OSError`).
///
/// Two switches Python reads from the environment have no port here: `CARD_RENDER_ONLY` is the
/// `--render-only` flag, and `CARD_DRY_RUN` runs the model. A run that finds either set refuses
/// (exit 2) rather than post a card the caller asked not to.
pub async fn run(env: &Env, clock: Clock) -> Outcome {
    for (name, why) in [
        (
            "CARD_RENDER_ONLY",
            "is set — this run posts; draw with --render-only or unset it",
        ),
        (
            "CARD_DRY_RUN",
            "is set — the dry run (it calls the model) is not ported; unset it to post",
        ),
    ] {
        if env.nonempty(name).is_some() {
            return ended(2, said(&format!("{name} {why}")));
        }
    }
    let (answerable_hours, timeout) = match floats(env) {
        Ok(pair) => pair,
        Err(why) => return ended(1, said(&why)),
    };
    if env.nonempty("SLACK_BOT_TOKEN").is_none() {
        return ended(2, said("SLACK_BOT_TOKEN must be set (see .env.example)"));
    }
    if env.nonempty("SLACK_CARD_CHANNEL").is_none() {
        return ended(
            2,
            said(concat!(
                "SLACK_CARD_CHANNEL must be set — the channel id the morning card posts to ",
                "(see .env.example)"
            )),
        );
    }
    if env.nonempty("BORING_DOOR_URL").is_none() {
        return ended(2, said(NO_DOOR));
    }

    let mut out = Outcome::default();
    match posted_today(env, clock.now(), &mut out).await {
        Ok(Some(ts)) => {
            out.stdout = format!("[card] already posted today (ts={ts})\n");
            return out;
        }
        Ok(None) => {}
        Err(Stop::Refused(why) | Stop::Crashed(why)) => {
            out.stderr.push_str(&said(&why));
            out.exit = 1;
            return out;
        }
    }
    if let Err(failed) = slack::auth_test(env).await {
        out.stderr
            .push_str(&said(&format!("auth_test failed: {}", failed.text)));
        out.exit = 1;
        return out;
    }
    match graph(env, clock, timeout, answerable_hours, &mut out).await {
        Ok(ts) => out.stdout = format!("[card] posted ts={ts}\n"),
        Err(Stop::Refused(why)) => {
            out.stderr
                .push_str(&said(&format!("카드 거부: {}", collapse(&why))));
            out.exit = 3;
        }
        Err(Stop::Crashed(why)) => {
            out.stderr.push_str(&said(&why));
            out.exit = 1;
        }
    }
    out
}
