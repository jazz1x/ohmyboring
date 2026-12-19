//! 「맡길게요」의 판정 자리 (`agents/slack/card_delegate.py`): one press asks a model once whether
//! the session's claim holds, and the answer — or the fact that none came — is a value.
//!
//! The model seat. hermes's plugin asked `ctx.llm`, which with no plugin override is hermes's
//! *main* model (`agent/plugin_llm.py` → `async_call_llm(task=None)` → `_resolve_auto_route` →
//! `_read_main_model()` = `model.default` of hermes's config, provider `ollama` → the custom
//! OpenAI-compatible route at `model.base_url`), and passes no temperature and no max_tokens.
//! hermes's config holds `gemma4:12b` on an Ollama host, and drudge already calls Ollama
//! (`llm/ollama.rs`, default model `gemma4:12b`), so the seat is that: one user message, no
//! temperature, no context size, one call under `CARD_DELEGATE_TIMEOUT` (default 120 s). Model
//! and host come from drudge's own `CARD_MODEL` and `OLLAMA_HOST` — hermes's config is not read,
//! so the two can disagree, and drudge's keys win here. The wire differs (native `/api/chat`, not
//! `/v1`); the model does not. A call that cannot be made (unreachable, error, timeout) is a
//! value: one `verdict_reviewed` line naming the reason, no edge, the failure on the row with
//! its buttons kept.

use super::live::Live;
use super::parse::note_path;
use super::types::{
    COMMENT_WINDOW_HOURS, COMMENTS_IN_PROMPT, Delegated, OWNER, OwnerComment, Press,
};
use crate::card::press::types::Lane;
use crate::card::py::{Py, float_repr};
use crate::card::pyjson::loads;
use crate::hook::Env;
use crate::hook::pyfmt::{collapse, strip};
use crate::llm::ollama::{ChatRequest, Message, OllamaChat};
use regex::Regex;
use std::sync::LazyLock;

/// The note body that enters the prompt.
const NOTE_TEXT_PROMPT_MAX: usize = 2000;
/// The delegated 이유 한 줄's cap.
const DELEGATE_REASON_MAX: usize = 400;
/// The one line a judge's prompt carries when the owner pressed 「모르겠음」 on the row.
pub const UNCLEAR_SIGNAL: &str = "오너가 이 줄의 지난 글을 이해하지 못했다 — 더 쉽게 써라";
/// Why a press cannot be judged here.
pub const NO_SEAT: &str = "모델 호출 자리가 없다 (Ollama 주소를 못 쓴다)";
/// What `CARD_MODEL` falls back to: hermes's `model.default` today, and the repair judge's.
const DEFAULT_MODEL: &str = "gemma4:12b";

static FENCE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?is)```(?:json)?\s*(.+?)```").ok());

/// Where a delegate press gets its answer from.
pub struct Seat {
    /// The Ollama client, the model and the call's ceiling in seconds.
    ollama: Option<(OllamaChat, String, f64)>,
    /// Why there is no client (an unusable `OLLAMA_HOST`, a bad timeout).
    unusable: Option<String>,
    #[cfg(feature = "test-knobs")]
    reply: Option<Result<String, String>>,
    #[cfg(feature = "test-knobs")]
    prompt_out: Option<std::path::PathBuf>,
}

impl Seat {
    /// No model: the press fails visibly (see the module note).
    pub const fn missing() -> Self {
        Self {
            ollama: None,
            unusable: None,
            #[cfg(feature = "test-knobs")]
            reply: None,
            #[cfg(feature = "test-knobs")]
            prompt_out: None,
        }
    }

    /// The seat the plugin's `ctx.llm` is: drudge's Ollama, `CARD_MODEL` (default `gemma4:12b`),
    /// `OLLAMA_HOST`, `CARD_DELEGATE_TIMEOUT` (default 120).
    pub fn from_env(env: &Env) -> Self {
        let mut seat = Self::missing();
        // a number a call can wait on: finite, above 0, and no more than half an hour
        let built = crate::card::env_float(env, "CARD_DELEGATE_TIMEOUT", 120.0)
            .and_then(|secs| {
                if secs.is_finite() && secs > 0.0 && secs <= 1800.0 {
                    Ok(secs)
                } else {
                    Err(format!(
                        "ValueError: CARD_DELEGATE_TIMEOUT must be a number above 0 and at most 1800, not {secs}"
                    ))
                }
            })
            .and_then(|secs| {
                OllamaChat::from_host(env.get("OLLAMA_HOST").unwrap_or("")).map(|chat| (chat, secs))
            });
        match built {
            Ok((chat, secs)) => {
                let model = env
                    .nonempty("CARD_MODEL")
                    .unwrap_or(DEFAULT_MODEL)
                    .to_owned();
                seat.ollama = Some((chat, model, secs));
            }
            Err(why) => seat.unusable = Some(collapse(&why)),
        }
        seat
    }

