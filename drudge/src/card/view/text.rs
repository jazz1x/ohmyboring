//! The strings the card's blocks are made of (`card_view`'s text helpers): a note's short label,
//! a vault string cut to fit a line, and the part of a stored sentence that reads as a quote.

use crate::card::types::MIN_QUOTE_CHARS;
use crate::hook::pyfmt::{collapse, is_py_space, rstrip};
use regex::Regex;
use std::sync::LazyLock;

/// `/vault/wiki/wiki-0576.md` → `wiki-0576`.
pub fn note_label(note: &str) -> String {
    let base = note.rsplit('/').next().unwrap_or(note);
    base.strip_suffix(".md").unwrap_or(base).to_owned()
}

/// A note that round-trips through its label: `/vault/wiki/<name>.md`, flat. The refusal is the
/// text of the `ValueError`.
#[allow(clippy::case_sensitive_file_extension_comparisons)] // `.endswith(".md")` is exact
pub fn flat_note(note: &str) -> Result<(), String> {
    let name = note.strip_prefix("/vault/wiki/").unwrap_or(note);
    if name == note || name.contains('/') || !name.ends_with(".md") || name == ".md" {
        return Err(format!(
            "note {} is not a flat /vault/wiki/<name>.md note",
            crate::verdict_window::py_repr(note)
        ));
    }
    Ok(())
}

pub fn escape_mrkdwn(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `text[:n]` in characters.
pub fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `text` within `limit` chars, ending on a word boundary when it has one to end on.
fn cut_words(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_owned();
    }
    let mut cut: String = chars[..limit - 1].iter().collect();
    let on_boundary = is_py_space(chars[limit - 1]) || cut.chars().last().is_some_and(is_py_space);
    if !on_boundary && let Some((front, _)) = cut.rsplit_once(' ') {
        cut = front.to_owned();
    }
    let mut out = trim_end(&cut);
    out.push('…');
    out
}

fn trim_end(s: &str) -> String {
    rstrip(s).to_owned()
}

/// A quote that ends on one of these reads as finished; any other ending gets a `…`.
const QUOTE_END_CHARS: &str = ".!?。…)]」』\"'`다요죠까음함됨임";
const SENTENCE_END_CHARS: &str = ".!?。";

/// `card_view.quote_shown`: the quote as the card shows it — whole when it fits, else cut on the
/// last sentence end in the first `limit` chars (past their middle), else on a word with `…`
/// after it. A quote that fits but does not end like a sentence was stored cut off and gets
/// the `…` too (only from `MIN_QUOTE_CHARS` on: a stored quote is never shorter).
pub fn quote_shown(quote: &str, limit: usize) -> String {
    let chars: Vec<char> = quote.chars().collect();
    if chars.len() <= limit {
        let tail = rstrip(quote);
        return match tail.chars().last() {
            Some(last)
                if tail.chars().count() >= MIN_QUOTE_CHARS && !QUOTE_END_CHARS.contains(last) =>
            {
                format!("{tail}…")
            }
            _ => tail.to_owned(),
        };
    }
    for i in (limit / 2..limit).rev() {
        if SENTENCE_END_CHARS.contains(chars[i])
            && (i + 1 == chars.len() || is_py_space(chars[i + 1]))
        {
            return chars[..=i].iter().collect();
        }
    }
    cut_words(quote, limit)
}

/// A vault string shown as-is in mrkdwn, cut to `limit`.
pub fn mrkdwn_plain(text: &str, limit: usize) -> String {
    escape_mrkdwn(&cut_words(text, limit))
}

const OPENERS: [char; 3] = ['(', '[', '{'];
const CLOSERS: [char; 3] = [')', ']', '}'];
const LEADING_JUNK: [char; 12] = [' ', '`', ')', ']', '}', '.', ',', ';', ':', '·', '-', '—'];
const TRAILING_JUNK: [char; 7] = [' ', ',', ';', ':', '·', '-', '—'];

/// A first token that is the tail of a longer one: an odd backtick, or a closing bracket with
/// nothing before it to close.
fn clipped_front(token: &str) -> bool {
    if token.matches('`').count() % 2 == 1 {
        return true;
    }
    let mut depth = 0usize;
    for ch in token.chars() {
        if OPENERS.contains(&ch) {
            depth += 1;
        } else if CLOSERS.contains(&ch) {
            if depth == 0 {
                return true;
            }
            depth -= 1;
        }
    }
    false
}

/// Where a bracket or backtick that never closes begins, in characters — the length when none.
fn unclosed_from(chars: &[char]) -> usize {
    let mut opened: Vec<usize> = Vec::new();
    let mut tick: Option<usize> = None;
    for (i, &ch) in chars.iter().enumerate() {
        if ch == '`' {
            tick = if tick.is_some() { None } else { Some(i) };
        } else if OPENERS.contains(&ch) {
            opened.push(i);
        } else if CLOSERS.contains(&ch) && !opened.is_empty() {
            opened.pop();
        }
    }
    opened.into_iter().chain(tick).min().unwrap_or(chars.len())
}

static PER_NOTE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b[Pp]er\s+wiki-\d+\s*[:,]?\s*").ok());
static NOTE_NUMBER: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"wiki-\d+").ok());

/// `card_view.plain_reason`: a stored reason as the owner may read it — a 「per wiki-N」 lead-in
/// is taken out, and a reason that still spells a note number says nothing without it, so it
/// comes back empty.
pub fn plain_reason(reason: &str) -> String {
    let text = match PER_NOTE.as_ref() {
        Some(re) if re.is_match(reason) => collapse(&re.replace_all(reason, "")),
        _ => reason.to_owned(),
    };
    if NOTE_NUMBER.as_ref().is_some_and(|re| re.is_match(&text)) {
        String::new()
    } else {
        text
    }
}

