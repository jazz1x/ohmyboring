//! One queued session, distilled into a remembered note: `distill/run.py` and the graph it runs
//! (`graph.py` and `nodes/`), plus the worker's `_attempt` that names how the try ended.
//!
//! The graph was branches only — no checkpoint, no reducer — so it is plain functions here. Nothing
//! in this module writes a done marker or deletes a queue file; whoever drains the queue does,
//! from [`DistillResult`].
//!
//! One thing differs from Python on purpose, pinned by scenes in `tests/distill_parity.rs`: a run
//! that called the model and ended with no row now writes one (the budget no longer leaks tokens).
//! Every judgement of a note body — single draft, repair, chunk — is Python's, weak cases included.

use super::budget;
use super::chunks::{self, coverage_line};
use super::door::{self, SessionRef};
use super::model::{Model, Settings};
use super::note::{Note, has_hangul, prepare_note};
use super::polish::{self, PolishResult};
use super::prompts::{LANGUAGE_CORRECTION, build_prompt, build_repair_prompt};
use super::resolution::{Report, evidence_tokens_unreachable};
use super::resolution_event::{self, Subject};
use super::settings;
use super::verify::verified;
use crate::hook::distill::resolution as distill_resolution;
use crate::hook::pyfmt::{py_type_name, truthy};
use crate::hook::{Crash, Env, Outcome};
use serde_json::Value;

/// The session a run distills.
#[derive(Debug, Clone, Copy)]
pub struct Session<'a> {
    pub text: &'a str,
    pub origin: &'a str,
    pub repo: &'a str,
    pub session_id: &'a str,
    pub since: Option<f64>,
    pub until: Option<f64>,
}

/// How `distill_and_remember` is asked to run.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Text longer than this is distilled chunk by chunk; `None` or 0 never chunks.
    pub chunk_chars: Option<i64>,
    /// Ask the daily budget before each chunk (`spend_gate`).
    pub daily_gate: bool,
}

/// How a try ended, for the one who drains the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistillResult {
    /// The note is remembered, or the session was skipped on purpose: mark it done.
    Ok,
    /// The try failed; `reason` is what the retry marker records.
    Failed(String),
    /// The day's budget stopped it; leave the queue item as it is.
    Deferred(String),
}

/// Why `distill_and_remember` did not return a plain yes or no.
#[derive(Debug)]
pub enum Stopped {
    /// `chunks.BudgetStopped`: the budget stopped it before any chunk made a note.
    Budget(String),
    /// An exception Python would have raised.
    Crash(Crash),
}

impl From<Crash> for Stopped {
    fn from(c: Crash) -> Self {
        Self::Crash(c)
    }
}

struct Run<'a> {
    env: &'a Env,
    out: &'a mut Outcome,
    session: Session<'a>,
    options: Options,
    model: Model,
    lang: String,
    max_chunks: usize,
    /// `SECTION_MIN_CONTENT_CHARS`, read before anything else as Python reads it at import.
    section_min: i64,
    /// A row that closes this session's run has been written.
    closed: bool,
    /// Why a run that stops with no verdict stopped; names the row [`resolution_event::log_unfinished`] writes.
    unfinished: &'static str,
}

fn attribute_error(value: &Value) -> Crash {
    Crash(format!(
        "AttributeError: '{}' object has no attribute 'get'",
        py_type_name(value)
    ))
}

fn expect_object(value: &Value) -> Result<&serde_json::Map<String, Value>, Crash> {
    value.as_object().ok_or_else(|| attribute_error(value))
}

fn type_error_for_search(value: &Value) -> Crash {
    Crash(format!(
        "TypeError: expected string or bytes-like object, got '{}'",
        py_type_name(value)
    ))
}

/// `bool(parsed.get("title", "")) and not re.search("[가-힣]", parsed["title"])`.
fn title_lacks_hangul(parsed: &Value) -> Result<bool, Crash> {
    let Some(title) = expect_object(parsed)?.get("title") else {
        return Ok(false);
    };
    if !truthy(title) {
        return Ok(false);
    }
    match title {
        Value::String(s) => Ok(!has_hangul(s)),
        other => Err(type_error_for_search(other)),
    }
}

/// `re.search("[가-힣]", retry.get("title", ""))`.
fn title_has_hangul(retry: &Value) -> Result<bool, Crash> {
    match expect_object(retry)?.get("title") {
        None => Ok(false),
        Some(Value::String(s)) => Ok(has_hangul(s)),
        Some(other) => Err(type_error_for_search(other)),
    }
}

