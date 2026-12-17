//! The verifier's 47 forms of "a note that is only section titles", and the other samples it drew
//! from real replies. Both the judgement-level scenes (`pure_scenes`) and the few full-flow scenes
//! (`flow_scenes`) run them against the real Python.

const KO: [&str; 7] = [
    "배경 / 문제",
    "현재 상태",
    "목표 상태",
    "결정",
    "근거 / 검증",
    "결과",
    "남은 일",
];
const JA: [&str; 7] = [
    "背景 / 問題",
    "現状",
    "あるべき姿",
    "決定",
    "根拠 / 検証",
    "結果",
    "残件",
];
const EN: [&str; 7] = [
    "Background / Problem",
    "As-Is",
    "To-Be",
    "Decision",
    "Evidence",
    "Result",
    "Next",
];
/// The prompt's own description of each section, copied into a heading by some models.
const DESC: [&str; 7] = [
    "what was being solved and why it mattered",
    "the previous or current state before the change",
    "the intended target state after the change",
    "what was decided, with the reason",
    "commands, PRs, ids, counts",
    "what changed and what was verified",
    "unfinished work or next action",
];
const KO_NFD: [&str; 7] = [
    "\u{1107}\u{1162}\u{1100}\u{1167}\u{11bc}\u{20}\u{2f}\u{20}\u{1106}\u{116e}\u{11ab}\u{110c}\u{1166}",
    "\u{1112}\u{1167}\u{11ab}\u{110c}\u{1162}\u{20}\u{1109}\u{1161}\u{11bc}\u{1110}\u{1162}",
    "\u{1106}\u{1169}\u{11a8}\u{1111}\u{116d}\u{20}\u{1109}\u{1161}\u{11bc}\u{1110}\u{1162}",
    "\u{1100}\u{1167}\u{11af}\u{110c}\u{1165}\u{11bc}",
    "\u{1100}\u{1173}\u{11ab}\u{1100}\u{1165}\u{20}\u{2f}\u{20}\u{1100}\u{1165}\u{11b7}\u{110c}\u{1173}\u{11bc}",
    "\u{1100}\u{1167}\u{11af}\u{1100}\u{116a}",
    "\u{1102}\u{1161}\u{11b7}\u{110b}\u{1173}\u{11ab}\u{20}\u{110b}\u{1175}\u{11af}",
];