/// The part of a stored reason sentence that reads as a quote: it begins on a whole word and
/// ends on one.
pub fn evidence_excerpt(reason: &str) -> String {
    let mut text = collapse(reason);
    let clipped = text.ends_with('…');
    if clipped {
        text.pop();
    }
    if let Some((first, rest)) = text.split_once(' ')
        && clipped_front(first)
    {
        text = rest.to_owned();
    }
    let mut text = text.trim_start_matches(LEADING_JUNK).to_owned();
    if clipped && let Some((front, _)) = text.rsplit_once(' ') {
        text = front.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let kept: String = chars[..unclosed_from(&chars)].iter().collect();
    kept.trim_end_matches(TRAILING_JUNK).to_owned()
}

/// 「이」 is left out: standing alone at a sentence head it is the demonstrative.
const PARTICLES: &str = "은는가을를의에로와과도만";
static SENTENCE_END: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?:[.!?。]|[다요죠까음함됨임])["'”’)\]」』.!?。]*\z"#).ok());

/// The excerpt is the stored sentence itself and it reads as one.
pub fn is_whole_sentence(reason: &str, excerpt: &str) -> bool {
    let text = collapse(reason);
    let first = text.split(' ').next().unwrap_or("");
    let first_char = first.chars().next();
    let opens_mid_sentence = first_char.is_some_and(|c| c.is_ascii_lowercase())
        || (first.chars().count() == 1 && first.chars().all(|c| PARTICLES.contains(c)));
    excerpt == text
        && !opens_mid_sentence
        && SENTENCE_END.as_ref().is_some_and(|re| re.is_match(&text))
}

/// 한국어 판정: 한글 음절이 글자(한글+라틴)의 절반 이상.
pub fn is_korean(text: &str) -> bool {
    let hangul = text.chars().filter(|c| ('가'..='힣').contains(c)).count();
    let latin = text.chars().filter(char::is_ascii_alphabetic).count();
    let letters = hangul + latin;
    letters > 0 && hangul * 2 >= letters
}

/// `f"{n:,}"`.
pub fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 { format!("-{out}") } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_drops_the_directory_and_the_extension() {
        assert_eq!(note_label("/vault/wiki/wiki-0576.md"), "wiki-0576");
        assert_eq!(note_label("plain"), "plain");
    }

    #[test]
    fn only_a_flat_wiki_note_round_trips() {
        assert!(flat_note("/vault/wiki/wiki-1.md").is_ok());
        for bad in [
            "wiki-1.md",
            "/vault/wiki/a/b.md",
            "/vault/wiki/x",
            "/vault/wiki/.md",
        ] {
            assert!(flat_note(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_cut_ends_on_a_word_when_it_can() {
        assert_eq!(cut_words("abc def ghi", 20), "abc def ghi");
        assert_eq!(cut_words("abc def ghi", 9), "abc def…");
        assert_eq!(cut_words("abcdefghij", 5), "abcd…");
        assert_eq!(cut_words("abc def", 4), "abc…");
    }

    #[test]
    fn an_excerpt_loses_a_clipped_front_and_an_open_bracket() {
        assert_eq!(
            evidence_excerpt("`x 로 시작한 문장이다"),
            "로 시작한 문장이다"
        );
        assert_eq!(evidence_excerpt("끝이 열린 (괄호 문장"), "끝이 열린");
        assert_eq!(
            evidence_excerpt("잘린 문장의 마지막 낱말…"),
            "잘린 문장의 마지막"
        );
    }

    #[test]
    fn a_whole_korean_sentence_is_a_quote() {
        let s = "이 노트를 읽고 배포했다.";
        assert!(is_whole_sentence(s, &evidence_excerpt(s)));
        assert!(!is_whole_sentence("it ends here.", "it ends here."));
        assert!(is_korean(s));
        assert!(!is_korean("only english words"));
    }

    #[test]
    fn a_quote_is_cut_on_a_sentence_or_a_word_never_mid_word() {
        let whole = "배포 전에 점검표를 훑지 않아 사고가 두 번 났다.";
        assert_eq!(quote_shown(whole, 90), whole);
        let first = "첫 문장은 여기서 끝납니다 그리고 이 문장은 조금 더 길게 이어집니다.";
        let quote = format!(
            "{first} 둘째 문장은 한계를 넘어서 잘려야 합니다 그래서 보이지 않습니다 정말로요."
        );
        assert_eq!(quote_shown(&quote, 40), first);
        let words = "CARGO_TARGET_DIR 가 상대 경로면 워크트리마다 다른 폴더를 가리켜서 빌드가 매번 처음부터 다시 돈다";
        let shown = quote_shown(words, 40);
        assert!(shown.ends_with('…') && shown.chars().count() <= 40);
        let kept = shown.chars().count() - 1;
        assert_eq!(
            words.chars().nth(kept),
            Some(' '),
            "cut inside a word: {shown}"
        );
        assert_eq!(
            quote_shown("여러 PR 을 연달아 머지하면, 끝에 합친", 90),
            "여러 PR 을 연달아 머지하면, 끝에 합친…"
        );
    }

    #[test]
    fn thousands_group_by_three() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(thousands(-1000), "-1,000");
        assert_eq!(thousands(999), "999");
    }
}
