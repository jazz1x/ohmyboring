"""증류 입구 — hermes ingest-worker 가 큐에서 꺼낸 세션 하나를 그래프에 태운다."""

from __future__ import annotations

from ohmyboring.adapters import llm
from ohmyboring.distill import settings
from ohmyboring.distill.graph import graph


def distill_and_remember(  # noqa: PLR0913
    text,
    origin,
    repo,
    session_id="",
    session_since=None,
    session_until=None,
    *,
    chunk_chars=None,
    spend_gate=None,
):
    """Distill the transcript text via local LLM and write it through ohmyboring's remember tool.

    Text over `chunk_chars` is distilled chunk by chunk; `spend_gate` is asked before each chunk and
    its reason stops the rest. `chunks.BudgetStopped` means no chunk made it into a note.
    """
    llm.reset_run_usage()
    final = graph.invoke(
        {
            "text": text,
            "origin": origin,
            "repo": repo,
            "session_id": session_id,
            "session_since": session_since,
            "session_until": session_until,
            "chunk_chars": chunk_chars,
            "max_chunks": settings.distill_max_chunks(),
            "spend_gate": spend_gate,
            "verifier_status": "pass",
            "ok": False,
        }
    )
    return final["ok"]
