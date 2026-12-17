//! The one question put to the model, and the reading of its answer
//! (`card_repair_judge.build_prompt` · `parse`, with `card_press.comment_prompt_lines`).

use super::fold::OwnerComment;
use super::{COMMENTS_IN_PROMPT, Group, JUDGE_REASON_MAX, Stop, VERDICTS, text_of, variants_of};
use crate::hook::pyfmt::{collapse, head_chars, py_repr_value, py_type_name, strip, truthy};
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

/// What `card_press.UNCLEAR_SIGNAL` says when the owner could not read the group's last text.
const UNCLEAR_SIGNAL: &str = "오너가 이 줄의 지난 글을 이해하지 못했다 — 더 쉽게 써라";
const COMMENTS_HEADER: &str = "소유자가 이 묶음에 직접 남긴 말 (최근 순, 원문 — 판정에 반영해라):";

/// `field` of a dict as an f-string prints `.get(field)`: a missing one is `None`.
fn shown(map: &Map<String, Value>, field: &str) -> String {
    map.get(field).map_or_else(|| "None".to_owned(), text_of)
}

/// `sample[field]`: a missing key or a sample that is not a dict ends the run.
fn sample_field(sample: &Value, field: &str) -> Result<String, Stop> {
    match sample {
        Value::Object(map) => map.get(field).map(text_of).ok_or_else(|| {
            Stop::Crashed(format!(
                "KeyError: {}",
                crate::verdict_window::py_repr(field)
            ))
        }),
        Value::Array(_) => Err(Stop::Crashed(
            "TypeError: list indices must be integers or slices, not str".to_owned(),
        )),
        Value::String(_) => Err(Stop::Crashed(
            "TypeError: string indices must be integers, not 'str'".to_owned(),
        )),
        other => Err(Stop::Crashed(format!(
            "TypeError: '{}' object is not subscriptable",
            py_type_name(other)
        ))),
    }
}