    /// Test knobs on top of a real seat: a canned reply replaces the Ollama call.
    #[cfg(feature = "test-knobs")]
    #[must_use]
    pub fn with_canned(mut self, spec: &str, prompt_out: Option<std::path::PathBuf>) -> Self {
        let canned = Self::canned(spec, prompt_out);
        self.reply = canned.reply;
        self.prompt_out = canned.prompt_out;
        self
    }

    /// Test knobs: a canned reply (`reply:<text>`) or a dead call (`error:<text>`), and where to
    /// write the prompt it was asked.
    #[cfg(feature = "test-knobs")]
    pub fn canned(spec: &str, prompt_out: Option<std::path::PathBuf>) -> Self {
        let reply = match spec.split_once(':') {
            Some(("reply", text)) => Some(Ok(text.to_owned())),
            Some(("error", text)) => Some(Err(text.to_owned())),
            _ => None,
        };
        let mut seat = Self::missing();
        seat.reply = reply;
        seat.prompt_out = prompt_out;
        seat
    }

    /// The seat's one call. `Err` is what the press shows: no seat, or a call that died.
    pub async fn ask(&self, prompt: &str) -> Result<String, String> {
        #[cfg(feature = "test-knobs")]
        if let Some(reply) = &self.reply {
            if let Some(path) = &self.prompt_out {
                std::fs::write(path, prompt).map_err(|e| e.to_string())?;
            }
            return reply.clone().map_err(|e| format!("모델 호출 실패: {e}"));
        }
        let Some((chat, model, secs)) = &self.ollama else {
            return Err(self.unusable.clone().unwrap_or_else(|| NO_SEAT.to_owned()));
        };
        let messages = [Message {
            role: "user",
            content: prompt,
        }];
        let request = ChatRequest {
            model,
            messages: &messages,
            format: None,
            temperature: None,
            num_ctx: None,
            think: None,
        };
        let call = chat.chat(&request);
        match tokio::time::timeout(std::time::Duration::from_secs_f64(secs.max(0.0)), call).await {
            Ok(Ok(text)) => Ok(text),
            Ok(Err(e)) => Err(format!("모델 호출 실패: {e}")),
            Err(_) => Err(format!(
                "모델 호출 실패: timed out after {}s",
                float_repr(*secs)
            )),
        }
    }

    fn present(&self) -> bool {
        #[cfg(feature = "test-knobs")]
        if self.reply.is_some() {
            return true;
        }
        self.ollama.is_some()
    }

    fn absent_reason(&self) -> String {
        self.unusable.clone().unwrap_or_else(|| NO_SEAT.to_owned())
    }
}

fn vault_dir(env: &Env) -> String {
    env.nonempty("BORING_VAULT_DIR")
        .unwrap_or("/vault")
        .to_owned()
}

/// `read_note_text`: the note's own text from the vault; missing on disk is a value.
fn read_note_text(env: &Env, path: &str) -> Option<String> {
    let relative = path
        .strip_prefix("/vault/")
        .map_or_else(|| path.trim_start_matches('/'), |rest| rest);
    let full = format!("{}/{relative}", vault_dir(env).trim_end_matches('/'));
    let bytes = std::fs::read(full).ok()?;
    Some(
        String::from_utf8_lossy(&bytes)
            .replace("\r\n", "\n")
            .replace('\r', "\n"),
    )
}

/// `vault_note.split_frontmatter`: `(frontmatter, body)`, or none.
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
    let at = lines.iter().position(|l| strip(l) == "---")?;
    Some((lines[..at].join("\n"), lines[at + 1..].join("\n")))
}

