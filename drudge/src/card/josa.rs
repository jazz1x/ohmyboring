//! Korean particles that follow a name the card quotes (이/가, 은/는, 을/를, 으로/로, 이라고/라고).
//! Mirror of `src/ohmyboring/i18n/josa.py` — the two must agree on every input.
//!
//! The particle is picked from the last sound of the name:
//!
//! - Hangul syllable: 받침 or none; ㄹ 받침 counts as a 받침 except before 으로/로.
//! - ASCII digit, read in Korean: 0 영 · 1 일 · 3 삼 · 6 육 · 7 칠 · 8 팔 have a 받침; 2 이 · 4 사 ·
//!   5 오 · 9 구 do not.
//! - ASCII letter, read by its Korean letter name: l 엘 · m 엠 · n 엔 · r 알 have a 받침 (ㄹ for l
//!   and r); every other letter name ends in a vowel. (A short table, not a pronouncer.)
//! - Closing marks (space, quotes, brackets, `.`, backtick …) are skipped: the last letter or digit
//!   decides.
//! - Anything else (CJK, symbols, empty): no 받침 — the vowel form.

const HANGUL_FIRST: u32 = 0xAC00;
const HANGUL_LAST: u32 = 0xD7A3;
const RIEUL: u32 = 8;

/// Which particle.
#[derive(Clone, Copy)]
pub enum Kind {
    /// 이/가
    I,
    /// 은/는
    Eun,
    /// 을/를
    Eul,
    /// 이라고/라고
    Ira,
    /// 으로/로
    Euro,
}

/// The 종성 index of the name's last sound: 0 = none, 8 = ㄹ, anything else = a 받침.
fn final_of(name: &str) -> u32 {
    for ch in name.chars().rev() {
        let code = ch as u32;
        if (HANGUL_FIRST..=HANGUL_LAST).contains(&code) {
            return (code - HANGUL_FIRST) % 28;
        }
        match ch {
            '0' => return 21,
            '1' | '7' | '8' => return RIEUL,
            '3' => return 16,
            '6' => return 1,
            '2' | '4' | '5' | '9' => return 0,
            _ => {}
        }
        if ch.is_ascii_alphabetic() {
            return match ch.to_ascii_lowercase() {
                'l' | 'r' => RIEUL,
                'm' => 16,
                'n' => 4,
                _ => 0,
            };
        }
        if ch.is_alphanumeric() {
            return 0;
        }
    }
    0
}

/// The particle of `kind` for `name`.
#[must_use]
pub fn particle(name: &str, kind: Kind) -> &'static str {
    let last = final_of(name);
    let (with_final, without) = match kind {
        Kind::I => ("이", "가"),
        Kind::Eun => ("은", "는"),
        Kind::Eul => ("을", "를"),
        Kind::Ira => ("이라고", "라고"),
        Kind::Euro => ("으로", "로"),
    };
    let bare = match kind {
        Kind::Euro => last == 0 || last == RIEUL,
        _ => last == 0,
    };
    if bare { without } else { with_final }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_reads_the_last_sound_of_the_name() {
        // 받침 / no 받침
        assert_eq!(particle("배포 점검", Kind::Ira), "이라고");
        assert_eq!(particle("배포점", Kind::Euro), "으로");
        assert_eq!(particle("릴리스", Kind::Euro), "로");
        // ㄹ받침: 로 but 이라고 / 을
        assert_eq!(particle("서울", Kind::Euro), "로");
        assert_eq!(particle("서울", Kind::Ira), "이라고");
        assert_eq!(particle("서울", Kind::Eul), "을");
        // English by letter name, digits by Korean reading
        assert_eq!(particle("deploy", Kind::Euro), "로");
        assert_eq!(particle("claude.md", Kind::Euro), "로");
        assert_eq!(particle("kubectl", Kind::Euro), "로");
        assert_eq!(particle("main-n", Kind::Eun), "은");
        assert_eq!(particle("v2", Kind::I), "가");
        assert_eq!(particle("v3", Kind::I), "이");
        assert_eq!(particle("v6", Kind::Euro), "으로");
        assert_eq!(particle("v7", Kind::Euro), "로");
        // marks after the name are skipped; nothing readable → vowel form
        assert_eq!(particle("점검)", Kind::Eul), "을");
        assert_eq!(particle("", Kind::Eun), "는");
        assert_eq!(particle("!!", Kind::I), "가");
    }
}
