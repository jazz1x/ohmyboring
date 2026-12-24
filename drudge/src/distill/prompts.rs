//! The words sent to the model, byte for byte (`distill/prompts/`): the distillation prompt, the
//! repair prompt, the polish prompt, the language correction and the section skeleton the verifier
//! looks for. A model was tuned against these bytes; `tests/distill_parity.rs` compares each with the
//! Python output for every language and resolution.

use super::note::Note;
use super::resolution::{Report, normalize_resolution, resolution_prompt_contract, rule_of};
use crate::hook::pyfmt::dumps;
use crate::verdict_window::py_repr;

/// Appended to a prompt when the title of a Korean note came back with no Korean in it.
pub const LANGUAGE_CORRECTION: &str = "\n\n=== CORRECTION ===\nYour previous output was in English — that is WRONG. Re-emit the SAME JSON object but with title, body, and tags in Korean (한국어); concepts stay English (lowercase words joined by '-'), the graph drops a Korean concept. Keep code, IDs, and proper nouns verbatim.";

/// `localized_section_headers(lang)[section]`; a language with no table reads as English.
#[must_use]
pub fn section_header(lang: &str, section: &str) -> &'static str {
    let (ko, ja, en) = match section {
        "problem" => ("배경 / 문제", "背景 / 問題", "Background / Problem"),
        "as_is" => ("현재 상태", "現状", "As-Is"),
        "to_be" => ("목표 상태", "あるべき姿", "To-Be"),
        "timeline" => ("타임라인", "タイムライン", "Timeline"),
        "root_cause" => ("근본원인", "根本原因", "Root Cause"),
        "decision" => ("결정", "決定", "Decision"),
        "evidence" => ("근거 / 검증", "根拠 / 検証", "Evidence"),
        "result" => ("결과", "結果", "Result"),
        "regression" => ("회귀 / 재현", "回帰 / 再現", "Regression / Repro"),
        "next" => ("남은 일", "残件", "Next"),
        _ => ("", "", ""),
    };
    match lang {
        "ko" => ko,
        "ja" => ja,
        _ => en,
    }
}

fn section_description(section: &str) -> &'static str {
    match section {
        "problem" => "what was being solved and why it mattered",
        "as_is" => "the previous or current state before the change",
        "to_be" => "the intended target state after the change",
        "timeline" => "ordered events, commands, or attempts",
        "root_cause" => "the verified cause, or say evidence is absent",
        "decision" => "what was decided, with the reason",
        "evidence" => {
            "commands, PRs, ids, counts, timings, model names, and status evidence; quote symbol-heavy or code excerpts verbatim in a code block rather than mangling them"
        }
        "result" => "what changed and what was verified",
        "regression" => "repro, fixture, or guard that prevents recurrence",
        "next" => "unfinished work or next action; write '없음'/'none' if truly none",
        _ => "",
    }
}

/// `body_format_contract(lang, resolution)`: the markdown section skeleton the verifier matches.
#[must_use]
pub fn body_format_contract(lang: &str, resolution: &str) -> String {
    let level = normalize_resolution(Some(resolution), "standard");
    let mut lines = vec![
        "BODY FORMAT — the body is a markdown string with these exact section headings.".to_owned(),
        "Do not rename required headings; the readiness verifier searches for these signals."
            .to_owned(),
    ];
    for section in rule_of(&level).sections {
        lines.push(format!(
            "  ## {} — {}",
            section_header(lang, section),
            section_description(section)
        ));
    }
    lines.join("\n")
}

fn lang_instruction(lang: &str) -> &'static str {
    match lang {
        "ko" => concat!(
            "ALL fields except concepts MUST be in Korean (한국어), regardless of the transcript's language. ",
            "The TITLE especially must be a Korean sentence — even if the session is full of English ",
            "ticket IDs (e.g. [FEDEV-97]) or English error names, write the title in Korean and keep ",
            "only the proper nouns/IDs/code verbatim. e.g. title → '[FEDEV-97] 하이드레이션 에러 및 ",
            "Relay 동기화 해결'. Never copy an all-English title from the transcript."
        ),
        "ja" => concat!(
            "ALL fields except concepts MUST be in Japanese (日本語), regardless of the transcript's language. ",
            "The TITLE especially must be a Japanese sentence — even if the session is full of English ",
            "ticket IDs (e.g. [FEDEV-97]) or English error names, write the title in Japanese and keep ",
            "only the proper nouns/IDs/code verbatim. e.g. title → '[FEDEV-97] ハイドレーションエラーと ",
            "Relay同期の解決'. Never copy an all-English title from the transcript."
        ),
        "en" => concat!(
            "ALL fields MUST be in English, regardless of the transcript's language. ",
            "The TITLE especially must be an English sentence — even if the session is full of Korean ",
            "or Japanese text, write the title in English and keep only proper nouns/IDs/code verbatim. ",
            "e.g. title → '[FEDEV-97] Fixing hydration error and Relay sync'. Never copy a non-English ",
            "title from the transcript."
        ),
        _ => "Write in the same language as the transcript.",
    }
}

