from __future__ import annotations

from collections.abc import Callable
from typing import Any, TypedDict

from ohmyboring.distill.polish import PolishResult


class DistillState(TypedDict, total=False):
    text: str
    origin: str
    repo: str
    session_id: str
    session_since: float | None
    session_until: float | None
    chunk_chars: int | None
    max_chunks: int
    spend_gate: Callable[[], str | None] | None
    chunked: bool
    resolution: str
    prompt: str
    parsed: dict[str, Any] | None
    wants_language_retry: bool
    note: dict[str, Any] | None
    report: Any
    verified: bool
    verifier_status: str
    polish_outcome: PolishResult | None
    repaired: dict[str, Any] | None
    repaired_note: dict[str, Any] | None
    repaired_report: Any
    repaired_verified: bool
    ok: bool