pub(super) fn build_prompt(
    group: &Group,
    past_reviews: &[Map<String, Value>],
    samples: &[Value],
    comments: &[OwnerComment],
    unclear: bool,
) -> Result<String, Stop> {
    let variants = variants_of(group)?.join(", ");
    let mut lines: Vec<String> = [
        "기억 속 사실들의 주제 하나를 판정한다. 철자 목록은 공백·하이픈·밑줄만 다르다 — 철자가 같은지는 묻지 않는다.",
        "묻는 것: 이 주제가 한 가지를 가리키는 이름(저장소·제품·도구·티켓·사람·파일·이름 붙은 부품)인가,",
        "아니면 서로 무관한 여러 일에 붙는 흔한 이름(할 일 칸, 상태 칸, 일반 작업 이름)인가.",
        "아래 사실들이 한 대상의 성질을 말하면 한 가지를 가리키는 이름이다. 서로 다른 일들을 담는 칸이면 흔한 이름이다.",
        "주제가 일반 낱말로만 이뤄진 이름(예: code review, home screen, release note)이면, 사실들이 이름 붙은 제품·저장소 하나를",
        "설명할 때만 한 가지를 가리키는 이름이다. 시험·화면·대화 같은 일반 범주에 대한 사실이면 흔한 이름이다.",
        "티켓 번호·저장소 이름·약어가 든 주제는 한 가지를 가리키는 이름 쪽이다. 술어의 철자 차이는 판정과 상관없다.",
        "",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    lines.push(format!("주제: {}", shown(group, "subject")));
    lines.push(format!("철자 목록: {variants}"));
    lines.push(format!(
        "사실 수: {} · 노트 수: {}",
        shown(group, "rows"),
        shown(group, "notes")
    ));
    lines.push(String::new());
    lines.push("이 주제로 남은 사실(술어 · 개수 · 값 하나):".to_owned());
    for sample in samples {
        lines.push(format!(
            "- {} · {} · {}",
            sample_field(sample, "predicate")?,
            sample_field(sample, "rows")?,
            sample_field(sample, "value")?
        ));
    }
    if !past_reviews.is_empty() {
        lines.push(String::new());
        lines.push("소유자가 이 묶음에 남긴 기록 (보류·거절):".to_owned());
        for review in past_reviews {
            let choice = shown(review, "choice");
            let label = match choice.as_str() {
                "defer" => "보류",
                "drop" => "거절",
                other => other,
            };
            lines.push(format!(
                "- {label} (카드 {}, 줄 {})",
                shown(review, "card_ts"),
                shown(review, "idx")
            ));
        }
    }
    let read = &comments[..comments.len().min(COMMENTS_IN_PROMPT)];
    if !read.is_empty() {
        lines.push(String::new());
        lines.push(COMMENTS_HEADER.to_owned());
        for comment in read {
            let mut parts = comment.text.split('\n');
            lines.push(format!("- {}", parts.next().unwrap_or_default()));
            lines.extend(parts.map(|rest| format!("  {rest}")));
        }
    }
    if unclear {
        lines.push(String::new());
        lines.push(UNCLEAR_SIGNAL.to_owned());
    }
    lines.extend(
        [
            "",
            "판정 셋:",
            "- same_name: 한 가지를 가리키는 이름이다 — 철자를 하나로 합쳐도 된다.",
            "- generic: 여러 일에 붙는 흔한 이름이다 — 합치면 무관한 일들이 한 이름으로 묶인다.",
            "- unsure: 사실을 읽어도 둘 중 무엇인지 못 가른다.",
            "",
            "아래 JSON 하나만 출력하라:",
            r#"{"verdict": "generic", "reason": "왜 그렇게 판정하는지 한 문장"}"#,
            "",
            "규칙:",
            "- 새로운 사실을 지어내지 마라. reason 은 위 사실들에 근거해 써라.",
        ]
        .map(str::to_owned),
    );
    lines.push(format!(
        "- reason 은 한 문장, {JUDGE_REASON_MAX}자 이내로 써라."
    ));
    lines.push(
        "- reason 은 카드에서 소유자가 읽는다. 위 질문의 표현(「한 가지를 가리키는 이름」「흔한 이름」)이나 \
         same_name·generic·unsure 를 그대로 옮기지 말고, 사실에서 본 것을 일상 한국어 한 문장으로 써라. \
         노트 번호(wiki-…)는 쓰지 마라."
            .to_owned(),
    );
    lines.push(format!(
        "- verdict 는 \"{}\" 셋 중 하나만 써라.",
        VERDICTS.join(" · ")
    ));
    Ok(lines.join("\n"))
}

/// One model answer read: a judgment, or the recorded fact that there was none.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Parsed {
    Judged { verdict: String, reason: String },
    Failed(String),
}

#[allow(clippy::expect_used)] // a literal pattern, compiled once; a typo shows at the first test
static FENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)```(?:json)?[\s\x1c-\x1f]*(.+?)```").expect("the fence pattern compiles")
});

