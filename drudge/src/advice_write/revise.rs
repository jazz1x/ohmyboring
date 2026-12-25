//! The one rewrite each stored proposal gets (`card_advice_write.revise`): the owner should
//! understand it on first read, and no inside talk gets through. The model rewrites; code decides
//! whether the rewrite may replace the original.

use super::Model;
use super::prompt::lang_instruction;
use crate::card::Stop;
use crate::card::py::Py;
use crate::card::pyjson::{JsonError, loads};
use crate::card::types::{MIN_ADVICE_CHARS, MIN_BOTTLENECK_CHARS, Proposal};
use crate::hook::pyfmt::collapse;
use crate::hook::uptake::py_regex;
use fancy_regex::Regex;
use std::collections::BTreeSet;
use std::sync::LazyLock;

/// One rewrite, plus one more if the checker still flags something.
pub const REWRITE_PASSES: usize = 2;
pub const REVISE_HEAD: &str = "아래 두 문장을 다시 쓴다.";

/// How a proposal's rewrite ended, as the event's `revise` field spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revise {
    Rewritten,
    KeptOriginal,
    LostFacts,
    Unusable,
}

impl Revise {
    pub fn tag(self) -> &'static str {
        match self {
            Self::Rewritten => "rewritten",
            Self::KeptOriginal => "kept_original",
            Self::LostFacts => "lost_facts",
            Self::Unusable => "unusable",
        }
    }
}

pub struct Revised {
    pub proposal: Proposal,
    pub revise: Revise,
}

// ASCII-only edges: a Korean particle glued to a name ("advise_stats를") must still match.
const L: &str = r"(?<![A-Za-z0-9_\-])";
const R: &str = r"(?![A-Za-z0-9_\-])";

fn name_patterns() -> Vec<String> {
    vec![
        format!(r"{L}wiki-\d{{3,}}"),
        r#"(?:^|[\s("'])(?:/[\w.\-]+){2,}"#.to_owned(),
        format!(r"{L}[\w\-]+(?:/[\w.\-]+)+\.[A-Za-z]{{1,5}}{R}"),
        format!(r"{L}[\w\-]+\.(?:py|rs|md|json|toml|sh|ts|yml|yaml){R}"),
        format!(r"(?<![0-9A-Za-z])(?=[0-9a-f]*\d)(?=[0-9a-f]*[a-f])[0-9a-f]{{7,40}}{R}"),
        format!(r"{L}[A-Za-z][A-Za-z0-9]*(?:_[A-Za-z0-9]+)+{R}"),
        format!(r"{L}[a-z][a-z0-9]*(?:-[a-z0-9]+)+{R}"),
        format!(r"{L}(?:[a-z]+[A-Z][A-Za-z0-9]*|[A-Z][a-z]+[A-Z][A-Za-z0-9]*){R}"),
        r"`[^`\n]+`".to_owned(),
    ]
}

static NAMES: LazyLock<Result<Vec<Regex>, fancy_regex::Error>> =
    LazyLock::new(|| name_patterns().iter().map(|p| py_regex(p, false)).collect());

/// `polish._FACT_PATTERNS` and `polish._LINT_CODE`.
static FACTS: LazyLock<Result<(Regex, Vec<Regex>), fancy_regex::Error>> = LazyLock::new(|| {
    let lint = py_regex(r"\b[A-Z]{1,4}\d{3,4}\b", false)?;
    let patterns = [
        r"wiki-\d{4,}",
        r"`[^`\n]+`",
        r"https?://[^\s)>\]]+",
        r"#\d+",
        r"\d[\d.,:%/-]*\d|\d{2,}",
    ];
    let compiled: Result<Vec<Regex>, _> = patterns.iter().map(|p| py_regex(p, false)).collect();
    Ok((lint, compiled?))
});

fn regex_crash(e: &fancy_regex::Error) -> Stop {
    Stop::Crashed(format!("regex: {e}"))
}

/// What in `text` is inside talk to a first-time reader: wiki numbers, file paths, commit hashes,
/// snake/kebab/camel identifiers, backtick spans. Deterministic — the model never judges its own
/// line.
pub fn internal_names(text: &str) -> Result<Vec<String>, Stop> {
    let patterns = NAMES.as_ref().map_err(regex_crash)?;
    let mut found: Vec<String> = Vec::new();
    for pattern in patterns {
        for m in pattern.find_iter(text) {
            let m = m.map_err(|e| regex_crash(&e))?;
            let token = m
                .as_str()
                .trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '(' | '"' | '\''));
            if !token.is_empty() && !found.iter().any(|f| f == token) {
                found.push(token.to_owned());
            }
        }
    }
    Ok(found)
}

