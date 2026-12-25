//! `CARD_RENDER_ONLY=1 python agents/slack/card.py` (`card._run_render_only`): today's card drawn
//! from live reads — repairs, the review lane, the registers, the past approvals, the card's own
//! history, and today's already-posted proposals for the advice lane — printed as one JSON line
//! and nothing else: no Slack, no event, no `/search`, no model.
//!
//! The posting run ([`super::post`]) shares this run's reads, its two import-time floats and its
//! missing-door line.

use super::cross_check::{Resolver, cross_check};
use super::door::Door;
use super::history::past_verdicts;
use super::registers::ProjectRegisters;
use super::repairs::Lane;
use super::types::{Review, Score};
use super::verdicts::SUPPRESS_WINDOW_HOURS;
use super::view::{Card, card_chars, fit_card};
use super::{Stop, config, env_float, posted, registers, repairs, review, score, vault};
use crate::hook::pyfmt::{J, dumps};
use crate::hook::{Env, Outcome};
use crate::weekly::Clock;
use chrono::{Duration, NaiveDate};
use std::collections::HashMap;

/// The review lane's window — what the agent proposed over the last day.
const REVIEW_SINCE_HOURS: i64 = 24;
const DEFAULT_ANSWERABLE_HOURS: f64 = 23.0;
const DEFAULT_ENGINE_TIMEOUT: f64 = 30.0;
const DEFAULT_REPAIR_TIMEOUT: f64 = 600.0;
const KST_HOURS: i64 = 9;

/// `main`'s line for a card with no door; Python says it before anything else is read.
pub(super) const NO_DOOR: &str = concat!(
    "BORING_DOOR_URL must be set — the card cannot attach 판정 to notes without ",
    "the door's /claim-source, and cannot cross-check past approvals without /approved ",
    "(see .env.example)"
);

fn int(n: usize) -> J {
    J::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

/// The floats `import card` reads: the answerable window, then the two engine timeouts. Returns
/// the answerable window and the engine timeout; a text that is no number is the `ValueError`.
pub(super) fn floats(env: &Env) -> Result<(f64, f64), String> {
    let answerable = env_float(env, "CARD_ANSWERABLE_HOURS", DEFAULT_ANSWERABLE_HOURS)?;
    let engine = env_float(env, "CARD_ENGINE_TIMEOUT", DEFAULT_ENGINE_TIMEOUT)?;
    env_float(env, "CARD_REPAIR_TIMEOUT", DEFAULT_REPAIR_TIMEOUT)?;
    Ok((answerable, engine))
}

/// What the first nodes read, in the order Python reads it: the repair lane, the review lane with
/// its 채점 줄 and 확인용 표본, and every project's registers.
pub(super) struct Lanes {
    pub execute: Lane,
    pub reviews: Vec<Review>,
    pub score: Score,
    pub samples: Vec<Review>,
    pub all: ProjectRegisters,
}

pub(super) async fn read_lanes(
    door: &Door,
    vault_dir: &str,
    day: NaiveDate,
    out: &mut Outcome,
) -> Result<Lanes, Stop> {
    let execute = repairs::read(door).await?;
    let reviews = review::read_proposed(door, vault_dir, REVIEW_SINCE_HOURS, out).await?;
    let (score, samples) = score::read_score(door, vault_dir, &reviews, day, out).await?;
    let all = registers::read_all(door).await?;
    Ok(Lanes {
        execute,
        reviews,
        score,
        samples,
        all,
    })
}

/// The nodes in order, then the one JSON line.
async fn graph(
    env: &Env,
    clock: Clock,
    timeout: f64,
    answerable_hours: f64,
    out: &mut Outcome,
) -> Result<String, Stop> {
    let lang = config::note_lang(env, out)?;
    let door = Door::new(env, timeout).map_err(Stop::Crashed)?;
    let vault_dir = vault::vault_dir(env);
    let now = clock.now();
    let day = (now + Duration::hours(KST_HOURS)).date_naive();

    let Lanes {
        execute,
        reviews,
        score,
        samples,
        all,
    } = read_lanes(&door, &vault_dir, day, out).await?;
    let mut resolver = Resolver::new(&door);
    let checked = cross_check(&door, &mut resolver, &all).await?;
    // read, not used: a card that cannot read its own history is the wrong card to draw
    let _history = past_verdicts(&door, SUPPRESS_WINDOW_HOURS, answerable_hours).await?;
    let proposals = posted::read(&door, now).await?;
    let note_links = config::note_links(env, out)?;

    let fitted = fit_card(&Card {
        proposals: &proposals,
        confirmation: checked.confirmation.as_ref(),
        repairs: &execute.repairs,
        repairs_total_groups: execute.total_groups,
        merged_yesterday_rows: execute.merged_yesterday,
        reviews: &reviews,
        lang: &lang,
        note_links: &note_links,
        score: Some(score),
        samples: &samples,
        pairs: &HashMap::new(),
    })?;
    let report = &fitted.report;
    let fit = J::obj([
        ("card_ts", J::str("0")),
        ("chars", int(report.chars)),
        ("text_max", int(report.text_max)),
        ("left_out_advice", int(report.left_out.advice)),
        ("left_out_repairs", int(report.left_out.repairs)),
        ("left_out_reviews", int(report.left_out.reviews)),
        ("samples_asked", int(samples.len())),
        ("samples_shown", int(fitted.samples.len())),
    ]);
    let left_out: Vec<J> = report
        .rows
        .iter()
        .filter(|row| !row.shown)
        .map(|row| J::obj([("idx", J::Int(row.idx)), ("lane", J::str(row.lane))]))
        .collect();
    let line = J::obj([
        ("card_chars", int(card_chars(&fitted.blocks))),
        ("fit", fit),
        ("left_out_rows", J::Arr(left_out)),
        ("blocks", J::Arr(fitted.blocks)),
    ]);
    Ok(dumps(&line, false, false))
}

/// `card.main()` with `CARD_RENDER_ONLY` set: exit 2 without a door, and exit 1 for whatever
/// ends the run — render-only has no `except`, so what the posting run would refuse (exit 3) is
/// an uncaught traceback here.
pub async fn render_only(env: &Env, clock: Clock) -> Outcome {
    let said = |text: &str| format!("[card] {text}\n");
    let (answerable_hours, timeout) = match floats(env) {
        Ok(pair) => pair,
        Err(why) => {
            return Outcome {
                stderr: said(&why),
                exit: 1,
                ..Outcome::default()
            };
        }
    };
    if env.nonempty("BORING_DOOR_URL").is_none() {
        return Outcome {
            stderr: said(NO_DOOR),
            exit: 2,
            ..Outcome::default()
        };
    }
    let mut out = Outcome::default();
    match graph(env, clock, timeout, answerable_hours, &mut out).await {
        Ok(line) => {
            out.stdout = format!("{line}\n");
        }
        Err(Stop::Refused(why) | Stop::Crashed(why)) => {
            out.stderr.push_str(&said(&why));
            out.exit = 1;
        }
    }
    out
}
