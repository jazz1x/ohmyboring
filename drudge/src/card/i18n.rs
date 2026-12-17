//! The morning card's display strings (`src/ohmyboring/i18n/{en,ko,ja}.py`), the ones the card's
//! drawing reads. Every language has every one: a missing text is a compile error, not an empty
//! line on the owner's card.
//!
//! The press, modal and progress strings the hermes plugin reads stay in Python (S10-2).
//! `tests/morning_render_parity.rs` draws every lane in every language against the Python card.

/// One language's strings. A field is the key it carries in the Python table.
pub struct Strings {
    pub card_title: &'static str,
    pub button_do: &'static str,
    pub button_defer: &'static str,
    pub button_drop: &'static str,
    pub button_unclear: &'static str,
    pub value_unread: &'static str,
    pub carousel_review_do: &'static str,
    pub carousel_review_drop: &'static str,
    pub carousel_advice_do: &'static str,
    pub carousel_advice_drop: &'static str,
    pub value_new_head: &'static str,
    pub value_prior_head: &'static str,
    pub value_new_ref: &'static str,
    pub value_prior_ref: &'static str,
    pub confirmation_line: &'static str,
    pub confirmation_unknown: &'static str,
    pub overflow_line: &'static str,
    pub more_button: &'static str,
    pub todo_header: &'static str,
    pub advice_header: &'static str,
    pub repairs_headline: &'static str,
    pub repairs_headline_with_merged: &'static str,
    pub repair_tag_label: &'static str,
    pub repair_tag_label_concept: &'static str,
    pub repair_body: &'static str,
    pub repair_body_concept: &'static str,
    pub repair_button_do: &'static str,
    pub repair_button_defer: &'static str,
    pub repair_button_drop: &'static str,
    pub repair_button_comment: &'static str,
    pub repair_judgment_same_name: &'static str,
    pub repair_judgment_unsure: &'static str,
    pub repair_judgment_line: &'static str,
    pub repair_judgment_line_bare: &'static str,
    pub repair_variants_line: &'static str,
    pub review_header: &'static str,
    pub review_button_do: &'static str,
    pub review_button_drop: &'static str,
    pub review_button_delegate: &'static str,
    pub review_button_defer: &'static str,
    pub review_button_comment: &'static str,
    pub review_judged_used: &'static str,
    pub review_judged_contested: &'static str,
    pub review_evidence: &'static str,
    pub review_note_titled: &'static str,
    pub review_note_bare: &'static str,
    pub review_work: &'static str,
    pub review_work_unknown: &'static str,
    pub review_work_session: &'static str,
    pub review_work_more: &'static str,
    pub note_link_obsidian: &'static str,
    pub note_link_file: &'static str,
    pub score_line_short: &'static str,
    pub score_line: &'static str,
    pub score_line_unreadable: &'static str,
    pub sample_header: &'static str,
    pub superseded_label: &'static str,
    pub evidence_link: &'static str,
    pub evidence_line: &'static str,
}

/// The register names the card tag shows.
pub struct Labels {
    pub recurrences: &'static str,
    pub risks: &'static str,
    pub stalled: &'static str,
    pub next_actions: &'static str,
}

/// `card_advice.resolve_lang`'s three: a language the table does not name reads as English.
pub fn strings(lang: &str) -> &'static Strings {
    match lang {
        "ko" => &KO,
        "ja" => &JA,
        _ => &EN,
    }
}

pub fn labels(lang: &str) -> &'static Labels {
    match lang {
        "ko" => &KO_LABELS,
        "ja" => &JA_LABELS,
        _ => &EN_LABELS,
    }
}