/// `polish.facts`: the strings a rewrite must carry over verbatim.
pub fn facts(text: &str) -> Result<BTreeSet<String>, Stop> {
    let (lint, patterns) = FACTS.as_ref().map_err(regex_crash)?;
    let plain = lint.replace_all(text, "").into_owned();
    let mut out = BTreeSet::new();
    for pattern in patterns {
        for m in pattern.find_iter(plain.as_str()) {
            out.insert(m.map_err(|e| regex_crash(&e))?.as_str().to_owned());
        }
    }
    Ok(out)
}

/// `polish.facts` of the original with the inside talk taken out first: a wiki number, a path or a
/// hash is what the line removes on purpose, and the digits inside it go with it — that is the
/// rewrite doing its job, not losing a fact.
fn facts_to_keep(original: &str) -> Result<BTreeSet<String>, Stop> {
    let mut plain = original.to_owned();
    for token in internal_names(original)? {
        plain = plain.replace(&token, " ");
    }
    facts(&plain)
}

/// One goal, one line. After a flagged pass the same prompt carries what was left, and the notes'
/// own words the two sentences came from — the only place a name's meaning may come from.
pub fn build_prompt(
    bottleneck: &str,
    advice: &str,
    lang: &str,
    flagged: &[String],
    quotes: &[String],
    records: &[String],
) -> String {
    let mut lines = vec![
        REVISE_HEAD.to_owned(),
        "목표: 처음 읽는 사람이 한 번에 이해한다.".to_owned(),
        "선: 내부 이름·영어 식별자·wiki 번호·파일 경로·커밋 해시를 그대로 쓰지 않는다. \
         이름의 뜻은 아래 근거와 과거 기록에 적힌 만큼만 풀어 쓰고, 거기 없으면 지어내지 않는다 \
         (「부품」「구성 요소」 같은 뭉뚱그린 말로도 바꾸지 않는다). \
         오늘 할 것도 근거가 말하는 일 밖으로 나가지 않는다."
            .to_owned(),
        "대괄호([ ])는 남기지 않는다.".to_owned(),
    ];
    if !flagged.is_empty() {
        lines.push(format!(
            "앞서 고친 글에 이게 남았다: {}",
            flagged.join(", ")
        ));
    }
    lines.extend([
        String::new(),
        format!("병목: {bottleneck}"),
        format!("오늘 할 것: {advice}"),
    ]);
    lines.extend(quotes.iter().map(|quote| format!("근거: {quote}")));
    if !records.is_empty() {
        lines.push(String::new());
        lines.push("과거 기록:".to_owned());
        lines.extend(records.iter().cloned());
    }
    lines.extend([
        String::new(),
        r#"아래 JSON 하나만 출력하라: {"bottleneck": "...", "advice": "..."}"#.to_owned(),
        lang_instruction(lang).to_owned(),
    ]);
    lines.join("\n")
}

/// The two sentences out of one completion, or `None` when it is not that.
pub fn parse_revision(raw: &str) -> Result<Option<(String, String)>, Stop> {
    let data = match loads(raw) {
        Ok(data) => data,
        Err(JsonError::Decode { .. }) => return Ok(None),
        Err(JsonError::Unsupported(what)) => {
            return Err(Stop::Crashed(format!("unsupported: {what}")));
        }
    };
    let Py::Dict(_) = data else {
        return Ok(None);
    };
    let (Ok(Some(Py::Str(bottleneck))), Ok(Some(Py::Str(advice)))) =
        (data.get("bottleneck"), data.get("advice"))
    else {
        return Ok(None);
    };
    let (bottleneck, advice) = (collapse(bottleneck), collapse(advice));
    if bottleneck.chars().count() < MIN_BOTTLENECK_CHARS
        || advice.chars().count() < MIN_ADVICE_CHARS
    {
        return Ok(None);
    }
    Ok(Some((bottleneck, advice)))
}

