"""Korean particles that follow a name the card quotes (이/가, 은/는, 을/를, 으로/로, 이라고/라고).

The particle is picked from the last sound of the name, never from a fixed word:

- Hangul syllable: 받침 (final consonant) or none; ㄹ 받침 counts as a 받침 except before 으로/로.
- ASCII digit: read in Korean — 0 영 · 1 일 · 3 삼 · 6 육 · 7 칠 · 8 팔 have a 받침; 2 이 · 4 사 · 5 오 · 9 구 do not.
- ASCII letter: read by its Korean letter name — l 엘 · m 엠 · n 엔 · r 알 have a 받침 (ㄹ for l and r);
  every other letter name ends in a vowel. (A short table, not a pronouncer: `deploy` → y 와이.)
- Closing marks (space, quotes, brackets, `.`, backtick …) are skipped: the last letter or digit decides.
- Anything else (CJK, symbols, empty): no 받침 — the vowel form. Documented, not guessed.

Mirrored by drudge/src/card/josa.rs; the two must agree on every input.
"""

from __future__ import annotations

_HANGUL_FIRST, _HANGUL_LAST = 0xAC00, 0xD7A3
_RIEUL = 8  # 종성 index of ㄹ

#: ASCII digits/letters read in Korean: the 종성 index of the last sound (0 = none, 8 = ㄹ, 1x other).
_DIGIT_FINAL = {
    "0": 21,
    "1": _RIEUL,
    "2": 0,
    "3": 16,
    "4": 0,
    "5": 0,
    "6": 1,
    "7": _RIEUL,
    "8": _RIEUL,
    "9": 0,
}
_LETTER_FINAL = {"l": _RIEUL, "m": 16, "n": 4, "r": _RIEUL}

_FORMS = {
    # kind: (after a 받침, after a vowel)
    "i": ("이", "가"),
    "eun": ("은", "는"),
    "eul": ("을", "를"),
    "ira": ("이라고", "라고"),
    "euro": ("으로", "로"),
}


def _final(name: str) -> int:
    """The 종성 index of the name's last sound: 0 = none, 8 = ㄹ, anything else = a 받침."""
    for ch in reversed(name):
        code = ord(ch)
        if _HANGUL_FIRST <= code <= _HANGUL_LAST:
            return (code - _HANGUL_FIRST) % 28
        if ch in _DIGIT_FINAL:
            return _DIGIT_FINAL[ch]
        lower = ch.lower()
        if "a" <= lower <= "z" and ch.isascii():
            return _LETTER_FINAL.get(lower, 0)
        if ch.isalnum():
            return 0  # a letter or digit outside the table: the vowel form
    return 0


def particle(name: str, kind: str) -> str:
    """The particle of `kind` ("i" · "eun" · "eul" · "ira" · "euro") for `name`."""
    with_final, without = _FORMS[kind]
    final = _final(name)
    if kind == "euro":
        return without if final in (0, _RIEUL) else with_final
    return without if final == 0 else with_final
