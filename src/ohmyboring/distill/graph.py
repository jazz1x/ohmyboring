from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

from langgraph.graph import END, START, StateGraph
from langgraph.graph.state import CompiledStateGraph

from ohmyboring.distill import polish as polish_engine
from ohmyboring.distill import settings
from ohmyboring.distill.nodes import (
    draft,
    draft_chunks,
    language,
    note,
    polish,
    remember,
    repair,
    skip,
    verify,
)
from ohmyboring.distill.resolution import evidence_tokens_unreachable
from ohmyboring.distill.state import DistillState

Node = Callable[[DistillState], dict[str, Any]]


@dataclass(frozen=True)
class Steps:
    no_evidence: Node
    draft: Node
    draft_chunks: Node
    skip: Node
    retry_language: Node
    prepare: Node
    verify: Node
    polish: Node
    polish_retry: Node
    repair_call: Node
    repair_prepare: Node
    repair_verify: Node
    repair_passed: Node
    repair_failed: Node
    give_up: Node
    remember: Node


def _at_start(state: DistillState) -> str:
    if evidence_tokens_unreachable(state["text"], settings.distill_resolution()):
        return "no_evidence"
    limit = state.get("chunk_chars")
    return "draft_chunks" if limit and len(state["text"]) > limit else "draft"


def _after_draft_chunks(state: DistillState) -> str:
    if state["parsed"] is None:
        return END
    return "skip" if state["parsed"].get("skip") else "verify"


def _after_draft(state: DistillState) -> str:
    parsed = state["parsed"]
    if parsed is None:
        return END
    if parsed.get("skip"):
        return "skip"
    return "retry_language" if state["wants_language_retry"] else "prepare"


def _after_prepare(state: DistillState) -> str:
    return END if state["note"] is None else "verify"


def _after_verify(state: DistillState) -> str:
    if state.get("chunked"):
        return "remember" if state["verified"] else "give_up"
    return "polish" if state["verified"] else "repair_call"


def _after_polish(state: DistillState) -> str:
    outcome = state["polish_outcome"]
    if isinstance(outcome, polish_engine.RETRYABLE_KEPT):
        return "polish_retry"
    return "remember"


def _after_repair_call(state: DistillState) -> str:
    repaired = state["repaired"]
    return "give_up" if repaired is None or repaired.get("skip") else "repair_prepare"


def _after_repair_prepare(state: DistillState) -> str:
    return "give_up" if state["repaired_note"] is None else "repair_verify"


def _after_repair_verify(state: DistillState) -> str:
    return "repair_passed" if state["repaired_verified"] else "repair_failed"


def build(steps: Steps) -> CompiledStateGraph:
    graph = StateGraph(DistillState)
    for name in (
        "no_evidence",
        "draft",
        "draft_chunks",
        "skip",
        "retry_language",
        "prepare",
        "verify",
        "polish",
        "polish_retry",
        "repair_call",
        "repair_prepare",
        "repair_verify",
        "repair_passed",
        "repair_failed",
        "give_up",
        "remember",
    ):
        graph.add_node(name, getattr(steps, name))

    graph.add_conditional_edges(START, _at_start)
    graph.add_conditional_edges("draft", _after_draft)
    graph.add_conditional_edges("draft_chunks", _after_draft_chunks)
    graph.add_edge("retry_language", "prepare")
    graph.add_conditional_edges("prepare", _after_prepare)
    graph.add_conditional_edges("verify", _after_verify)
    graph.add_conditional_edges("polish", _after_polish)
    graph.add_edge("polish_retry", "remember")
    graph.add_conditional_edges("repair_call", _after_repair_call)
    graph.add_conditional_edges("repair_prepare", _after_repair_prepare)
    graph.add_conditional_edges("repair_verify", _after_repair_verify)
    graph.add_edge("repair_passed", "polish")
    for terminal in ("no_evidence", "skip", "repair_failed", "give_up", "remember"):
        graph.add_edge(terminal, END)
    return graph.compile()


graph = build(
    Steps(
        no_evidence=skip.no_evidence,
        draft=draft.draft,
        draft_chunks=draft_chunks.draft_chunks,
        skip=skip.skip,
        retry_language=language.retry_language,
        prepare=note.prepare,
        verify=verify.verify,
        polish=polish.polish,
        polish_retry=polish.polish_retry,
        repair_call=repair.repair_call,
        repair_prepare=note.repair_prepare,
        repair_verify=verify.repair_verify,
        repair_passed=repair.repair_passed,
        repair_failed=repair.repair_failed,
        give_up=repair.give_up,
        remember=remember.remember,
    )
)