/// `template.format(**fields)`: each `{name}` takes its value once, in one pass, so a value that
/// holds braces is never read again.
pub fn fill(template: &str, fields: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let name = &after[..close];
        match fields.iter().find(|(k, _)| *k == name) {
            Some((_, value)) => out.push_str(value),
            None => out.push_str(&rest[open..=open + 1 + close]),
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

static EN: Strings = Strings {
    card_title: "☀️ Today's picks",
    button_do: "Adopt",
    button_defer: "Hold",
    button_drop: "Reject",
    button_unclear: "Don't get it",
    value_unread: "Could not read the prior value",
    carousel_review_do: "New value is right",
    carousel_review_drop: "Back to the prior value",
    carousel_advice_do: "Use the new value",
    carousel_advice_drop: "New value is disputed",
    value_new_head: "✅ *New value*",
    value_prior_head: "☑️ *Prior value*",
    value_new_ref: "{note}",
    value_prior_ref: "{note} · sealed {at}",
    confirmation_line: "Past approvals {total} · Done {done} · Pending {pending}",
    confirmation_unknown: " · Unknown {unknown}",
    overflow_line: "{n} more",
    more_button: "Show more",
    todo_header: "To-do today",
    advice_header: "Flagged for you",
    repairs_headline: "Remaining groups {remaining}",
    repairs_headline_with_merged: "Remaining groups {remaining} · merged yesterday {merged} rows",
    repair_tag_label: "Align names",
    repair_tag_label_concept: "Merge concept names",
    repair_body: "Rows spelled `{variant}` — {rows} rows ({notes} notes) — become {subject}",
    repair_body_concept: "Concept name `{variant}`, which differs only by a suffix, becomes\n{subject} ({notes} notes)",
    repair_button_do: "Merge",
    repair_button_defer: "Hold",
    repair_button_drop: "Reject",
    repair_button_comment: "💬 Comment",
    repair_judgment_same_name: "Same name",
    repair_judgment_unsure: "Unsure",
    repair_judgment_line: "🤖 Agent judged: *{verdict}* — {reason}",
    repair_judgment_line_bare: "🤖 Agent judged: *{verdict}*",
    repair_variants_line: "Spellings: {variants}",
    review_header: "Agent's calls",
    review_button_do: "Right",
    review_button_drop: "Wrong",
    review_button_delegate: "Delegate",
    review_button_defer: "Hold",
    review_button_comment: "💬 Comment",
    review_judged_used: "In this session, the claim came up that *this note was used in the work*.",
    review_judged_contested: "In this session, the claim came up that *this note was wrong*.",
    review_evidence: "Quote: \"{quote}\"",
    review_note_titled: "Note: *{title}*",
    review_note_bare: "Note: `{note}` (no title)",
    review_work: "Work: {work}",
    review_work_unknown: "Work: session `{session}` (no session note)",
    review_work_session: "session `{session}` (no session note)",
    review_work_more: "+{n} more",
    note_link_obsidian: "Open in Obsidian",
    note_link_file: "Open file",
    score_line_short: "Scoring · session-end calls: too few samples {compared}/{min}",
    score_line: "Scoring · session-end calls: agreed {agreed}/{compared} ({pct}%) · bar {floor}%",
    score_line_unreadable: "Scoring · read failed",
    sample_header: "Random spot check — this is how the agent saw it",
    superseded_label: "superseded by a newer note",
    evidence_link: "Source",
    evidence_line: "line {line}",
};

static EN_LABELS: Labels = Labels {
    recurrences: "Recurring",
    risks: "Risk",
    stalled: "Stalled",
    next_actions: "Next",
};

static KO: Strings = Strings {
    card_title: "☀️ 오늘 제안",
    button_do: "채택",
    button_defer: "보류",
    button_drop: "거절",
    button_unclear: "모르겠음",
    value_unread: "기존 값을 못 읽었어요",
    carousel_review_do: "새 값이 맞아요",
    carousel_review_drop: "기존 값으로 되돌려요",
    carousel_advice_do: "새 값 쓸게요",
    carousel_advice_drop: "새 값 다툼 있어요",
    value_new_head: "✅ *새 값*",
    value_prior_head: "☑️ *이전 값*",
    value_new_ref: "{note}",
    value_prior_ref: "{note} · 봉인 {at}",
    confirmation_line: "지난번에 승인한 {total}건 · 끝남 {done} · 아직 {pending}",
    confirmation_unknown: " · 확인 못 함 {unknown}",
    overflow_line: "{n}건 더 있어요",
    more_button: "더보기",
    todo_header: "오늘 할 일",
    advice_header: "짚어 둔 것",
    repairs_headline: "철자가 갈린 이름 {remaining}개가 남았어요",
    repairs_headline_with_merged: "철자가 갈린 이름 {remaining}개가 남았어요 · 어제 {merged}건을 합쳤어요",
    repair_tag_label: "이름 맞추기",
    repair_tag_label_concept: "개념 이름 합치기",
    repair_body: "`{variant}` {variant_ira} 적힌 기록 {rows}건(노트 {notes}개)의\n철자를 `{subject}` {subject_euro} 통일합니다",
    repair_body_concept: "끝만 다른 개념 이름 `{variant}` {variant_eul}\n`{subject}` {subject_euro} 합칩니다 (노트 {notes}개)",
    repair_button_do: "채택",
    repair_button_defer: "보류",
    repair_button_drop: "거절",
    repair_button_comment: "💬 코멘트",
    repair_judgment_same_name: "같은 이름",
    repair_judgment_unsure: "판단 못 함",
    repair_judgment_line: "🤖 에이전트 판정: *{verdict}* — {reason}",
    repair_judgment_line_bare: "🤖 에이전트 판정: *{verdict}*",
    repair_variants_line: "이렇게 적혀 있어요: {variants}",
    review_header: "에이전트가 가른 것",
    review_button_do: "채택",
    review_button_drop: "거절",
    review_button_delegate: "맡길게요",
    review_button_defer: "보류",
    review_button_comment: "💬 코멘트",
    review_judged_used: "이 세션에서 나온 말 — *이 노트가 작업에 쓰였다*",
    review_judged_contested: "이 세션에서 나온 말 — *이 노트가 틀렸다*",
    review_evidence: "근거: 「{quote}」",
    review_note_titled: "노트: *{title}*",
    review_note_bare: "노트: `{note}` (제목 없음)",
    review_work: "작업: {work}",
    review_work_unknown: "작업: 세션 `{session}` (세션 노트 없음)",
    review_work_session: "세션 `{session}` (세션 노트 없음)",
    review_work_more: "외 {n}건",
    note_link_obsidian: "Obsidian 으로 열기",
    note_link_file: "파일로 열기",
    score_line_short: "에이전트 판정 점검 · 아직 건수가 모자라요 ({compared}/{min})",
    score_line: "에이전트 판정 점검 · 소유자와 같게 본 것 {agreed}/{compared}건 ({pct}%) · 기준 {floor}%",
    score_line_unreadable: "에이전트 판정 점검 · 못 읽었어요",
    sample_header: "확인용 무작위 표본 — 에이전트가 이렇게 봤어요",
    superseded_label: "더 새 노트로 대체됨",
    evidence_link: "근거",
    evidence_line: "{line}번째 줄",
};

static KO_LABELS: Labels = Labels {
    recurrences: "재발",
    risks: "위험",
    stalled: "정체",
    next_actions: "다음",
};

static JA: Strings = Strings {
    card_title: "☀️ 今日の提案",
    button_do: "採用",
    button_defer: "保留",
    button_drop: "却下",
    button_unclear: "わからない",
    value_unread: "以前の値を読めませんでした",
    carousel_review_do: "新しい値が正しい",
    carousel_review_drop: "以前の値に戻す",
    carousel_advice_do: "新しい値を使う",
    carousel_advice_drop: "新しい値に異論あり",
    value_new_head: "✅ *新しい値*",
    value_prior_head: "☑️ *以前の値*",
    value_new_ref: "{note}",
    value_prior_ref: "{note} · 封印 {at}",
    confirmation_line: "過去の承認 {total} · 完了 {done} · 保留 {pending}",
    confirmation_unknown: " · 不明 {unknown}",
    overflow_line: "他に{n}件あります",
    more_button: "もっと見る",
    todo_header: "今日やること",
    advice_header: "気になった点",
    repairs_headline: "残りグループ{remaining}",
    repairs_headline_with_merged: "残りグループ{remaining} · 昨日統合{merged}行",
    repair_tag_label: "表記を揃える",
    repair_tag_label_concept: "概念名を統合",
    repair_body: "`{variant}` と書かれた{rows}行（ノート{notes}件）を\n{subject} に統合します",
    repair_body_concept: "接尾辞だけが違う概念名 `{variant}` を\n{subject} に統合します（ノート{notes}件）",
    repair_button_do: "統合",
    repair_button_defer: "保留",
    repair_button_drop: "却下",
    repair_button_comment: "💬 コメント",
    repair_judgment_same_name: "同じ名前",
    repair_judgment_unsure: "わからない",
    repair_judgment_line: "🤖 エージェント判定: *{verdict}* — {reason}",
    repair_judgment_line_bare: "🤖 エージェント判定: *{verdict}*",
    repair_variants_line: "表記: {variants}",
    review_header: "エージェントの判定",
    review_button_do: "合っている",
    review_button_drop: "違う",
    review_button_delegate: "任せる",
    review_button_defer: "保留",
    review_button_comment: "💬 コメント",
    review_judged_used: "このセッションで出た話 — *このノートが作業で使われた*",
    review_judged_contested: "このセッションで出た話 — *このノートが間違っている*",
    review_evidence: "根拠: 「{quote}」",
    review_note_titled: "ノート: *{title}*",
    review_note_bare: "ノート: `{note}`(タイトルなし)",
    review_work: "作業: {work}",
    review_work_unknown: "作業: セッション `{session}`(セッションノートなし)",
    review_work_session: "セッション `{session}`(セッションノートなし)",
    review_work_more: "他{n}件",
    note_link_obsidian: "Obsidianで開く",
    note_link_file: "ファイルで開く",
    score_line_short: "採点 · セッション終了時の判定: サンプル不足 {compared}/{min}",
    score_line: "採点 · セッション終了時の判定: 一致 {agreed}/{compared} ({pct}%) · 基準 {floor}%",
    score_line_unreadable: "採点 · 読み取り失敗",
    sample_header: "確認用ランダムサンプル — エージェントはこう見ました",
    superseded_label: "新しいノートに置換済み",
    evidence_link: "根拠",
    evidence_line: "{line}行目",
};

static JA_LABELS: Labels = Labels {
    recurrences: "再発",
    risks: "リスク",
    stalled: "滞留",
    next_actions: "次",
};