fn attrs(entry: &Py) -> Option<&Py> {
    match entry.get("attributes") {
        Ok(Some(a @ Py::Dict(_))) => Some(a),
        _ => None,
    }
}

fn attr_str<'a>(attrs: &'a Py, key: &str) -> Option<&'a str> {
    match attrs.get(key) {
        Ok(Some(Py::Str(s))) => Some(s),
        _ => None,
    }
}

/// `owner_comments`: the owner's comments on one note of the review lane, newest first. A matching
/// row missing its id, time or text is an error: a dropped comment would be an owner's word
/// silently unread.
fn owner_comments(entries: &Py, lane: &str, note: &str) -> Result<Vec<OwnerComment>, String> {
    let Py::List(list) = entries else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in list {
        let Some(a) = matches!(entry, Py::Dict(_)).then(|| attrs(entry)).flatten() else {
            continue;
        };
        if attr_str(a, "judge") != Some(OWNER)
            || attr_str(a, "lane") != Some(lane)
            || attr_str(a, "note") != Some(note)
        {
            continue;
        }
        let id = match entry.get("id") {
            Ok(Some(Py::Int(i))) => Some(*i),
            _ => None,
        };
        let at = match entry.get("observed_at") {
            Ok(Some(Py::Str(s))) => Some(s.clone()),
            _ => None,
        };
        let text = attr_str(a, "text").filter(|t| !t.is_empty());
        let (Some(id_v), Some(at_v), Some(text_v)) = (id, at.as_ref(), text) else {
            // the owner's comment is theirs: say which parts are missing, never print the row
            let missing: Vec<&str> = [
                ("id", id.is_none()),
                ("observed_at", at.is_none()),
                ("text", text.is_none()),
            ]
            .iter()
            .filter_map(|(name, gone)| gone.then_some(*name))
            .collect();
            return Err(format!(
                "malformed card_comment row: missing {}",
                missing.join(", ")
            ));
        };
        out.push(OwnerComment {
            id: id_v,
            at: at_v.clone(),
            text: text_v.to_owned(),
        });
    }
    out.sort_by(|a, b| b.at.cmp(&a.at));
    Ok(out)
}

fn owner_unclear(entries: &Py, lane: &str, note: &str) -> bool {
    let Py::List(list) = entries else {
        return false;
    };
    list.iter().any(|entry| {
        matches!(entry, Py::Dict(_))
            && attrs(entry).is_some_and(|a| {
                attr_str(a, "judge") == Some(OWNER)
                    && attr_str(a, "lane") == Some(lane)
                    && attr_str(a, "note") == Some(note)
            })
    })
}

fn comment_prompt_lines(comments: &[OwnerComment], header: &str) -> Vec<String> {
    if comments.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![String::new(), header.to_owned()];
    for comment in comments {
        let mut parts = comment.text.split('\n');
        lines.push(format!("- {}", parts.next().unwrap_or_default()));
        lines.extend(parts.map(|line| format!("  {line}")));
    }
    lines
}

fn kind_claim(kind: &str) -> &'static str {
    if kind == "used" {
        "세션이 '이 노트를 작업에 썼다'고 주장했다"
    } else {
        "세션이 '이 노트가 틀렸다'고 주장했다"
    }
}