const DRAFT_SHAPE: &str = concat!(
    "Output ONLY a single JSON object, no text before or after it:\n",
    r#"{"title": "...", "body": "...", "tags": ["..."], "tools": ["..."], "concepts": ["..."], "#,
    r#""claims": [{"subject":"...","predicate":"...","value":"...","kind":"...","confidence":"..."}]}\n\n"#,
);

const DRAFT_BODY_RULES: &str = concat!(
    "CRITICAL — body content rules (format-breaking bugs happen when you ignore these):\n",
    "- The body MUST contain ONLY markdown prose. NEVER put tags, tools, concepts, claims, or any metadata inside the body.\n",
    "- All metadata MUST go in the JSON fields above, not in the body. A trailing 'tags:' or 'tools:' block in the body is a bug.\n",
    "- Use REAL line breaks inside the JSON string, never the two characters backslash-n.\n",
    "- In the Evidence section, if the transcript contains a table, code snippet, or symbol-heavy excerpt that is hard to summarize, preserve it verbatim inside a markdown code block instead of paraphrasing. Never truncate code mid-token; include the full line or mark it omitted.\n\n",
);

const DRAFT_WRITING_AND_RULES: &str = concat!(
    "WRITING (proven principles — apply, don't just summarize):\n",
    "- BLUF / 要約先出し: each section's first sentence is the conclusion; details follow.\n",
    "- Omit needless words: no filler/repetition, no '·'-joined noun piles, cut hedging.\n",
    "- Plain words, active voice; spell out an acronym on first use.\n\n",
    "Rules:\n",
    "- title: project + concrete action + scope/date. Must be distinguishable from previous notes. ",
    "e.g. 'omb: retrieval 필터 추가 (phase-2)', 'kb-rag-bot: MCP 인증 백엔드 구현 (2026-06-28)'. ",
    "Never use generic titles like '기능 개선', '작업 정리', '코드 수정'.\n",
    "- tags: up to 6, lowercase, no hashtags.\n",
    "- tools: concrete tools/commands used (e.g., git, bun, terraform). [] if none.\n",
    // C-CONCEPT-NAME1: the text after "concepts: recurring ideas/axes, " is `concept_name::RULE`.
    "- concepts: recurring ideas/axes, lowercase English words joined by '-' (e.g. code-parity, version-upgrade); \
singular, never plural; no incident, PR, cycle or date number in the name (not c-thread3, pr-617); \
no broad one-word name (not devops, blocked, automation) — name the specific idea; \
reuse an established concept name before coining a new one. [] if none.\n",
    "- claims: 3-5 durable facts/decisions/risks/next-steps as (subject, predicate, value, kind, confidence). [] only if none exist.\n",
    "  kind: one of fact, decision, assumption, risk, blocked, goal, next, term.\n",
    "  confidence: one of certain, likely, assumption, outdated.\n",
    "  Extract concrete decisions, status changes, version selections, open risks, and any explicit next action still pending.\n",
    "  Use kind='next' for concrete follow-up actions left undone at session end. Use kind='blocked' only when an active obstacle prevents progress.\n",
    "  Prefer project-scoped subjects.\n",
    "  Use kind='term' ONLY for (a) a word whose meaning the owner ([user]) fixed in this session, or\n",
    "  (b) a word only this team uses (an in-house nickname, product name or abbreviation) whose meaning\n",
    "  the session states. Never a term: general technical vocabulary, a preference, a to-do, a question,\n",
    "  a repository name or a version. A term claim has subject = the word itself (not the project),\n",
    "  predicate = \"meaning\", value = the meaning as a full sentence, quoting the owner's words when the\n",
    "  owner defined it. Most sessions have no term: zero is the normal answer. Term claims are extra:\n",
    "  they do not count toward the 3-5 above or the minimum claims.\n",
    "  The value must READ AS A STATEMENT that stands on its own months later, not as a tag:\n",
    "  it says what was chosen, what broke, or what is left to do, and enough of why that the\n",
    "  next reader does not have to open the note. A value under ~25 characters is almost\n",
    "  always a tag — write the sentence instead.\n",
    "  The predicate NAMES THE ASPECT the value is about — which knob, which flow, which file,\n",
    "  which decision. Ask: could this predicate sit on a completely different claim? If yes it\n",
    "  is a slot word, not a name. These are rejected for EVERY kind, not just the matching one:\n",
    "  status, state, result, outcome, info, detail, incident, decision, action, next-step,\n",
    "  상태, 결정, 결과. Write `path_resolution`, `retry-bound`, `auth-flow` instead.\n",
    "  Examples:\n",
    r#"  {"subject":"kb-rag-bot","predicate":"model-interface","value":"bedrock-converse, because the streaming API drops tool calls mid-turn","kind":"decision","confidence":"certain"}"#,
    "\n",
    r#"  {"subject":"qa-tests","predicate":"rtk-dependency","value":"removed — the store was only read in two dead components","kind":"fact","confidence":"certain"}"#,
    "\n",
    r#"  {"subject":"omb","predicate":"release-version","value":"0.1.3, the first build that ships the host CLI alongside the image","kind":"fact","confidence":"certain"}"#,
    "\n",
    r#"  {"subject":"kb-rag-bot","predicate":"auth-flow","value":"the oauth redirect is never verified, so any return URL is accepted","kind":"risk","confidence":"likely"}"#,
    "\n",
    r#"  {"subject":"omb","predicate":"register-endpoint","value":"add /next_actions so the card stops synthesising its own next steps","kind":"next","confidence":"certain"}"#,
    "\n",
    r#"  {"subject":"night-train","predicate":"meaning","value":"the in-house nickname for the 2 a.m. settlement batch, in the owner's words: \"night-train means the 2 a.m. run\"","kind":"term","confidence":"certain"}"#,
    "\n",
    "  Counter-examples, all rejected: value \"removed\", value \"completed\", value \"PASS\",\n",
    "  predicate \"incident\", predicate \"status\".\n",
    "  Before answering, check the transcript once for a sentence that says what a nickname, product name,\n",
    "  abbreviation or owner-coined word means. If there is one, you MUST add a kind='term' claim for that\n",
    "  word, in addition to the other claims about it. If there is none, add no term claim.\n",
    "- Pure chit-chat with no real work → output only: {\"skip\": true}\n\n",
    "=== SESSION TRANSCRIPT ===\n",
);