impl Run<'_> {
    /// `settings.distill_resolution()`, which says so each time the setting is wrong.
    fn resolution(&mut self) -> String {
        distill_resolution(self.env, self.out)
    }

    fn say(&mut self, line: &str) {
        self.out.warn(&format!("[distill-session] {line}"));
    }

    /// `skip` node: the model chose to skip; end the run as done.
    async fn skip(&mut self, resolution: &str) -> Result<bool, Stopped> {
        self.say("LLM decided SKIP");
        let usage = self.model.usage();
        resolution_event::log_skip_event(
            self.env,
            self.out,
            Subject {
                session_id: self.session.session_id,
                origin: self.session.origin,
                repo: self.session.repo,
            },
            resolution,
            "llm_skip",
            Some(usage),
        )
        .await;
        self.closed = true;
        Ok(true)
    }

    /// `draft` node: the first call. Returns the prompt, the answer and whether the title came back
    /// without Korean when Korean was asked for.
    async fn draft(&mut self, text: &str) -> Result<(String, Option<Value>, bool), Crash> {
        let resolution = self.resolution();
        let prompt = build_prompt(
            text,
            self.session.origin,
            self.session.repo,
            &self.lang,
            &resolution,
        );
        let parsed = self.model.call_llm(&prompt, self.out).await?;
        // note_lang=ko but the title has no Korean: the model ignored the language instruction.
        let wants_retry = match &parsed {
            Some(p) if self.lang == "ko" => title_lacks_hangul(p)?,
            _ => false,
        };
        Ok((prompt, parsed, wants_retry))
    }

    /// `retry_language`: ask once more with the correction; keep the retry only if it is Korean.
    async fn retry_language(&mut self, prompt: &str, parsed: Value) -> Result<Value, Crash> {
        let retry = self
            .model
            .call_llm(&format!("{prompt}{LANGUAGE_CORRECTION}"), self.out)
            .await?;
        if let Some(retry) = retry
            && truthy(&retry)
            && title_has_hangul(&retry)?
        {
            self.say("language retry → Korean OK");
            return Ok(retry);
        }
        self.say("language retry failed — keeping original");
        Ok(parsed)
    }

    /// `draft` then, if asked, `retry_language`: the answer for one piece of text.
    async fn drafted(&mut self, text: &str) -> Result<Option<Value>, Crash> {
        let (prompt, parsed, wants_retry) = self.draft(text).await?;
        match parsed {
            Some(p) if wants_retry => Ok(Some(self.retry_language(&prompt, p).await?)),
            other => Ok(other),
        }
    }

    fn prepared(&mut self, parsed: &Value) -> Result<Option<Note>, Crash> {
        prepare_note(parsed, &self.lang, self.out)
    }

    async fn flow(&mut self) -> Result<bool, Stopped> {
        let resolution = self.resolution();
        if evidence_tokens_unreachable(self.session.text, Some(&resolution))? {
            // No evidence word: the gate cannot be met whatever the note says. No model call.
            let resolution = self.resolution();
            self.say("no evidence tokens in transcript; SKIP before model");
            resolution_event::log_skip_event(
                self.env,
                self.out,
                Subject {
                    session_id: self.session.session_id,
                    origin: self.session.origin,
                    repo: self.session.repo,
                },
                &resolution,
                "no_evidence_tokens",
                None,
            )
            .await;
            self.closed = true;
            return Ok(true);
        }
        let len = i64::try_from(self.session.text.chars().count()).unwrap_or(i64::MAX);
        match self.options.chunk_chars {
            Some(limit) if limit != 0 && len > limit => self.chunked(limit).await,
            _ => self.one_shot().await,
        }
    }

    async fn one_shot(&mut self) -> Result<bool, Stopped> {
        let (prompt, parsed, wants_retry) = self.draft(self.session.text).await?;
        let resolution = self.resolution();
        let Some(mut parsed) = parsed else {
            self.unfinished = "draft_unusable";
            return Ok(false);
        };
        if truthy(expect_object(&parsed)?.get("skip").unwrap_or(&Value::Null)) {
            return self.skip(&resolution).await;
        }
        if wants_retry {
            parsed = self.retry_language(&prompt, parsed).await?;
        }
        let Some(mut note) = self.prepared(&parsed)? else {
            self.unfinished = "note_unusable";
            return Ok(false);
        };
        let text = self.session.text;
        let (origin, repo) = (self.session.origin, self.session.repo);
        let mut report = verified(
            &mut note,
            text,
            &resolution,
            repo,
            &self.lang,
            self.section_min,
        )?;
        let mut verifier_status = "pass";
        if !report.ok {
            self.say(&format!(
                "resolution gate failed ({}): {}; claims={}; evidence={}/{}",
                report.resolution,
                report.missing.join(", "),
                report.claim_count,
                report.evidence_tokens_kept.len(),
                report.evidence_tokens_seen.len()
            ));
            let prompt =
                build_repair_prompt(text, origin, repo, &note, &report, &resolution, &self.lang);
            let repaired = self.model.call_llm(&prompt, self.out).await?;
            let repaired = match repaired {
                Some(r) if !truthy(expect_object(&r)?.get("skip").unwrap_or(&Value::Null)) => {
                    Some(r)
                }
                _ => None,
            };
            let repaired_note = match &repaired {
                Some(r) => self.prepared(r)?,
                None => None,
            };
            let Some(mut repaired_note) = repaired_note else {
                return self.give_up(&report).await;
            };
            let repaired_report = verified(
                &mut repaired_note,
                text,
                &resolution,
                repo,
                &self.lang,
                self.section_min,
            )?;
            if !repaired_report.ok {
                self.say(&format!(
                    "resolution repair failed ({}): {}; claims={}; evidence={}/{}",
                    repaired_report.resolution,
                    repaired_report.missing.join(", "),
                    repaired_report.claim_count,
                    repaired_report.evidence_tokens_kept.len(),
                    repaired_report.evidence_tokens_seen.len()
                ));
                self.log_verdict(&repaired_report, "failed", "not_called", None)
                    .await?;
                return Ok(false);
            }
            self.say("resolution repair passed");
            note = repaired_note;
            report = repaired_report;
            verifier_status = "repaired";
        }
        let polished = self.polish(&mut note).await?;
        self.remember(&note, &report, verifier_status, polished.as_ref())
            .await
    }

    /// `polish` and, when the first try lost a fact or missed the shape, `polish_retry` once with
    /// that reason in the prompt. The note's body is replaced by a polished one.
    async fn polish(&mut self, note: &mut Note) -> Result<Option<PolishResult>, Crash> {
        let first = polish::polish(&mut self.model, self.out, &note.body, &self.lang, None).await?;
        self.apply_polish(note, &first, "polish");
        let PolishResult::Kept(kept) = &first else {
            return Ok(Some(first));
        };
        if !kept.retryable() {
            return Ok(Some(first));
        }
        let reason = kept.reason.clone();
        let second = polish::polish(
            &mut self.model,
            self.out,
            &note.body,
            &self.lang,
            Some(&reason),
        )
        .await?;
        self.apply_polish(note, &second, "polish retry");
        Ok(Some(second))
    }

    fn apply_polish(&mut self, note: &mut Note, result: &PolishResult, label: &str) {
        match result {
            PolishResult::Polished(body) => {
                self.say(&format!("{label}: polished"));
                note.body.clone_from(body);
            }
            PolishResult::Kept(kept) => self.say(&format!("{label}: kept — {}", kept.reason)),
        }
    }

    /// `give_up`: the first verdict stands, nothing is remembered.
    async fn give_up(&mut self, report: &Report) -> Result<bool, Stopped> {
        self.log_verdict(report, "failed", "not_called", None)
            .await?;
        Ok(false)
    }

    async fn log_verdict(
        &mut self,
        report: &Report,
        verifier_status: &str,
        remember_status: &str,
        polish: Option<&PolishResult>,
    ) -> Result<(), Crash> {
        let usage = self.model.usage();
        resolution_event::log_resolution_event(
            self.env,
            self.out,
            Subject {
                session_id: self.session.session_id,
                origin: self.session.origin,
                repo: self.session.repo,
            },
            report,
            (verifier_status, remember_status),
            polish,
            usage,
        )
        .await?;
        self.closed = true;
        Ok(())
    }

    async fn remember(
        &mut self,
        note: &Note,
        report: &Report,
        verifier_status: &str,
        polish: Option<&PolishResult>,
    ) -> Result<bool, Stopped> {
        let session = SessionRef {
            session_id: self.session.session_id,
            since: self.session.since,
            until: self.session.until,
        };
        let remembered = door::call_remember(
            self.env,
            self.out,
            note,
            self.session.origin,
            self.session.repo,
            &session,
        )
        .await?;
        self.log_verdict(report, verifier_status, remembered.status, polish)
            .await?;
        Ok(remembered.ok)
    }

    /// A transcript over the limit: each chunk is drafted on its own and the notes are merged.
    /// There is no repair and no polish — both rewrite the whole note and could shrink what an
    /// earlier chunk said.
    async fn chunked(&mut self, limit: i64) -> Result<bool, Stopped> {
        let limit = usize::try_from(limit)
            .map_err(|_| Crash("ValueError: chunk limit must be positive".to_owned()))?;
        let text = self.session.text;
        let pieces = chunks::split(text, limit)?;
        let chosen = chunks::pick(pieces.len(), self.max_chunks);
        let mut parts: Vec<(usize, Note)> = Vec::new();
        let (mut skipped, mut unanswered, mut stopped) = (0_usize, Vec::<usize>::new(), None);
        for &index in &chosen {
            stopped = if self.options.daily_gate {
                budget::chunk_reason(self.env, self.model.usage(), self.out).await?
            } else {
                None
            };
            if stopped.is_some() {
                break;
            }
            let size = pieces[index].chars().count();
            self.say(&format!(
                "chunk {}/{} ({size} chars)",
                index + 1,
                pieces.len()
            ));
            let parsed = self.drafted(&pieces[index]).await?;
            let answered = match &parsed {
                Some(p) if truthy(p) => {
                    if truthy(expect_object(p)?.get("skip").unwrap_or(&Value::Null)) {
                        skipped += 1;
                        continue;
                    }
                    prepare_note(p, &self.lang, self.out)?
                }
                _ => None,
            };
            match answered {
                Some(note) => parts.push((index, note)),
                None => unanswered.push(index + 1),
            }
        }
        let resolution = self.resolution();
        if parts.is_empty() {
            if let Some(reason) = stopped {
                return Err(Stopped::Budget(reason));
            }
            if !unanswered.is_empty() {
                self.unfinished = "draft_unusable";
                return Ok(false);
            }
            return self.skip(&resolution).await;
        }
        let mut merged = chunks::merge(&parts, pieces.len())?;
        let answered = parts.len() + skipped;
        if answered < pieces.len() {
            let mut reasons = Vec::new();
            if pieces.len() > chosen.len() {
                reasons.push(format!("조각 수 상한 {}", self.max_chunks));
            }
            reasons.extend(stopped);
            if !unanswered.is_empty() {
                let list: Vec<String> = unanswered.iter().map(ToString::to_string).collect();
                reasons.push(format!("모델 답 없음(조각 {})", list.join(", ")));
            }
            let line = coverage_line(answered, pieces.len(), &reasons);
            merged.body = format!("{line}\n\n{}", merged.body);
        }
        let report = verified(
            &mut merged,
            text,
            &resolution,
            self.session.repo,
            &self.lang,
            self.section_min,
        )?;
        if report.ok {
            self.remember(&merged, &report, "pass", None).await
        } else {
            self.give_up(&report).await
        }
    }
}