/// `build_judge_prompt`: one delegate press's whole question.
pub fn build_judge_prompt(
    path: &str,
    note_text: &str,
    kind: &str,
    evidence: &str,
    comments: &[OwnerComment],
    unclear: bool,
) -> String {
    let body_all = split_frontmatter(note_text).map_or_else(|| note_text.to_owned(), |(_, b)| b);
    let mut body = strip(&body_all).to_owned();
    if body.chars().count() > NOTE_TEXT_PROMPT_MAX {
        let head: String = body.chars().take(NOTE_TEXT_PROMPT_MAX - 1).collect();
        body = format!("{head}… (앞부분만)");
    }
    let evidence_line = if strip(evidence).is_empty() {
        "(채점이 남긴 문장 없음)".to_owned()
    } else {
        strip(evidence).to_owned()
    };
    let shown = &comments[..comments.len().min(COMMENTS_IN_PROMPT)];
    let owner_words: String = comment_prompt_lines(
        shown,
        "소유자가 이 노트에 직접 남긴 말(최근 순, 원문 — 판정에 반영해라):",
    )
    .iter()
    .fold(String::new(), |mut acc, line| {
        acc.push('\n');
        acc.push_str(line);
        acc
    });
    let signal = if unclear {
        format!("\n{UNCLEAR_SIGNAL}")
    } else {
        String::new()
    };
    format!(
        "검토할 주장: {claim}. 이 주장이 아래 근거 문장과 노트 본문에 맞는지 판정한다.\n\n\
         근거 문장(세션에서 실제로 나온 문장):\n{evidence_line}\n\n\
         노트 경로: {path}\n{body}{owner_words}{signal}\n\n\
         주장이 맞으면 아래 JSON 하나만 출력해라:\n\
         {{\"verdict\": \"right\", \"reason\": \"왜 맞는지 한 문장\"}}\n\n\
         주장이 틀리면:\n\
         {{\"verdict\": \"wrong\", \"reason\": \"왜 틀리는지 한 문장\"}}\n\n\
         규칙:\n\
         - 새로운 사실을 지어내지 마라. reason 은 노트 본문과 근거 문장에 근거해 써라.\n\
         - reason 은 한 문장, {DELEGATE_REASON_MAX}자 이내로 써라.\n\
         - verdict 는 \"right\" 아니면 \"wrong\" 만 써라.\n",
        claim = kind_claim(kind),
    )
}

/// `parse_judgment`: one completion in, the delegated value out — never an error. An answer that
/// is no JSON, no verdict word or no reason is the fact that the model could not judge.
pub fn parse_judgment(raw: &str, proposed_kind: &str, comment_ids: &[i64]) -> Delegated {
    let mut text = strip(raw).to_owned();
    if let Some(re) = FENCE.as_ref()
        && let Some(found) = re.captures(&text).and_then(|c| c.get(1))
    {
        text = strip(found.as_str()).to_owned();
    }
    let Ok(data) = loads(&text) else {
        return Delegated::Failed("모델 답이 JSON 이 아니다".to_owned());
    };
    if !matches!(data, Py::Dict(_)) {
        return Delegated::Failed("모델 답이 JSON 객체가 아니다".to_owned());
    }
    let verdict = data
        .get("verdict")
        .ok()
        .flatten()
        .cloned()
        .unwrap_or(Py::None);
    let right = verdict == Py::str("right");
    if !right && verdict != Py::str("wrong") {
        return Delegated::Failed(format!("모델 판정을 알아듣지 못했다: {}", verdict.repr()));
    }
    let reason = match data.get("reason").ok().flatten() {
        Some(r) if r.truthy() => collapse(&r.text()),
        _ => String::new(),
    };
    if reason.is_empty() {
        return Delegated::Failed("모델이 이유를 남기지 않았다".to_owned());
    }
    let reason = if reason.chars().count() > DELEGATE_REASON_MAX {
        let head: String = reason.chars().take(DELEGATE_REASON_MAX - 1).collect();
        format!("{head}…")
    } else {
        reason
    };
    let kind = if right {
        proposed_kind.to_owned()
    } else if proposed_kind == "used" {
        "contested".to_owned()
    } else {
        "used".to_owned()
    };
    Delegated::Judgment {
        kind,
        reason,
        comment_ids: comment_ids.to_vec(),
    }
}

