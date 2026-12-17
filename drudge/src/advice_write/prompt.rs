//! The question put to the model for one candidate, and the reading of its answer
//! (`card_advice.py`): `build_advice_prompt`, `parse_advised`, the sufficiency check and the
//! frontmatter scans that go with them.
//!
//! `parse_advised` never raises over a weak candidate: an answer that is not JSON, does not fit the
//! schema, or loses every quote to the check is a value that says why.

use crate::card::Stop;
use crate::card::py::{Exc, Py};
use crate::card::pyd::{self, FieldError, at};
use crate::card::pyjson::{JsonError, loads};
use crate::card::types::{Evidence, MIN_ADVICE_CHARS, MIN_BOTTLENECK_CHARS, MIN_QUOTE_CHARS};
use crate::hook::pyfmt::{collapse, rstrip, splitlines, strip};
use crate::verdict_window::py_repr;

/// The advice step's own answer language lines, `ADVICE_LANG_INSTRUCTION`.
pub fn lang_instruction(lang: &str) -> &'static str {
    match lang {
        "ko" => {
            "bottleneck 과 advice 는 반드시 한국어 문장으로 써라. \
             advice 는 소유자에게 권하는 말이므로 끝을 「~하십시오」 한 가지로 맺고, \
             봇이 약속하는 「~하겠습니다」나 「~해 주세요」「~할 것」으로 끝내지 마라. \
             bottleneck 은 지금의 상태를 적은 문장이므로 「~입니다」「~없습니다」처럼 문장으로 맺고 \
             「~됨」「~함」으로 끝내지 마라."
        }
        "ja" => "bottleneck と advice は必ず日本語の文で書け。",
        _ => "Write bottleneck and advice as English sentences.",
    }
}

/// `vault_note.split_frontmatter`: `(raw frontmatter, body)` of `---\nyaml\n---\nbody`, or `None`.
pub fn split_frontmatter(text: &str) -> Option<(String, String)> {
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
    let close = lines.iter().position(|line| strip(line) == "---")?;
    Some((lines[..close].join("\n"), lines[close + 1..].join("\n")))
}

/// `card_advice.note_title`: the frontmatter title, quotes stripped.
pub fn note_title(text: &str) -> Option<String> {
    let (front, _) = split_frontmatter(text)?;
    for line in splitlines(&front) {
        let (key, _, value) = partition(line, ':');
        if strip(key) != "title" {
            continue;
        }
        let value = strip(value);
        let chars: Vec<char> = value.chars().collect();
        let value = match (chars.first(), chars.last()) {
            (Some(a), Some(b)) if chars.len() >= 2 && a == b && matches!(a, '\'' | '"') => {
                strip(&chars[1..chars.len() - 1].iter().collect::<String>()).to_owned()
            }
            _ => value.to_owned(),
        };
        return (!value.is_empty()).then_some(value);
    }
    None
}

fn partition(s: &str, sep: char) -> (&str, &str, &str) {
    match s.split_once(sep) {
        Some((a, b)) => (a, ":", b),
        None => (s, "", ""),
    }
}

/// `card_advice.own_note_hit`: the refetched own note as a search hit, its body after the
/// frontmatter as the snippet and no claims — the text itself is the grounding.
pub fn own_note_hit(note: &str, text: &str) -> Py {
    let body = split_frontmatter(text).map_or_else(|| text.to_owned(), |(_, body)| body);
    Py::Dict(vec![
        ("source_path".to_owned(), Py::str(note)),
        ("snippet".to_owned(), Py::str(head(strip(&body), 600))),
        ("claims".to_owned(), Py::List(Vec::new())),
    ])
}

fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `check_sufficiency`'s three answers.
#[derive(Debug, PartialEq)]
pub enum Sufficiency {
    /// The hits already carry the candidate's own note.
    Sufficient,
    /// They came back without it; the note is read directly instead.
    MissingOwnNote(String),
    /// The note is itself unknown; the check abstains.
    Unknown(&'static str),
}

pub fn check_sufficiency(note: Option<&str>, hits: &[Py]) -> Result<Sufficiency, Exc> {
    let Some(note) = note else {
        return Ok(Sufficiency::Unknown(
            "subject unresolved — no own note to check",
        ));
    };
    for hit in hits {
        if hit
            .get("source_path")?
            .is_some_and(|p| p.as_str() == Some(note))
        {
            return Ok(Sufficiency::Sufficient);
        }
    }
    Ok(Sufficiency::MissingOwnNote(note.to_owned()))
}

/// `superseded_names(hit)`: the newer notes that replaced this hit, `/vault/wiki/wiki-0602.md` →
/// `wiki-0602`.
pub fn superseded_names(hit: &Py) -> Result<Vec<String>, Exc> {
    let Some(list) = hit.get_truthy("superseded_by")? else {
        return Ok(Vec::new());
    };
    list.iterate()?
        .iter()
        .map(|p| match p {
            Py::Str(s) => {
                let name = s.rsplit('/').next().unwrap_or(s);
                Ok(name.strip_suffix(".md").unwrap_or(name).to_owned())
            }
            other => Err(Exc::new(
                "AttributeError",
                format!("'{}' object has no attribute 'rsplit'", other.type_name()),
            )),
        })
        .collect()
}

fn superseded_line(hit: &Py) -> Result<String, Exc> {
    let names = superseded_names(hit)?;
    Ok(if names.is_empty() {
        String::new()
    } else {
        format!(
            "\n대체됨: 이 노트는 {} 로 대체됐다 — 옛 기록으로만 읽어라",
            names.join(", ")
        )
    })
}

/// `parse_decision_rows`: `(subject, row text)` per `* ` row of the door's `/decisions` answer.
pub fn parse_decision_rows(answer: &str) -> Vec<(String, String)> {
    splitlines(answer)
        .into_iter()
        .filter_map(|line| line.strip_prefix("* "))
        .map(|rest| {
            let text = strip(rest).to_owned();
            let subject = text.split(" — ").next().unwrap_or("").to_owned();
            (subject, text)
        })
        .collect()
}

fn decisions_section(lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let rows: Vec<String> = lines.iter().map(|l| format!("- {l}")).collect();
    format!("「과거 결정」\n{}\n\n", rows.join("\n"))
}

/// `_snippet_and_claims`: a hit's body (capped) and its claim lines.
fn snippet_and_claims(hit: &Py) -> Result<(String, String), Exc> {
    let snippet = hit
        .get_truthy("snippet")?
        .map_or_else(String::new, |s| head(&s.text(), 600));
    let mut claims = Vec::new();
    if let Some(list) = hit.get_truthy("claims")? {
        for claim in list.iterate()? {
            let field = |key: &str| -> Result<String, Exc> {
                Ok(claim.get(key)?.map_or_else(String::new, Py::text))
            };
            claims.push(format!(
                "  - {} — {}: {}",
                field("subject")?,
                field("predicate")?,
                field("value")?
            ));
        }
    }
    Ok((snippet, claims.join("\n")))
}

/// `hit_records`: what the first write read of each hit (the first three), body and claims without
/// the path line, for the rewrite to read a name's meaning from.
pub fn hit_records(hits: &[Py]) -> Result<Vec<String>, Exc> {
    hits.iter()
        .take(3)
        .map(|hit| {
            let (snippet, claims) = snippet_and_claims(hit)?;
            let marker = if superseded_names(hit)?.is_empty() {
                ""
            } else {
                concat!(
                    "대체됨: 이 기록은 새 기록으로 대체됐다 — 옛 기록으로만 읽어라",
                    "\n"
                )
            };
            Ok(strip(&format!("{marker}{snippet}\n{claims}")).to_owned())
        })
        .collect()
}

/// One hit as the prompt shows it.
fn hit_section(hit: &Py) -> Result<String, Exc> {
    let note = hit.get("source_path")?.map_or_else(String::new, Py::text);
    let (snippet, claims) = snippet_and_claims(hit)?;
    let section = format!(
        "노트 경로: {note}{}\n{snippet}\n{claims}",
        superseded_line(hit)?
    );
    Ok(rstrip(&section).to_owned())
}

/// `build_advice_prompt`: one candidate's whole task — a subject, its register, up to three past
/// hits to ground the advice in, and the project's newest decisions.
pub fn build_prompt(
    subject: &str,
    register: &str,
    hits: &[Py],
    lang: &str,
    decision_lines: &[String],
) -> Result<String, Stop> {
    let sections: Result<Vec<String>, Exc> = hits.iter().take(3).map(hit_section).collect();
    let sections = sections.map_err(Exc::crash)?;
    let hits_text = if sections.is_empty() {
        "(과거 기록 없음)".to_owned()
    } else {
        sections.join("\n\n")
    };
    Ok(format!(
        "오늘의 후보 주어: {} (레지스터: {register})\n\n\
         과거 기록(검색 결과):\n{hits_text}\n\n\
         {}\
         이 주어가 오늘 조언할 가치가 있으면 아래 JSON 하나만 출력해라:\n\
         {{\"result\": {{\"kind\": \"proposal\", \
         \"bottleneck\": \"병목 한 문장({MIN_BOTTLENECK_CHARS}자 이상)\", \
         \"advice\": \"오늘 할 것 한 문장({MIN_ADVICE_CHARS}자 이상)\", \
         \"evidence\": [{{\"note\": \"위 노트 경로 줄의 경로 문자열\", \
         \"quote\": \"그 노트 본문에서 글자 그대로 옮긴 인용({MIN_QUOTE_CHARS}자 이상)\"\
         }}]}}}}\n\n\
         조언할 가치가 없으면:\n\
         {{\"result\": {{\"kind\": \"not_worth\", \"reason\": \"한 문장 이유\"}}}}\n\n\
         규칙:\n\
         - 새로운 사실을 지어내지 마라. quote 는 위 과거 기록 본문에서 그대로 옮겨라 — \
         지어내면 그 근거는 버려진다.\n\
         - note 는 \"노트 경로: \" 뒤에 오는 문자열 그대로다. 대괄호나 다른 기호를 붙이지 마라. \
         예: 노트 경로: /vault/wiki/wiki-0900.md 이면 \"note\": \"/vault/wiki/wiki-0900.md\" 다.\n\
         - 근거가 하나도 검증되지 않을 것 같으면 처음부터 not_worth 를 골라라.\n\
         - 인용한 기록이 이미 끝난 일을 적은 것이거나, 지금은 풀렸을 수 있는 옛 지시(예: 잠깐 멈추라는 말)이면 \
         오늘 할 일로 올리지 말고 not_worth 를 골라라.\n\
         - {}\n",
        py_repr(subject),
        decisions_section(decision_lines),
        lang_instruction(lang),
    ))
}

/// What one candidate's answer comes to.
#[derive(Debug, PartialEq)]
pub enum Advised {
    Advice {
        bottleneck: String,
        advice: String,
        evidence: Vec<Evidence>,
    },
    /// The model's other branch: this candidate earns no advice today.
    NotWorth(String),
    /// Not JSON, not the schema, or no quote verified — and why.
    Ungrounded(String),
}

struct EvidenceInput {
    note: String,
    quote: String,
}

enum Branch {
    NotWorth(String),
    Proposal {
        bottleneck: String,
        advice: String,
        evidence: Vec<EvidenceInput>,
    },
}

const MODEL: &str = "AdvisedInput";

/// One required `str` field of `parent` with a minimum length, its refusal pushed to `errors`.
fn text_field(
    errors: &mut Vec<FieldError>,
    parent: &Py,
    loc: &[String],
    name: &str,
    min: usize,
) -> Option<String> {
    let place = at(loc, name);
    let Ok(Some(v)) = parent.get(name) else {
        errors.push(pyd::missing(&place, parent));
        return None;
    };
    match pyd::string(&place, v, min) {
        Ok(s) => Some(s),
        Err(e) => {
            errors.push(e);
            None
        }
    }
}

fn evidence_item(loc: &[String], item: &Py, errors: &mut Vec<FieldError>) -> Option<EvidenceInput> {
    let Py::Dict(_) = item else {
        errors.push(FieldError::new(
            loc,
            "model_type",
            "Input should be a valid dictionary or instance of EvidenceInput",
            item,
        ));
        return None;
    };
    let note = text_field(errors, item, loc, "note", 1);
    let quote = text_field(errors, item, loc, "quote", MIN_QUOTE_CHARS);
    Some(EvidenceInput {
        note: note?,
        quote: quote?,
    })
}

/// `AdvisedInput.model_validate(data).result`, with pydantic's refusals as `FieldError`s.
fn validate(data: &Py) -> Result<Branch, Vec<FieldError>> {
    let Py::Dict(_) = data else {
        return Err(vec![FieldError::new(
            &[],
            "model_type",
            "Input should be a valid dictionary or instance of AdvisedInput",
            data,
        )]);
    };
    let place = at(&[], "result");
    let Ok(Some(result)) = data.get("result") else {
        return Err(vec![pyd::missing(&place, data)]);
    };
    let Py::Dict(_) = result else {
        return Err(vec![FieldError::new(
            &place,
            "model_attributes_type",
            "Input should be a valid dictionary or object to extract fields from",
            result,
        )]);
    };
    let Ok(Some(tag)) = result.get("kind") else {
        return Err(vec![FieldError::new(
            &place,
            "union_tag_not_found",
            "Unable to extract tag using discriminator 'kind'",
            result,
        )]);
    };
    match tag.as_str() {
        Some("not_worth") => {
            let loc = at(&at(&place, "not_worth"), "reason");
            match result.get("reason") {
                Ok(Some(v)) => pyd::string(&loc, v, 1)
                    .map(Branch::NotWorth)
                    .map_err(|e| vec![e]),
                _ => Err(vec![pyd::missing(&loc, result)]),
            }
        }
        Some("proposal") => validate_proposal(&at(&place, "proposal"), result),
        _ => Err(vec![FieldError::new(
            &place,
            "union_tag_invalid",
            format!(
                "Input tag '{}' found using 'kind' does not match any of the expected tags: 'proposal', 'not_worth'",
                tag.text()
            ),
            result,
        )]),
    }
}

fn validate_proposal(branch: &[String], result: &Py) -> Result<Branch, Vec<FieldError>> {
    let mut errors = Vec::new();
    let bottleneck = text_field(
        &mut errors,
        result,
        branch,
        "bottleneck",
        MIN_BOTTLENECK_CHARS,
    );
    let advice = text_field(&mut errors, result, branch, "advice", MIN_ADVICE_CHARS);
    let loc = at(branch, "evidence");
    let mut evidence = Vec::new();
    match result.get("evidence") {
        Ok(Some(Py::List(items))) => {
            for (i, item) in items.iter().enumerate() {
                if let Some(e) = evidence_item(&at(&loc, i.to_string()), item, &mut errors) {
                    evidence.push(e);
                }
            }
            if items.is_empty() {
                errors.push(pyd::list_too_short(&loc, &Py::List(Vec::new()), 1, 0));
            }
        }
        Ok(Some(other)) => errors.push(FieldError::new(
            &loc,
            "list_type",
            "Input should be a valid list",
            other,
        )),
        _ => errors.push(pyd::missing(&loc, result)),
    }
    match (bottleneck, advice, errors.is_empty()) {
        (Some(bottleneck), Some(advice), true) => Ok(Branch::Proposal {
            bottleneck,
            advice,
            evidence,
        }),
        _ => Err(errors),
    }
}

/// `_find_quote_line`: the 1-based line where `quote` appears verbatim in `text`, whitespace runs
/// collapsed — the model retypes rather than copy-pastes, so a newline for a space is no fabrication.
fn find_quote_line(text: &str, quote: &str) -> Option<i64> {
    let target = collapse(quote);
    if target.is_empty() {
        return None;
    }
    splitlines(text)
        .iter()
        .position(|line| collapse(line).contains(&target))
        .and_then(|i| i64::try_from(i + 1).ok())
}

/// `parse_advised`: one candidate's answer in, a grounded value out. Evidence whose quote does not
/// verify against its own note's text is dropped; a proposal left with none is `Ungrounded`.
pub fn parse_advised(
    llm_json: &str,
    note_texts: &[(String, String)],
    superseded_by: &[(String, Vec<String>)],
) -> Result<Advised, Stop> {
    let data = match loads(llm_json) {
        Ok(data) => data,
        Err(JsonError::Decode { text, .. }) => {
            return Ok(Advised::Ungrounded(format!("not JSON: {text}")));
        }
        Err(JsonError::Unsupported(what)) => {
            return Err(Stop::Crashed(format!("unsupported: {what}")));
        }
    };
    let branch = match validate(&data) {
        Ok(branch) => branch,
        Err(errors) => {
            return Ok(Advised::Ungrounded(format!(
                "schema: {}",
                pyd::render(MODEL, &errors)
            )));
        }
    };
    let (bottleneck, advice, items) = match branch {
        Branch::NotWorth(reason) => return Ok(Advised::NotWorth(reason)),
        Branch::Proposal {
            bottleneck,
            advice,
            evidence,
        } => (bottleneck, advice, evidence),
    };
    let mut grounded = Vec::new();
    for item in items {
        let Some((_, text)) = note_texts.iter().find(|(n, _)| *n == item.note) else {
            continue;
        };
        let Some(line) = find_quote_line(text, &item.quote) else {
            continue;
        };
        let newer = superseded_by
            .iter()
            .rev()
            .find(|(n, _)| *n == item.note)
            .map_or_else(Vec::new, |(_, v)| v.clone());
        grounded.push(Evidence {
            note: item.note,
            quote: item.quote,
            line,
            superseded_by: newer,
        });
    }
    if grounded.is_empty() {
        return Ok(Advised::Ungrounded(
            "no evidence verified against note text".to_owned(),
        ));
    }
    Ok(Advised::Advice {
        bottleneck,
        advice,
        evidence: grounded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_splits_and_titles_read_like_vault_note() {
        let text = "---\ntitle: '[FEDEV-97] 제목'\nx: 1\n---\n본문 한 줄\n";
        assert_eq!(
            split_frontmatter(text),
            Some((
                "title: '[FEDEV-97] 제목'\nx: 1".to_owned(),
                "본문 한 줄\n".to_owned()
            ))
        );
        assert_eq!(note_title(text).as_deref(), Some("[FEDEV-97] 제목"));
        assert_eq!(split_frontmatter("no fence"), None);
    }

    #[test]
    fn a_quote_is_found_across_whitespace_differences() {
        assert_eq!(find_quote_line("a\nb  c   d\nz", "c d"), Some(2));
        assert_eq!(find_quote_line("a\nb", "   "), None);
    }
}
