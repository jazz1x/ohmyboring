"""긴 기록을 턴 경계 조각으로 나누고, 조각별 노트를 세션 노트 하나로 합친다."""

from __future__ import annotations

import re

from ohmyboring.distill.resolution import body_survives_storage_normalize

_TURN_START = re.compile(r"(?m)^(?=\[(?:user|assistant|tool)\] )")
_INLINE_HEADING = re.compile(r"\s*(?<![\w#])#{1,6}[ \t]+")


class BudgetStopped(RuntimeError):
    """하루 한도 때문에 조각을 하나도 노트로 만들지 못했다 — 실패가 아니라 미룸."""


def _within(turn: str, limit: int) -> list[str]:
    """한 턴이 혼자 한도를 넘으면 줄 끝에서, 줄이 없으면 글자 수로 자른다. 버리는 글자는 없다."""
    pieces = []
    while len(turn) > limit:
        cut = turn.rfind("\n", 0, limit) + 1 or limit
        pieces.append(turn[:cut])
        turn = turn[cut:]
    return [*pieces, turn]


def split(text: str, limit: int) -> list[str]:
    """`limit` 이하 조각들. 이어 붙이면 원문 그대로다."""
    chunks = [""]
    for turn in _TURN_START.split(text):
        for piece in _within(turn, limit):
            if chunks[-1] and len(chunks[-1]) + len(piece) > limit:
                chunks.append("")
            chunks[-1] += piece
    return chunks


def pick(total: int, cap: int) -> list[int]:
    """부를 조각 번호(0부터). 상한을 넘으면 처음과 끝을 넣고 가운데를 고르게 뽑는다."""
    if total <= cap:
        return list(range(total))
    if cap == 1:
        return [total - 1]
    return [i * (total - 1) // (cap - 1) for i in range(cap)]


def coverage_line(done: int, total: int, reasons: list[str]) -> str:
    return f"조각 {done}/{total} 만 증류함 — {'; '.join(reasons)}"


def _union(notes: list[dict], key: str, limit: int) -> list[str]:
    return list(dict.fromkeys(item for note in notes for item in note[key]))[:limit]


def _as_prose(body: str) -> str:
    """모델이 본문 전체를 한 줄로 내면 그 줄은 내용 없는 제목이 되어, 노트 끝에 오면 저장할 때 지워진다.

    그런 본문만 제목 표시를 문단 나눔으로 바꾼다.
    """
    if body_survives_storage_normalize(body):
        return body
    return _INLINE_HEADING.sub("\n\n", body).strip()


def merge(parts: list[tuple[int, dict]], total: int) -> dict:
    """parts: (조각 번호 0부터, 노트). 본문은 조각 차례, 같은 subject/predicate 주장은 뒤 조각이 이긴다."""
    notes = [note for _, note in parts]
    claims = {(c["subject"], c["predicate"]): c for note in notes for c in note["claims"]}
    body = "\n\n".join(
        f"**[조각 {i + 1}/{total}] {note['title']}**\n\n{_as_prose(note['body'])}" for i, note in parts
    )
    return {
        "title": notes[0]["title"],
        "body": body,
        "tags": _union(notes, "tags", 6),
        "tools": _union(notes, "tools", 8),
        "concepts": _union(notes, "concepts", 6),
        "claims": list(claims.values()),
    }
