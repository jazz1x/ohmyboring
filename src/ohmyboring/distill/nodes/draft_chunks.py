"""한도를 넘는 기록 — 조각마다 첫 증류를 부르고 노트 하나로 합친다.

수리와 퇴고는 타지 않는다: 둘 다 노트를 통째로 다시 쓰게 해서 앞 조각의 내용을 줄일 수 있다.
"""

from __future__ import annotations

import sys
from dataclasses import dataclass, field

from ohmyboring.distill import chunks, settings
from ohmyboring.distill.nodes import draft, language, note


def _distill_one(state, text):
    drafted = draft.draft({"text": text, "origin": state["origin"], "repo": state["repo"]})
    if drafted["wants_language_retry"]:
        drafted.update(language.retry_language(drafted))
    return drafted["parsed"]


@dataclass
class _Run:
    parts: list = field(default_factory=list)  # (index, note)
    skipped: int = 0
    unanswered: list = field(default_factory=list)  # 1-based
    stopped: str | None = None


def _run_chunks(state, pieces, chosen):
    run = _Run()
    gate = state.get("spend_gate")
    for index in chosen:
        run.stopped = gate() if gate else None
        if run.stopped:
            break
        size = len(pieces[index])
        print(f"[distill-session] chunk {index + 1}/{len(pieces)} ({size} chars)", file=sys.stderr)
        parsed = _distill_one(state, pieces[index])
        if parsed and parsed.get("skip"):
            run.skipped += 1
        elif prepared := parsed and note.prepare_note(parsed):
            run.parts.append((index, prepared))
        else:
            run.unanswered.append(index + 1)
    return run


def _reasons(state, run, over_cap):
    reasons = [f"조각 수 상한 {state['max_chunks']}"] if over_cap else []
    if run.stopped:
        reasons.append(run.stopped)
    if run.unanswered:
        reasons.append(f"모델 답 없음(조각 {', '.join(map(str, run.unanswered))})")
    return reasons


def draft_chunks(state):
    pieces = chunks.split(state["text"], state["chunk_chars"])
    chosen = chunks.pick(len(pieces), state["max_chunks"])
    run = _run_chunks(state, pieces, chosen)
    base = {"resolution": settings.distill_resolution(), "chunked": True, "note": None}
    if not run.parts:
        if run.stopped:
            raise chunks.BudgetStopped(run.stopped)
        return {**base, "parsed": None if run.unanswered else {"skip": True}}

    merged = chunks.merge(run.parts, len(pieces))
    answered = len(run.parts) + run.skipped
    if answered < len(pieces):
        reasons = _reasons(state, run, len(pieces) > len(chosen))
        line = chunks.coverage_line(answered, len(pieces), reasons)
        merged["body"] = f"{line}\n\n{merged['body']}"
    return {**base, "parsed": {"title": merged["title"]}, "note": merged}