/// `build_prompt(text, origin, repo, note_lang, resolution)`.
#[must_use]
pub fn build_prompt(
    text: &str,
    origin: &str,
    repo: &str,
    note_lang: &str,
    resolution: &str,
) -> String {
    let level = normalize_resolution(Some(resolution), "standard");
    let repo_hint = if repo.is_empty() {
        String::new()
    } else {
        format!(" repo='{repo}'.")
    };
    let origin_hint = if origin.is_empty() {
        String::new()
    } else {
        format!(" origin='{origin}'.")
    };
    format!(
        "You are a distillation engine. Summarize the session transcript into ONE curated note as a \
         problem-solving narrative. {}{origin_hint}{repo_hint}\n\n\
         {DRAFT_SHAPE}{}\n\n\
         {DRAFT_BODY_RULES}{}\n\
         {DRAFT_WRITING_AND_RULES}{text}",
        lang_instruction(note_lang),
        body_format_contract(note_lang, &level),
        resolution_prompt_contract(Some(&level)),
    )
}

/// `build_repair_prompt(text, origin, repo, note, report, resolution)`: ask for one repaired JSON
/// note from evidence already in the transcript.
#[must_use]
pub fn build_repair_prompt(
    text: &str,
    origin: &str,
    repo: &str,
    note: &Note,
    report: &Report,
    resolution: &str,
    note_lang: &str,
) -> String {
    let or_none = |items: &[String]| {
        if items.is_empty() {
            "(none)".to_owned()
        } else {
            items.join(", ")
        }
    };
    format!(
        "Your previous distillation JSON failed the resolution verifier. \
         Re-emit ONE complete JSON object with the same schema. No prose outside JSON.\n\
         Origin={}. Repo={}. Resolution={}.\n\
         The previous JSON is a draft, not evidence. The transcript is the only evidence source.\n\
         Use ONLY evidence present in the transcript. Do not invent commands, numbers, PRs, \
         models, statuses, root causes, or next actions. If evidence is absent, say it is absent \
         as a claim or body sentence instead of fabricating it.\n\n\
         {}\n\
         {}\n\
         Missing verifier fields: {}\n\
         Evidence tokens seen: {}\n\
         Evidence tokens kept: {}\n\n\
         If Missing verifier fields includes evidence-tokens, copy the required number of exact tokens \
         from Evidence tokens seen into the Evidence section or fact claims. Prefer meaningful ids, \
         durations, counts, units, model names, and statuses over list numbering. Never add a token that \
         is absent from the transcript.\n\n\
         Previous JSON note:\n\
         {}\n\n=== SESSION TRANSCRIPT ===\n\
         {text}",
        py_repr(origin),
        py_repr(repo),
        py_repr(&report.resolution),
        resolution_prompt_contract(Some(resolution)),
        body_format_contract(note_lang, resolution),
        report.missing.join(", "),
        or_none(&report.evidence_tokens_seen),
        or_none(&report.evidence_tokens_kept),
        dumps(&note.json(), false, false),
    )
}