/// Rewrite the proposal's two sentences once (twice when the checker still flags the first
/// rewrite). The original stays when a rewrite loses a number, cannot be parsed, or is still
/// flagged after the second pass — the model proposes, this function decides.
pub async fn revise(
    proposal: &Proposal,
    model: &Model<'_>,
    lang: &str,
    records: &[String],
) -> Result<Revised, Stop> {
    let original = format!("{}\n{}", proposal.bottleneck, proposal.advice);
    let quotes: Vec<String> = proposal
        .evidence
        .iter()
        .map(|e| collapse(&e.quote))
        .collect();
    let keep = facts_to_keep(&original)?;
    let mut bottleneck = proposal.bottleneck.clone();
    let mut advice = proposal.advice.clone();
    let mut flagged: Vec<String> = Vec::new();
    let kept = |revise| Revised {
        proposal: proposal.clone(),
        revise,
    };
    for _ in 0..REWRITE_PASSES {
        let raw = model
            .invoke(&build_prompt(
                &bottleneck,
                &advice,
                lang,
                &flagged,
                &quotes,
                records,
            ))
            .await?;
        let Some((b, a)) = parse_revision(&raw)? else {
            return Ok(kept(Revise::Unusable));
        };
        (bottleneck, advice) = (b, a);
        let carried = facts(&format!("{bottleneck}\n{advice}"))?;
        if keep.difference(&carried).next().is_some() {
            return Ok(kept(Revise::LostFacts));
        }
        flagged = internal_names(&format!("{bottleneck} {advice}"))?;
        if flagged.is_empty() {
            let mut rewritten = proposal.clone();
            rewritten.bottleneck = bottleneck;
            rewritten.advice = advice;
            return Ok(Revised {
                proposal: rewritten,
                revise: Revise::Rewritten,
            });
        }
    }
    Ok(kept(Revise::KeptOriginal))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> Vec<String> {
        internal_names(text).unwrap_or_default()
    }

    #[test]
    fn each_kind_of_inside_talk_is_found_and_plain_prose_is_not() {
        assert_eq!(names("wiki-0900 를 본다"), ["wiki-0900"]);
        assert_eq!(
            names("see /vault/wiki/a.md now"),
            ["/vault/wiki/a.md", "vault/wiki/a.md", "a.md"]
        );
        assert_eq!(names("개선은 advise_stats를 고친다"), ["advise_stats"]);
        assert_eq!(names("fix deadbeef1 today"), ["deadbeef1"]);
        assert_eq!(names("use `rg` here"), ["`rg`"]);
        assert_eq!(names("오늘은 배포 전에 점검표를 한 번 훑는다").len(), 0);
    }

    #[test]
    fn a_lint_code_is_no_fact_but_a_number_is() {
        let kept = facts("PLR0913 을 3개 줄인다 wiki-0900").unwrap_or_default();
        assert!(kept.contains("wiki-0900"));
        assert!(!kept.iter().any(|f| f.contains("PLR")));
        assert!(kept.is_empty() || !kept.contains("3"));
    }

    #[test]
    fn the_prompt_carries_each_quote_then_the_records_the_first_write_read() {
        let quotes = vec!["문 응답 지연이 반복된다".to_owned()];
        let records = vec!["본문 한 줄\n  - 문 — 지연: 느리다".to_owned()];
        let with = build_prompt("병목", "할 것", "ko", &[], &quotes, &records);
        let lines: Vec<&str> = with.lines().collect();
        let quote = lines
            .iter()
            .position(|l| *l == "근거: 문 응답 지연이 반복된다");
        let block = lines.iter().position(|l| *l == "과거 기록:");
        assert!(quote.is_some() && block.is_some() && quote < block);
        assert_eq!(lines[block.unwrap_or(0) + 1], "본문 한 줄");
        assert!(with.contains("적힌 만큼만 풀어 쓰고, 거기 없으면 지어내지 않는다"));
        let bare = build_prompt("병목", "할 것", "ko", &[], &quotes, &[]);
        assert!(bare.contains("근거: 문 응답 지연이 반복된다") && !bare.contains("과거 기록:"));
    }

    #[test]
    fn a_revision_needs_both_sentences_long_enough() {
        let ok = r#"{"bottleneck": "열 글자가 넘는 병목 문장이다", "advice": "열 글자가 넘는 할 일 문장이다"}"#;
        assert!(matches!(parse_revision(ok), Ok(Some(_))));
        assert!(matches!(
            parse_revision(r#"{"bottleneck": "짧다", "advice": "열 글자가 넘는 할 일 문장이다"}"#),
            Ok(None)
        ));
        assert!(matches!(parse_revision("[1]"), Ok(None)));
        assert!(matches!(parse_revision("not json"), Ok(None)));
    }
}