/// JSON that is not JSON, a verdict outside the three words and a missing reason are all
/// [`Parsed::Failed`]; nothing is guessed.
pub(super) fn parse(raw: &str) -> Parsed {
    let mut text = strip(raw);
    if let Some(inner) = FENCE.captures(text).and_then(|c| c.get(1)) {
        text = strip(inner.as_str());
    }
    let failed = |why: &str| Parsed::Failed(why.to_owned());
    let Ok(data) = serde_json::from_str::<Value>(text) else {
        return failed("모델 답이 JSON 이 아니다");
    };
    let Value::Object(data) = data else {
        return failed("모델 답이 JSON 객체가 아니다");
    };
    let verdict = match data.get("verdict") {
        Some(Value::String(v)) if VERDICTS.contains(&v.as_str()) => v.clone(),
        other => {
            return Parsed::Failed(format!(
                "모델 판정을 알아듣지 못했다: {}",
                py_repr_value(other.unwrap_or(&Value::Null))
            ));
        }
    };
    let reason = data
        .get("reason")
        .filter(|v| truthy(v))
        .map(text_of)
        .map(|r| collapse(&r))
        .unwrap_or_default();
    if reason.is_empty() {
        return failed("모델이 이유를 남기지 않았다");
    }
    let reason = if reason.chars().count() > JUDGE_REASON_MAX {
        format!("{}…", head_chars(&reason, JUDGE_REASON_MAX - 1))
    } else {
        reason
    };
    Parsed::Judged { verdict, reason }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn group() -> Group {
        json!({"subject": "next-step", "variants": ["next step", "next-step"], "rows": 268, "notes": 34})
            .as_object()
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn the_prompt_carries_the_group_the_facts_the_owners_words_and_the_vocabulary() {
        let past = [json!({"choice": "drop", "card_ts": "1.0", "idx": 2})
            .as_object()
            .cloned()
            .unwrap_or_default()];
        let facts = [json!({"predicate": "action", "rows": 198, "value": "playwright 설치 확인"})];
        let comments = [OwnerComment {
            id: 41,
            at: "t".to_owned(),
            text: "맞아요\n합쳐 주세요".to_owned(),
        }];
        let prompt = build_prompt(&group(), &past, &facts, &comments, true).unwrap_or_default();
        for want in [
            "주제: next-step",
            "철자 목록: next step, next-step",
            "사실 수: 268 · 노트 수: 34",
            "- action · 198 · playwright 설치 확인",
            "- 거절 (카드 1.0, 줄 2)",
            "- 맞아요\n  합쳐 주세요",
            UNCLEAR_SIGNAL,
            "- verdict 는 \"same_name · generic · unsure\" 셋 중 하나만 써라.",
        ] {
            assert!(prompt.contains(want), "{want}");
        }
        let plain = build_prompt(&group(), &[], &[], &[], false).unwrap_or_default();
        assert!(!plain.contains("소유자가 이 묶음에"));
        assert!(!plain.contains(UNCLEAR_SIGNAL));
    }

    #[test]
    fn only_the_newest_five_comments_ride_the_prompt() {
        let comments: Vec<OwnerComment> = (0..7)
            .map(|i| OwnerComment {
                id: i,
                at: "t".to_owned(),
                text: format!("말 {i}"),
            })
            .collect();
        let prompt = build_prompt(&group(), &[], &[], &comments, false).unwrap_or_default();
        assert_eq!(prompt.matches("\n- 말 ").count(), COMMENTS_IN_PROMPT);
    }

    #[test]
    fn garbage_answers_are_failures_and_a_long_reason_is_cut_at_400() {
        let failed = |raw: &str| match parse(raw) {
            Parsed::Failed(why) => why,
            Parsed::Judged { .. } => String::new(),
        };
        assert_eq!(failed("not json"), "모델 답이 JSON 이 아니다");
        assert_eq!(failed(""), "모델 답이 JSON 이 아니다");
        assert_eq!(failed(r#"["same_name"]"#), "모델 답이 JSON 객체가 아니다");
        assert_eq!(
            failed(r#"{"verdict": "dunno", "reason": "x"}"#),
            "모델 판정을 알아듣지 못했다: 'dunno'"
        );
        assert_eq!(
            failed(r#"{"verdict": "same_name"}"#),
            "모델이 이유를 남기지 않았다"
        );
        let long = json!({"verdict": "same_name", "reason": "가".repeat(500)}).to_string();
        let Parsed::Judged { reason, .. } = parse(&long) else {
            return;
        };
        assert_eq!(reason.chars().count(), JUDGE_REASON_MAX);
        assert!(reason.ends_with('…'));
    }

    #[test]
    fn a_fenced_answer_is_unwrapped_and_the_reason_is_folded_to_one_line() {
        let raw =
            "```json\n{\"verdict\": \"unsure\", \"reason\": \"어느  쪽인지\\n모르겠다\"}\n```";
        assert_eq!(
            parse(raw),
            Parsed::Judged {
                verdict: "unsure".to_owned(),
                reason: "어느 쪽인지 모르겠다".to_owned()
            }
        );
    }
}