/// `distill_and_remember`: distill the session's text through the model and write the note through
/// the door. `Ok(true)` = remembered, or skipped on purpose; `Ok(false)` = nothing came of it.
pub async fn distill_and_remember(
    env: &Env,
    session: Session<'_>,
    options: Options,
    out: &mut Outcome,
) -> Result<bool, Stopped> {
    let section_min = settings::section_min_content_chars(env)?;
    let max_chunks = settings::max_chunks(env)?;
    let lang = settings::note_lang(env, out);
    let mut run = Run {
        section_min,
        env,
        out,
        session,
        options,
        model: Model::new(Settings::from_env(env)),
        lang,
        max_chunks,
        closed: false,
        unfinished: "run_ended",
    };
    // A panic in the middle is an exception like any other: the tokens it spent still get their row.
    let result =
        match futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(run.flow())).await
        {
            Ok(result) => result,
            Err(panic) => {
                let said = panic
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_owned())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                Err(Stopped::Crash(Crash(format!("panic: {said}"))))
            }
        };
    // Tokens were spent and no row says so: write the one that does, whichever way the run ended.
    if !run.closed {
        let reason = match &result {
            Ok(_) => run.unfinished,
            Err(Stopped::Budget(_)) => "budget_stopped",
            Err(Stopped::Crash(_)) => "run_crashed",
        };
        let resolution = run.resolution();
        let usage = run.model.usage();
        resolution_event::log_unfinished(
            run.env,
            run.out,
            Subject {
                session_id: session.session_id,
                origin: session.origin,
                repo: session.repo,
            },
            &resolution,
            reason,
            usage,
        )
        .await;
    }
    result
}

/// `_attempt`: one try at a queued session, as the drain sees it — chunked by the configured
/// limit, the daily budget asked before each chunk.
pub async fn distill_session(env: &Env, session: Session<'_>, out: &mut Outcome) -> DistillResult {
    // the module-level read comes before every other one
    if let Err(c) = settings::section_min_content_chars(env) {
        return DistillResult::Failed(c.0);
    }
    let chunk_chars = match settings::chunk_chars(env) {
        Ok(n) => n,
        Err(c) => return DistillResult::Failed(c.0),
    };
    let options = Options {
        chunk_chars: Some(chunk_chars),
        daily_gate: true,
    };
    match distill_and_remember(env, session, options, out).await {
        Ok(true) => DistillResult::Ok,
        Ok(false) => DistillResult::Failed("queue distill failed".to_owned()),
        Err(Stopped::Budget(reason)) => DistillResult::Deferred(reason),
        Err(Stopped::Crash(c)) => DistillResult::Failed(c.0),
    }
}