const POLISH_EXAMPLE: &str = "엔진을 부르는 코드(drudge_client)를 `agents/shared` 에서 새 패키지 `ohmyboring/adapters/engine.py` 로
옮겼다. 부르는 곳 18곳을 새 경로로 바꿨고, 동작은 옛 코드와 똑같음을 확인했다.

## 왜 옮겼나
- 구조 개편에서 「엔진과 이야기하는 코드는 adapters/ 에 둔다」로 정했다. 이 조각이 그 첫 번째다.

## 바뀐 것
- `agents/shared/drudge_client.py` → `ohmyboring/adapters/engine.py`
- 부르는 곳 14곳 + 부르는 방식이 바뀐 4곳

## 어떻게 확인했나
- 옛 코드와 새 코드의 엔진 요청 10가지가 바이트까지 같다
- 일부러 결함을 넣은 4가지를 시험이 모두 잡았다

## 남은 것
1. 새 engine.py 가 아직 옛 설정 모듈(omb_env)에 기댄다(:18)
2. 다음 조각 3b: 엔진이 실패하면 예외 대신 값으로 돌려준다
";

/// `build_polish_prompt(body, note_lang, retry_reason)`.
#[must_use]
pub fn build_polish_prompt(body: &str, note_lang: &str, retry_reason: Option<&str>) -> String {
    let language = match note_lang {
        "ko" => "Write in Korean, as the note already is.",
        "en" => "Write in English, as the note already is.",
        "ja" => "Write in Japanese, as the note already is.",
        _ => "Keep the note's own language.",
    };
    let retry = retry_reason.map_or_else(String::new, |reason| {
        format!(
            "\nYour previous rewrite was rejected by the checker: {reason}\nReturn the full body once more with exactly that problem fixed. Change nothing else.\n"
        )
    });
    format!(
        "You tidy one note from a personal knowledge base so its owner can read it at a glance.

Rewrite ONLY the body below as markdown. {language}

Shape (see the example):
- First, 2–3 plain lines, no heading: what happened, why, and whether it worked.
- Then sections under `## ` headings that fit this note (e.g. why · what changed · how it was
  checked · delivery · what is left). Each section is a `- ` list or a numbered list; when the
  body sets several items side by side (before/after, per-case results, counts), use a markdown
  table instead.
- Keep every line under 120 characters. Put paths, commands, ids and code in `backticks`.
- Explain insider shorthand in plain words (e.g. \"mutant killed\" → \"a deliberately planted defect
  was caught by a test\"). Linter rule codes such as PLR0913 or B008 may be left out.
- Keep code blocks as they are.

Must not:
- Drop or change any fact. Every number, date, time, id (wiki-NNNN, PR #NNN, commit hashes), path,
  `code` span and URL must appear in your rewrite exactly as written.
- Add anything that is not in the body.

Example of the shape (a different note):
{POLISH_EXAMPLE}
{retry}Return JSON: {{\"body\": \"<the rewritten body>\"}}

=== BODY ===
{body}
"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_draft_prompt_asks_for_terms_and_bounds_what_a_term_is() {
        let p = build_prompt("T", "personal", "repo", "ko", "evidence");
        for wanted in [
            "kind: one of fact, decision, assumption, risk, blocked, goal, next, term.",
            "Use kind='term' ONLY for",
            "Never a term: general technical vocabulary, a preference",
            "predicate = \"meaning\"",
            "do not count toward the 3-5",
            "you MUST add a kind='term' claim",
        ] {
            assert!(p.contains(wanted), "missing {wanted:?}");
        }
    }

    #[test]
    fn the_draft_prompt_names_the_language_and_ends_with_the_transcript() {
        let p = build_prompt("T", "personal", "repo", "ko", "evidence");
        assert!(p.contains("ALL fields except concepts MUST be in Korean"));
        // C-CONCEPT-NAME1: the concepts rule is the one the engine settles names by.
        assert!(p.contains(&format!(
            "- concepts: recurring ideas/axes, {}. [] if none.\n",
            crate::concept_name::RULE
        )));
        assert!(LANGUAGE_CORRECTION.contains("concepts stay English"));
        assert!(p.contains(" origin='personal'. repo='repo'."));
        assert!(p.ends_with("=== SESSION TRANSCRIPT ===\nT"));
        assert!(p.contains("## 근거 / 검증 — commands, PRs"));
    }

    #[test]
    fn the_json_skeleton_keeps_its_two_literal_backslash_n() {
        let p = build_prompt("T", "", "", "en", "compact");
        assert!(p.contains("\"confidence\":\"...\"}]}\\n\\n"));
    }
}