/// The 47 forms at one resolution level: the sections the level asks for, each titled as the model
/// might write it, joined as given.
pub fn forms(level: &str) -> Vec<(&'static str, String)> {
    let idx: Vec<usize> = match level {
        "compact" => vec![0, 5],
        "standard" => vec![0, 3, 5],
        _ => (0..7).collect(),
    };
    let mk = |titles: &[String], f: &dyn Fn(usize, &str) -> String, sep: &str| {
        idx.iter()
            .map(|&i| f(i, &titles[i]))
            .collect::<Vec<_>>()
            .join(sep)
    };
    let own = |t: &[&str; 7]| t.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let (ko, ja, en) = (own(&KO), own(&JA), own(&EN));
    let h = |_: usize, t: &str| format!("## {t}");
    let with =
        |pre: &'static str, post: &'static str| move |_: usize, t: &str| format!("{pre}{t}{post}");
    let slash = |to: &str| ko.iter().map(|t| t.replace(" / ", to)).collect::<Vec<_>>();
    let words = own(&[
        "문제점",
        "현재 상황",
        "목표",
        "결정사항",
        "근거",
        "결과 요약",
        "다음 할 일",
    ]);
    let plural = own(&[
        "Problems",
        "As-Is",
        "To-Be",
        "Decisions",
        "Evidence",
        "Results",
        "Next",
    ]);
    let spaced = own(&[
        "Background",
        "As Is",
        "To Be",
        "Decision",
        "Evidence",
        "Result",
        "Next Steps",
    ]);
    let lower: Vec<String> = en.iter().map(|t| t.to_lowercase()).collect();
    let upper: Vec<String> = en.iter().map(|t| t.to_uppercase()).collect();
    let nfd = own(&KO_NFD);
    vec![
        ("ko-bare-one-line", mk(&ko, &h, " ")),
        ("ko-colon", mk(&ko, &with("## ", ":"), " ")),
        ("ko-fullwidth-colon", mk(&ko, &with("## ", "："), " ")),
        ("ko-bold", mk(&ko, &with("## **", "**"), " ")),
        ("ko-paren", mk(&ko, &with("## ", " (요약)"), " ")),
        (
            "ko-number-dot",
            mk(&ko, &|i, t| format!("## {}. {t}", i + 1), " "),
        ),
        (
            "ko-number-paren",
            mk(&ko, &|i, t| format!("## {}) {t}", i + 1), " "),
        ),
        ("ko-dash", mk(&ko, &with("## ", " —"), " ")),
        ("ko-period", mk(&ko, &with("## ", "."), " ")),
        ("ko-bracket", mk(&ko, &with("## [", "]"), " ")),
        ("ko-none", mk(&ko, &with("## ", " 없음"), " ")),
        ("ko-hyphen", mk(&ko, &with("## ", " -"), " ")),
        ("ko-na", mk(&ko, &with("## ", " N/A"), " ")),
        ("ko-dots", mk(&ko, &with("## ", " ..."), " ")),
        ("ko-level-1", mk(&ko, &with("# ", ""), " ")),
        ("ko-level-3", mk(&ko, &with("### ", ""), " ")),
        ("ko-closing-marks", mk(&ko, &with("## ", " ##"), " ")),
        ("ko-emoji", mk(&ko, &with("## ✅ ", ""), " ")),
        ("ko-slash-tight", mk(&slash("/"), &h, " ")),
        ("ko-slash-fullwidth", mk(&slash("／"), &h, " ")),
        ("ko-middle-dot", mk(&slash("·"), &h, " ")),
        ("ko-variant-words", mk(&words, &h, " ")),
        ("en-bare", mk(&en, &h, " ")),
        ("en-lower", mk(&lower, &h, " ")),
        ("en-upper", mk(&upper, &h, " ")),
        ("en-plural", mk(&plural, &h, " ")),
        ("en-as-is-next-steps", mk(&spaced, &h, " ")),
        ("en-colon", mk(&en, &with("## ", ":"), " ")),
        ("ja-bare", mk(&ja, &h, " ")),
        ("ja-fullwidth-colon", mk(&ja, &with("## ", "："), " ")),
        ("ko-nfd", mk(&nfd, &h, " ")),
        (
            "prompt-description-copied",
            mk(&en, &|i, t| format!("## {t} — {}", DESC[i]), " "),
        ),
        ("fullwidth-hash", mk(&ko, &with("＃＃ ", ""), " ")),
        ("bold-only-one-line", mk(&ko, &with("**", "**"), " ")),
        ("multi-line-bare", mk(&ko, &h, "\n")),
        ("multi-line-colon", mk(&ko, &with("## ", ":"), "\n\n")),
        ("multi-line-bold", mk(&ko, &with("**", "**"), "\n")),
        (
            "multi-line-empty-bullet",
            mk(&ko, &|_, t| format!("## {t}\n-"), "\n"),
        ),
        (
            "multi-line-none-under",
            mk(&ko, &|_, t| format!("## {t}\n없음"), "\n"),
        ),
        (
            "multi-line-zero-width-under",
            mk(&ko, &|_, t| format!("## {t}\n\u{200b}"), "\n"),
        ),
        ("joined-by-literal-backslash-n", mk(&ko, &h, "\\n")),
        ("joined-by-cr", mk(&ko, &h, "\r")),
        ("joined-by-u2028", mk(&ko, &h, "\u{2028}")),
        ("joined-by-form-feed", mk(&ko, &h, "\u{c}")),
        ("tab-after-marks", mk(&ko, &with("##\t", ""), " ")),
        ("nbsp-after-marks", mk(&ko, &with("##\u{a0}", ""), " ")),
        ("titles-then-one-colon", format!("{}:", mk(&ko, &h, " "))),
    ]
}

/// What the verifier's other samples looked like: a sentence after the title, prose, a title with
/// one line under it.
pub const REAL: [(&str, &str); 6] = [
    (
        "real-lines-with-sentences",
        "## 배경 / 문제 CI 가 2m10s 걸려 실패\n## 현재 상태 재시도 없음\n## 목표 상태 초록\n## 결정 재시도 2번으로 정함\n## 근거 / 검증 PR #159 8 checks 통과\n## 결과 모두 통과\n## 남은 일 문서 고침",
    ),
    (
        "real-one-line-with-sentences",
        "## 배경 / 문제 CI 가 2m10s 걸려 실패 ## 현재 상태 재시도 없음 ## 목표 상태 초록 ## 결정 재시도 2번으로 정함 ## 근거 / 검증 PR #159 8 checks 통과 ## 결과 모두 통과 ## 남은 일 문서 고침",
    ),
    (
        "real-title-then-title-with-sentence",
        "## 결과\n## PR #159 병합, 8 checks 통과",
    ),
    ("real-short-prose-line", "PR #159 병합함. 8 checks 통과."),
    ("real-title-then-prose", "## 결과\nPR #159 병합함."),
    ("real-prose-then-empty-title", "PR #159 병합함.\n## 남은 일"),
];