/// `proposal_evidence`: the 근거 문장 the session-end scorer left on the `verdict_proposed` 사건
/// for one of this press's sessions, note and kind. `Some("")` is a row without a sentence;
/// `None` is no row at all.
async fn proposal_evidence(
    live: &Live<'_>,
    sessions: &[String],
    path: &str,
    kind: &str,
) -> Result<Option<String>, String> {
    let hours = crate::card::env_float(live.env, "CARD_PROPOSAL_WINDOW_HOURS", 48.0)?;
    let entries = live
        .events_or_empty("verdict_proposed", &float_repr(hours))
        .await;
    let Py::List(list) = entries else {
        return Ok(None);
    };
    let want_note = crate::hook::uptake::note_fields(path).map_err(|e| e.0)?.0;
    let mut rows: Vec<(String, String)> = Vec::new();
    for entry in &list {
        let Some(a) = matches!(entry, Py::Dict(_)).then(|| attrs(entry)).flatten() else {
            continue;
        };
        let observed = match entry.get("observed_at") {
            Ok(Some(Py::Str(s))) => s.clone(),
            _ => continue,
        };
        let row_note = match a.get("note") {
            Ok(Some(Py::Str(n))) => crate::hook::uptake::note_fields(n).map_err(|e| e.0)?.0,
            _ => continue,
        };
        if row_note != want_note || attr_str(a, "kind") != Some(kind) {
            continue;
        }
        if !attr_str(a, "session_id").is_some_and(|s| sessions.iter().any(|w| w == s)) {
            continue;
        }
        rows.push((
            observed,
            attr_str(a, "reason").unwrap_or_default().to_owned(),
        ));
    }
    if rows.is_empty() {
        return Ok(None);
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(Some(
        rows.into_iter()
            .map(|(_, r)| r)
            .find(|r| !r.is_empty())
            .unwrap_or_default(),
    ))
}

/// `_judge`: one delegate press's judgment — the model is asked here and only here, once.
/// Everything that keeps it from answering comes home as `Delegated::Failed`.
pub async fn judge(press: &Press, live: &Live<'_>, seat: &Seat) -> Delegated {
    let Lane::Review {
        session,
        sessions,
        note,
        kind,
        ..
    } = &press.lane
    else {
        return Delegated::Failed("not a review press".to_owned());
    };
    if !seat.present() {
        return Delegated::Failed(seat.absent_reason());
    }
    let path = note_path(note);
    let Some(text) = read_note_text(live.env, &path) else {
        return Delegated::Failed(format!("노트 {note} 본문을 못 읽었다"));
    };
    let all: Vec<String> = if sessions.is_empty() {
        vec![session.clone()]
    } else {
        sessions.clone()
    };
    let evidence = match proposal_evidence(live, &all, &path, kind).await {
        Ok(Some(e)) => e,
        Ok(None) => return Delegated::Failed(format!("제안 사건(근거 문장)을 못 찾았다: {note}")),
        Err(e) => return Delegated::Failed(e),
    };
    let window = COMMENT_WINDOW_HOURS.to_string();
    let comments = match live.fetch_events("card_comment", &window).await {
        Ok(entries) => match owner_comments(&entries, "review", &path) {
            Ok(mut all) => {
                all.truncate(COMMENTS_IN_PROMPT);
                all
            }
            Err(e) => {
                return Delegated::Failed(format!("오너 코멘트를 못 읽었다: {}", collapse(&e)));
            }
        },
        Err(e) => return Delegated::Failed(format!("오너 코멘트를 못 읽었다: {}", collapse(&e))),
    };
    let unclear = match live.fetch_events("card_unclear", &window).await {
        Ok(entries) => owner_unclear(&entries, "review", &path),
        Err(e) => {
            return Delegated::Failed(format!("오너 모르겠음 기록을 못 읽었다: {}", collapse(&e)));
        }
    };
    let prompt = build_judge_prompt(&path, &text, kind, &evidence, &comments, unclear);
    match seat.ask(&prompt).await {
        Ok(reply) => {
            let ids: Vec<i64> = comments.iter().map(|c| c.id).collect();
            parse_judgment(&reply, kind, &ids)
        }
        Err(why) => Delegated::Failed(collapse(&why)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_verdict_flips_the_proposed_kind_and_a_fenced_answer_still_parses() {
        let answer = "```json\n{\"verdict\": \"wrong\", \"reason\": \"틀림\"}\n```";
        assert_eq!(
            parse_judgment(answer, "used", &[7]),
            Delegated::Judgment {
                kind: "contested".to_owned(),
                reason: "틀림".to_owned(),
                comment_ids: vec![7]
            }
        );
    }

    #[test]
    fn an_answer_without_a_verdict_word_or_a_reason_is_the_fact_it_could_not_judge() {
        assert!(matches!(
            parse_judgment("not json", "used", &[]),
            Delegated::Failed(_)
        ));
        assert!(matches!(
            parse_judgment(r#"{"verdict": "maybe", "reason": "x"}"#, "used", &[]),
            Delegated::Failed(_)
        ));
        assert!(matches!(
            parse_judgment(r#"{"verdict": "right"}"#, "used", &[]),
            Delegated::Failed(_)
        ));
    }

    #[test]
    fn without_a_seat_the_press_has_a_reason_and_no_judgment() {
        assert!(!Seat::missing().present());
    }
}
