#!/usr/bin/env python3
"""card.py's graph, dry-run, live-collaborator wiring, and main().

The graph test drives build_graph with stub collaborators: one invoke runs
read_repairs → read_proposed → read_registers → cross_check → read_history → advise →
resolve → post_card and ends — the graph posts the card and stops; a button press never
reaches this process (hermes owns the only socket and answers the press with the same
card_press.effects decision table, tested in test_card_press and the plugin's
test_boring_card). The resolve stub resolves a fixed map of subjects, mirroring the live
collaborator's rule that a source already shaped like a note path resolves to itself. The
search/read_note stubs stand in for the door's /search and the host vault — each
candidate subject gets one canned hit whose note has known text, so parse_advised's
quote check has something real to check against.

Run: python3 agents/slack/test_card_graph.py
"""

import contextlib
import io
import json
import os
import re
import sys
import tempfile
import unittest
from datetime import UTC, datetime, timedelta
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))

import card  # noqa: E402
import card_advice_write as aw  # noqa: E402
import card_live  # noqa: E402
import card_types as cc  # noqa: E402
import card_verdicts  # noqa: E402
import card_view  # noqa: E402

OWNER = "U_OWNER"
CARD_TS = "1.0"
CARD_CH = "C1"
SESSION = f"slack:{CARD_CH}:{CARD_TS}"

FETCH_DATA = {
    "/decisions": {"answer": "No decisions recorded yet.", "sources": [], "items": []},
    "/next_actions": {"answer": "next: 정리하고 재작성할 것", "sources": ["next_action", "loop"]},
    "/risks": {"answer": "risk: 엔진 문 응답 지연", "sources": ["f64_risk", "essential_mode"]},
    "/stalled": {"answer": "stalled: 대기 중인 병합", "sources": ["draft_wiring"]},
    "/recurrences": {
        "rows": [
            {
                "newer": {
                    "source_path": "/vault/wiki/wiki-0576.md",
                    "subject": "relay sync",
                    "predicate": "incident",
                    "value": "relay synchronization issue",
                },
                "older": [{"source_path": "/vault/wiki/wiki-0536.md"}],
            }
        ],
        "days": 30,
        "max_distance": 0.2,
        "min_days_apart": 3,
    },
}

# One hit per candidate subject — just enough for build_advice_prompt and note_texts.
CANDIDATE_HITS = {
    "f64_risk": [{"source_path": "/vault/wiki/wiki-0900.md", "snippet": "문 응답 지연", "claims": []}],
    "/vault/wiki/wiki-0576.md": [
        {"source_path": "/vault/wiki/wiki-0576.md", "snippet": "relay sync", "claims": []}
    ],
    "/vault/wiki/wiki-0536.md": [
        {"source_path": "/vault/wiki/wiki-0536.md", "snippet": "relay sync older", "claims": []}
    ],
    "essential_mode": [{"source_path": "/vault/wiki/wiki-0101.md", "snippet": "필수 모드", "claims": []}],
    "draft_wiring": [{"source_path": "/vault/wiki/wiki-0202.md", "snippet": "배선 초안", "claims": []}],
}

# Each note's own text — line 2 is what a valid quote must verify against.
NOTE_TEXTS = {
    "/vault/wiki/wiki-0900.md": "머리말\n문 응답 지연이 반복되는 원인은 타임아웃 설정이다\n끝",
    "/vault/wiki/wiki-0576.md": "머리말\nrelay synchronization issue recurred twice\n끝",
    "/vault/wiki/wiki-0536.md": "머리말\nearlier relay sync incident logged here\n끝",
    "/vault/wiki/wiki-0101.md": "머리말\nessential mode trims non essential paths\n끝",
    "/vault/wiki/wiki-0202.md": "머리말\ndraft wiring merge is still pending review\n끝",
    "/vault/wiki/note-alpha.md": "머리말\n알파 병목이 쉬는 노트인지 가리는 근거 줄입니다\n끝",
    "/vault/wiki/note-beta.md": "머리말\n베타 병목이 쉬는 노트인지 가리는 근거 줄입니다\n끝",
    "/vault/wiki/note-gamma.md": "머리말\n감마 병목이 살아 있는 제안인 근거 줄입니다\n끝",
}

# The resting-skip tests' world: three subjects, one per bottleneck register slot,
# each resolving to its own note, no recurrences, no past approvals.
SKIP_FETCH_DATA = {
    "/decisions": {"answer": "No decisions recorded yet.", "sources": [], "items": []},
    "/next_actions": {"answer": "next: 없음", "sources": []},
    "/risks": {"answer": "risk: 알파와 베타", "sources": ["alpha_subj", "beta_subj"]},
    "/stalled": {"answer": "stalled: 감마", "sources": ["gamma_subj"]},
    "/recurrences": {"rows": [], "days": 30, "max_distance": 0.2, "min_days_apart": 3},
}
SKIP_RESOLUTIONS = {
    "alpha_subj": "/vault/wiki/note-alpha.md",
    "beta_subj": "/vault/wiki/note-beta.md",
    "gamma_subj": "/vault/wiki/note-gamma.md",
}
SKIP_HITS = {
    "alpha_subj": [{"source_path": "/vault/wiki/note-alpha.md", "snippet": "알파", "claims": []}],
    "beta_subj": [{"source_path": "/vault/wiki/note-beta.md", "snippet": "베타", "claims": []}],
    "gamma_subj": [{"source_path": "/vault/wiki/note-gamma.md", "snippet": "감마", "claims": []}],
}


def _advice_json(bottleneck: str, advice: str, note: str, quote: str) -> str:
    return json.dumps(
        {
            "result": {
                "kind": "proposal",
                "bottleneck": bottleneck,
                "advice": advice,
                "evidence": [{"note": note, "quote": quote}],
            }
        },
        ensure_ascii=False,
    )


NOT_WORTH_JSON = json.dumps({"result": {"kind": "not_worth", "reason": "근거가 약하다"}}, ensure_ascii=False)


def _advice_for(subject: str) -> str:
    """A grounded Advice response for `subject`, citing exactly the note its own search hit
    carries — so it verifies regardless of which position in the candidate queue it lands on."""
    note = CANDIDATE_HITS[subject][0]["source_path"]
    quote = NOTE_TEXTS[note].splitlines()[1]
    return _advice_json(f"{subject} 병목 한 문장 열자 이상", f"{subject} 오늘 할 일 열자 이상", note, quote)


def _propose_by_subject(prompt: str) -> str:
    """A propose stub that answers whichever candidate it was actually asked about —
    positional response queues break the moment a candidate is skipped before its call."""
    for subject in CANDIDATE_QUEUE:
        if repr(subject) in prompt:
            return ADVICE[subject]
    return NOT_WORTH_JSON


def _approve_everything(prompt: str) -> str:
    """The SKIP fixture's counterpart: a grounded proposal for whichever skip-world subject
    is named in the prompt, so any call that happens returns a valid proposal."""
    for subject, hits in SKIP_HITS.items():
        if repr(subject) in prompt:
            note = hits[0]["source_path"]
            quote = NOTE_TEXTS[note].splitlines()[1]
            return _advice_json(
                f"{subject} 병목 한 문장 열자 이상", f"{subject} 오늘 할 일 열자 이상", note, quote
            )
    return NOT_WORTH_JSON


# candidate_order's order for priority=["f64_risk"]: f64_risk → wiki-0536 (recurrences
# sorts before wiki-0576) → wiki-0576 → essential_mode → draft_wiring.
CANDIDATE_QUEUE = [
    "f64_risk",
    "/vault/wiki/wiki-0536.md",
    "/vault/wiki/wiki-0576.md",
    "essential_mode",
    "draft_wiring",
]
ADVICE = {subject: _advice_for(subject) for subject in CANDIDATE_QUEUE}

# subject → note path; subjects absent from the map are Unresolved. Recurrence-style
# paths resolve to themselves, like the live collaborator.
RESOLUTIONS = {
    "f64_risk": "/vault/wiki/wiki-0900.md",
    "loop": "/vault/wiki/wiki-0101.md",
    "essential_mode": "/vault/wiki/wiki-0101.md",
    "draft_wiring": "/vault/wiki/wiki-0202.md",
}

# The happy path's candidate order is: f64_risk (priority) → wiki-0536 → wiki-0576 →
# essential_mode → draft_wiring (recurrence sources are sorted, so 0536 precedes 0576).
# Three successes stop the loop after the first three.
EXPECTED_NOTES = ["/vault/wiki/wiki-0900.md", "/vault/wiki/wiki-0536.md", "/vault/wiki/wiki-0576.md"]

# Past approvals, newest first: the first still resolves from today's registers (아직),
# the other two no longer do (했다 2 · 아직 1 — asymmetric, so a done/pending swap shows).
PAST_APPROVED = [
    cc.PastApproved(session="slack:C1:1759000000.000001", note="/vault/wiki/wiki-0900.md", at="t-1"),
    cc.PastApproved(session="slack:C1:1758000000.000002", note="/vault/wiki/wiki-9999.md", at="t-2"),
    cc.PastApproved(session="slack:C1:1757000000.000003", note="/vault/wiki/wiki-9998.md", at="t-3"),
]
PAST_SESSION = "slack:C1:1759000000.000001"

# The door's GET /repairs/split-subjects shape — one group is enough to exercise the lane.
REPAIR_GROUPS = [
    {
        "subject": "foodspring-front",
        "variants": ["foodspring front", "foodspring-front"],
        "rows": 3218,
        "notes": 212,
    }
]

# The agent's 판정 for that group — the row only rises once a judgment exists.
REPAIR_JUDGMENTS = {
    ("foodspring-front", ("foodspring front", "foodspring-front")): cc.RepairJudgment(
        subject="foodspring-front",
        variants=["foodspring front", "foodspring-front"],
        verdict="same_name",
        reason="같은 서비스를 가리키는 갈라진 철자",
    )
}


def _fetch(path: str, project: str = "") -> dict:
    return FETCH_DATA[path]


def _echo_revision(prompt: str) -> str:
    """A clean rewrite answer: the two sentences the revise prompt carries, with every
    identifier-shaped run (names, paths, wiki numbers) said as 「이것」."""
    lines = {line.split(": ", 1)[0]: line.split(": ", 1)[1] for line in prompt.splitlines() if ": " in line}
    plain = {key: re.sub(r"[A-Za-z0-9_./\-]+", "이것", lines[key]) for key in ("병목", "오늘 할 것")}
    return json.dumps({"bottleneck": plain["병목"], "advice": plain["오늘 할 것"]}, ensure_ascii=False)


class TwoStep:
    """What the two crons do in a morning: the advice step (07:xx) writes, the card (08:00)
    reads. `collabs.propose` serves the advice step only — the card graph is built on a
    propose that must never be called, so a card that reached for the model would fail here
    in every test that goes through this helper."""

    def __init__(self, collabs: "card.Collaborators"):
        self.events: list[tuple[str, dict]] = []

        def never(prompt: str) -> str:
            raise AssertionError(f"the card called the model: {prompt[:60]!r}")

        written = collabs._replace(record=lambda name, fields: self.events.append((name, fields)))
        self.advice_graph = card.build_advice_graph(written)
        self.card_graph = card.build_graph(collabs._replace(propose=never, advice_written=self.read))

    def read(self) -> list[cc.Proposal]:
        entries = [{"attributes": fields} for name, fields in self.events if name == aw.EVENT]
        return aw.written_proposals(entries, aw.today_kst())

    def get_graph(self):
        return self.card_graph.get_graph()

    def invoke(self, state, config=None):
        ahead = self.advice_graph.invoke({}, config)
        out = self.card_graph.invoke(state, config)
        keep = ("advise_stats", "per_project_candidates", "suppressed_count")
        return {**out, **{key: ahead[key] for key in keep if key in ahead}}


def two_step(collabs: "card.Collaborators") -> TwoStep:
    return TwoStep(collabs)


class Stubs:
    """The stub collaborators, recording every call. `failures` maps a subject to the
    Unresolved reason the door would have returned (5xx, unreachable). `responses` is the
    queue of advised JSON the propose stub hands out, one per call, in order — the caller
    picks it to match whichever candidates it wants to succeed, refuse, or go unworth."""

    def __init__(
        self,
        resolutions: dict[str, str] | None = None,
        approved=None,
        paths_resolve: bool = True,
        failures: dict[str, str] | None = None,
        responses: list[str] | None = None,
        active_project_names: list[str] | None = None,
        past_verdict_pairs: list[cc.PastVerdictPair] | None = None,
        past_unanswered_pairs: list[cc.PastUnansweredPair] | None = None,
        repairs_payload: dict | None = None,
        merged_yesterday_rows: int | None = None,
        proposed_items: list[cc.ProposedVerdict] | None = None,
        held_repair_subjects: set[str] | None = None,
        repair_judgment_items: dict | None = None,
        score_reading: cc.ScoreReading | None = None,
    ):
        self.score_reading = score_reading or cc.ScoreReading()
        self.score_calls: list[tuple[list[cc.ProposedVerdict], object]] = []
        self.held_repair_subjects = held_repair_subjects or set()
        self.repair_judgment_items = repair_judgment_items or {}
        self.resolutions = resolutions if resolutions is not None else RESOLUTIONS
        self.approved_items = approved if approved is not None else PAST_APPROVED
        self.paths_resolve = paths_resolve
        self.failures = failures or {}
        self.responses = (
            list(responses) if responses is not None else [ADVICE[s] for s in CANDIDATE_QUEUE[:3]]
        )
        self.active_project_names = active_project_names if active_project_names is not None else []
        self.past_verdict_pairs = past_verdict_pairs if past_verdict_pairs is not None else []
        self.past_unanswered_pairs = past_unanswered_pairs if past_unanswered_pairs is not None else []
        self.repairs_payload = (
            repairs_payload if repairs_payload is not None else {"groups": [], "total_groups": 0}
        )
        self.merged_yesterday_rows = merged_yesterday_rows
        self.proposed_items = proposed_items if proposed_items is not None else []
        self.propose_calls: list[str] = []
        self.revise_calls: list[str] = []
        self.search_calls: list[str] = []
        self.resolve_calls: list[tuple[str, str]] = []
        self.past_verdicts_calls: list[int] = []
        self.records: list[tuple[str, dict]] = []
        self.repairs_calls: list[int] = []

    def search(self, subject: str) -> list[dict]:
        self.search_calls.append(subject)
        return CANDIDATE_HITS.get(subject, [])

    def read_note(self, note: str) -> str | None:
        return NOTE_TEXTS.get(note)

    def propose(self, prompt: str) -> str:
        if aw.is_revise_prompt(prompt):
            # The pre-card rewrite pass: hand the two sentences back unchanged — a clean,
            # fact-keeping rewrite — so the tests below read the same text they always did.
            self.revise_calls.append(prompt)
            return _echo_revision(prompt)
        self.propose_calls.append(prompt)
        idx = len(self.propose_calls) - 1
        return self.responses[idx] if idx < len(self.responses) else NOT_WORTH_JSON

    def resolve(self, subject: str, register: str):
        self.resolve_calls.append((subject, register))
        reason = self.failures.get(subject)
        if reason is not None:
            return cc.Unresolved(subject=subject, register=register, reason=reason)
        if self.paths_resolve and subject.startswith("/"):
            return cc.ResolvedNote(subject=subject, note=subject)
        note = self.resolutions.get(subject)
        if note is None:
            return cc.Unresolved(subject=subject, register=register, reason=cc.NO_CURRENT_CLAIM)
        return cc.ResolvedNote(subject=subject, note=note)

    def approved(self, since_hours: int):
        assert since_hours == 48
        return self.approved_items

    def record(self, event: str, fields: dict) -> None:
        self.records.append((event, fields))

    def active_projects(self, active_days: int) -> list[str]:
        assert active_days == card.PROJECT_ACTIVE_DAYS
        return self.active_project_names

    def past_verdicts(self, since_hours: int) -> cc.PastCardHistory:
        self.past_verdicts_calls.append(since_hours)
        assert since_hours == card_verdicts.SUPPRESS_WINDOW_HOURS
        return cc.PastCardHistory(judged=self.past_verdict_pairs, unanswered=self.past_unanswered_pairs)

    def repairs(self, limit: int) -> dict:
        self.repairs_calls.append(limit)
        return self.repairs_payload

    def merged_yesterday(self) -> int | None:
        return self.merged_yesterday_rows

    def held_repairs(self) -> set[str]:
        return self.held_repair_subjects

    def repair_judgments(self) -> dict:
        return self.repair_judgment_items

    def proposed(self, since_hours: int) -> list[cc.ProposedVerdict]:
        assert since_hours == card.REVIEW_SINCE_HOURS
        return self.proposed_items

    def score(self, reviews: list[cc.ProposedVerdict], day) -> cc.ScoreReading:
        self.score_calls.append((reviews, day))
        return self.score_reading


def _blocks_text(blocks) -> str:
    return json.dumps(blocks, ensure_ascii=False)


class GraphTests(unittest.TestCase):
    def setUp(self):
        # card.py reads note_links from the host boring.json; boring.example.json ships links,
        # which lengthen every row and move the char-budget cut on a fresh clone.
        links = mock.patch.object(card.boring_config, "note_links", return_value=())
        links.start()
        self.addCleanup(links.stop)
        self.sends = []
        self.handovers = []
        self.stubs = Stubs()
        self.graph = self._build(self.stubs)
        self.cfg = {"configurable": {"thread_id": "test-card"}}

    def _build(self, stubs: Stubs, lang: str = "ko"):
        collabs = card.Collaborators(
            fetch=_fetch,
            search=stubs.search,
            read_note=stubs.read_note,
            propose=stubs.propose,
            advice_written=lambda: [],
            send=self._send,
            handover=self._handover,
            resolve=stubs.resolve,
            approved=stubs.approved,
            record=stubs.record,
            active_projects=stubs.active_projects,
            past_verdicts=stubs.past_verdicts,
            lang=lang,
            repairs=stubs.repairs,
            merged_yesterday=stubs.merged_yesterday,
            proposed=stubs.proposed,
            held_repairs=stubs.held_repairs,
            repair_judgments=stubs.repair_judgments,
            score=stubs.score,
        )
        return two_step(collabs)

    def _send(self, blocks):
        self.sends.append(blocks)
        return cc.PostedCard(channel=CARD_CH, ts=CARD_TS)

    def _handover(self, session, at, paths):
        self.handovers.append((session, at, paths))
        return {}

    def test_graph_has_the_eight_nodes(self):
        names = set(self.graph.get_graph().nodes) - {"__start__", "__end__"}
        self.assertEqual(
            names,
            {
                "read_repairs",
                "read_proposed",
                "read_registers",
                "cross_check",
                "read_history",
                "read_advice",
                "resolve",
                "post_card",
            },
        )

    def test_the_posted_card_carries_the_configured_note_links(self):
        links = (card.boring_config.ObsidianLink(vault="v", folder="vault/wiki"),)
        with mock.patch.object(card.boring_config, "note_links", return_value=links):
            self.graph.invoke({}, self.cfg)
        self.assertEqual(len(self.sends), 1)
        self.assertIn("obsidian://open?vault=v&file=vault%2Fwiki%2F", _blocks_text(self.sends[0]))

    def test_advise_stops_after_three_successful_candidates(self):
        out = self.graph.invoke({}, self.cfg)
        self.assertNotIn("__interrupt__", out)
        self.assertEqual(len(self.stubs.propose_calls), 3)
        self.assertIn("f64_risk", self.stubs.propose_calls[0])
        self.assertIn("wiki-0536", self.stubs.propose_calls[1])
        self.assertIn("wiki-0576", self.stubs.propose_calls[2])
        self.assertEqual(len(self.sends), 1)
        self.assertEqual([p.note for p in out["proposals"]], EXPECTED_NOTES)
        for note in EXPECTED_NOTES:
            self.assertTrue(note.startswith("/vault/wiki/"))

    def test_a_superseded_hit_reaches_the_posted_card_as_a_label_on_its_own_evidence(self):
        # The marker rides a topic candidate's search hit — a recurrence's refetched
        # own-note hit is built without superseded_by.
        subject = "f64_risk"
        hit = dict(CANDIDATE_HITS[subject][0], superseded_by=["/vault/wiki/wiki-0576.md"])
        with mock.patch.dict(CANDIDATE_HITS, {subject: [hit]}):
            self.graph.invoke({}, self.cfg)
        label_pieces = [
            el["text"]
            for b in self.sends[-1]
            if b["type"] == "rich_text"
            for el in b["elements"][0]["elements"]
            if el["text"].startswith("\n근거")
        ]
        marked = [p for p in label_pieces if "대체됨" in p]
        self.assertEqual(marked, ["\n근거 · 2번째 줄 · 더 새 노트로 대체됨"])
        self.assertEqual(len(label_pieces), 3)

    def test_notworth_candidates_are_skipped_not_counted_as_proposals(self):
        stubs = Stubs(responses=[NOT_WORTH_JSON, NOT_WORTH_JSON] + [ADVICE[s] for s in CANDIDATE_QUEUE[2:]])
        graph = self._build(stubs)
        out = graph.invoke({}, {"configurable": {"thread_id": "test-notworth"}})
        self.assertEqual(len(stubs.propose_calls), 5)  # all five candidates tried
        self.assertEqual(len(out["proposals"]), 3)
        self.assertEqual(
            {p.subject for p in out["proposals"]},
            {"/vault/wiki/wiki-0576.md", "essential_mode", "draft_wiring"},
        )

    def test_advise_call_cap_stops_the_loop(self):
        stubs = Stubs(responses=[NOT_WORTH_JSON] * 8)
        original_cap = card.ADVISE_CALL_CAP
        card.ADVISE_CALL_CAP = 2
        try:
            graph = self._build(stubs)
            out = graph.invoke({}, {"configurable": {"thread_id": "test-cap"}})
        finally:
            card.ADVISE_CALL_CAP = original_cap
        self.assertEqual(len(stubs.propose_calls), 2)
        self.assertEqual(out["proposals"], [])

    def test_zero_proposals_still_sends_a_card(self):
        stubs = Stubs(responses=[NOT_WORTH_JSON] * 8)
        graph = self._build(stubs)
        out = graph.invoke({}, {"configurable": {"thread_id": "test-zero"}})
        self.assertEqual(out["proposals"], [])
        self.assertEqual(len(self.sends), 1)
        self.assertEqual(self.sends[0][0]["text"]["text"], "☀️ 오늘 제안 0")
        self.assertEqual(self.handovers[0][2], [])

    def test_resolve_drops_an_unresolved_subject_without_reproposing(self):
        # f64_risk is absent from `resolutions` — its Advice is grounded but the door has no
        # current claim for it, so cross_check also fails to resolve it, wiki-0900.md counts
        # as 했다 (not 아직), and the candidate queue has no priority section: recurrences
        # first (wiki-0536, wiki-0576), then risks (f64_risk, essential_mode), then stalled.
        stubs = Stubs(
            resolutions={
                "essential_mode": "/vault/wiki/wiki-0101.md",
                "draft_wiring": "/vault/wiki/wiki-0202.md",
            },
            responses=[
                ADVICE["/vault/wiki/wiki-0536.md"],
                ADVICE["/vault/wiki/wiki-0576.md"],
                ADVICE["f64_risk"],
            ],
        )
        graph = self._build(stubs)
        out = graph.invoke({}, {"configurable": {"thread_id": "test-drop"}})
        # three candidates were tried and all three grounded — resolve, not advise, drops
        # f64_risk, so the loop never spends a fourth call to backfill it.
        self.assertEqual(len(stubs.propose_calls), 3)
        self.assertEqual(
            [p.subject for p in out["proposals"]], ["/vault/wiki/wiki-0536.md", "/vault/wiki/wiki-0576.md"]
        )

    def test_all_unresolved_still_sends_an_empty_card(self):
        # A dead-door world: every candidate's Advice is grounded, but none resolves to a
        # note. The card ships with 「제안 0」, never a refusal.
        stubs = Stubs(resolutions={}, paths_resolve=False)
        graph = self._build(stubs)
        out = graph.invoke({}, {"configurable": {"thread_id": "test-all-unresolved"}})
        self.assertEqual(out["proposals"], [])
        self.assertEqual(len(self.sends), 1)

    def test_handover_cites_note_paths(self):
        out = self.graph.invoke({}, self.cfg)
        self.assertEqual(len(self.handovers), 1)
        self.assertEqual(self.handovers[0][0], SESSION)
        # AC4: handover must carry the union of proposal notes and evidence notes. In this
        # fixture each proposal's evidence cites its own resolved note, so the union equals
        # EXPECTED_NOTES exactly — test_handover_cites_evidence_notes_even_when_they_differ_
        # from_the_resolved_note below exercises the case where they diverge.
        self.assertEqual(self.handovers[0][2], card_verdicts.handover_paths(out["proposals"]))
        self.assertEqual(self.handovers[0][2], EXPECTED_NOTES)
        for path in self.handovers[0][2]:
            self.assertTrue(path.startswith("/vault/wiki/"))
        self.assertEqual(len(self.sends), 1)  # the card went out once

    def test_handover_cites_evidence_notes_even_when_they_differ_from_the_resolved_note(self):
        # f64_risk's own past hit (and so its Advice evidence) cites wiki-0900.md, but the
        # door resolves f64_risk's *current* claim to a different note (wiki-7777.md) — a
        # proposal's evidence is not guaranteed to be the same note its subject resolves to
        # today. handover must still cite both: the owner saw the wiki-0900.md quote. The
        # propose stub here matches by the subject named in the prompt (not call position),
        # so it stays correct even though this resolutions override changes candidate order.
        def propose_by_subject(prompt: str) -> str:
            for subject in CANDIDATE_QUEUE:
                if repr(subject) in prompt:
                    return ADVICE[subject]
            return NOT_WORTH_JSON

        resolutions = dict(RESOLUTIONS)
        resolutions["f64_risk"] = "/vault/wiki/wiki-7777.md"
        stubs = Stubs(resolutions=resolutions)
        stubs.propose = propose_by_subject
        graph = self._build(stubs)
        out = graph.invoke({}, {"configurable": {"thread_id": "test-union-diverge"}})
        f64_proposal = next(p for p in out["proposals"] if p.subject == "f64_risk")
        self.assertEqual(f64_proposal.note, "/vault/wiki/wiki-7777.md")
        self.assertEqual(f64_proposal.evidence[0].note, "/vault/wiki/wiki-0900.md")
        paths = self.handovers[0][2]
        self.assertIn("/vault/wiki/wiki-7777.md", paths)
        self.assertIn("/vault/wiki/wiki-0900.md", paths)
        self.assertEqual(paths, card_verdicts.handover_paths(out["proposals"]))

    def test_advise_stats_counts_not_worth_and_ungrounded_with_their_reasons(self):
        stubs = Stubs(responses=[NOT_WORTH_JSON, "not json"] + [ADVICE[s] for s in CANDIDATE_QUEUE[2:]])
        graph = self._build(stubs)
        out = graph.invoke({}, {"configurable": {"thread_id": "test-stats"}})
        stats = out["advise_stats"]
        self.assertEqual(stats.calls, 5)
        self.assertEqual(stats.proposals_passed, 3)
        self.assertEqual(stats.not_worth, 1)
        self.assertEqual(stats.ungrounded, 1)
        self.assertEqual(stats.not_worth_reasons, ["근거가 약하다"])
        self.assertIn("not JSON", stats.ungrounded_reasons[0])

    def test_missing_note_bodies_speak_the_vault_dir_on_stderr(self):
        class BlindStubs(Stubs):
            def read_note(self, note: str) -> str | None:
                return None

        stubs = BlindStubs(responses=[NOT_WORTH_JSON] * 8)
        graph = self._build(stubs)
        buf = io.StringIO()
        with contextlib.redirect_stderr(buf):
            graph.invoke({}, {"configurable": {"thread_id": "test-blind-vault"}})
        err = buf.getvalue()
        self.assertIn("BORING_VAULT_DIR", err)
        self.assertEqual(err.count("BORING_VAULT_DIR"), 1)  # one line, not once per candidate

    def test_confirmation_line_and_event(self):
        out = self.graph.invoke({}, self.cfg)
        confirmation = out["confirmation"]
        self.assertIsNotNone(confirmation)
        self.assertEqual(confirmation.total, 3)
        self.assertEqual(confirmation.done, ["/vault/wiki/wiki-9999.md", "/vault/wiki/wiki-9998.md"])
        self.assertEqual(confirmation.pending, ["/vault/wiki/wiki-0900.md"])
        self.assertEqual(confirmation.unknown, [])
        blocks = self.sends[0]
        self.assertEqual(blocks[1]["type"], "context")
        self.assertEqual(blocks[1]["elements"][0]["text"], "지난번에 승인한 3건 · 끝남 2 · 아직 1")
        confirmation_events = [r for r in self.stubs.records if r[0] == "card_confirmation"]
        self.assertEqual(
            confirmation_events,
            [("card_confirmation", {"done": 2, "pending": 1, "session": PAST_SESSION, "card_ts": CARD_TS})],
        )

    def test_priority_subject_leads_the_first_advice_call(self):
        self.graph.invoke({}, self.cfg)
        self.assertIn("f64_risk", self.stubs.propose_calls[0])

    def test_door_failure_marks_unknown_instead_of_done(self):
        stubs = Stubs(responses=[NOT_WORTH_JSON] * 8, failures={"f64_risk": "claim-source answered 500"})
        graph = self._build(stubs)
        out = graph.invoke({}, {"configurable": {"thread_id": "test-card-500"}})
        confirmation = out["confirmation"]
        self.assertEqual(confirmation.done, [])
        self.assertEqual(confirmation.pending, [])
        self.assertEqual(
            [note for note, _ in confirmation.unknown],
            ["/vault/wiki/wiki-0900.md", "/vault/wiki/wiki-9999.md", "/vault/wiki/wiki-9998.md"],
        )
        blocks = self.sends[-1]
        self.assertEqual(
            blocks[1]["elements"][0]["text"], "지난번에 승인한 3건 · 끝남 0 · 아직 0 · 확인 못 함 3"
        )
        confirmation_events = [r for r in stubs.records if r[0] == "card_confirmation"]
        self.assertEqual(
            confirmation_events,
            [
                (
                    "card_confirmation",
                    {"done": 0, "pending": 0, "session": PAST_SESSION, "unknown": 3, "card_ts": CARD_TS},
                )
            ],
        )

    def test_approved_failure_stops_the_run_before_any_send(self):
        stubs = Stubs()

        def dead_door(since_hours: int):
            raise OSError("door unreachable")

        collabs = card.Collaborators(
            fetch=_fetch,
            search=stubs.search,
            read_note=stubs.read_note,
            propose=stubs.propose,
            advice_written=lambda: [],
            send=self._send,
            handover=self._handover,
            resolve=stubs.resolve,
            approved=dead_door,
            record=stubs.record,
            active_projects=stubs.active_projects,
            past_verdicts=stubs.past_verdicts,
            lang="ko",
        )
        graph = two_step(collabs)
        with self.assertRaises(OSError):
            graph.invoke({}, {"configurable": {"thread_id": "test-card-dead"}})
        self.assertEqual(self.sends, [])
        self.assertEqual(stubs.records, [])

    def test_send_failure_leaves_no_confirmation_event(self):
        stubs = Stubs()

        def dead_slack(blocks):
            raise OSError("slack unreachable")

        collabs = card.Collaborators(
            fetch=_fetch,
            search=stubs.search,
            read_note=stubs.read_note,
            propose=stubs.propose,
            advice_written=lambda: [],
            send=dead_slack,
            handover=self._handover,
            resolve=stubs.resolve,
            approved=stubs.approved,
            record=stubs.record,
            active_projects=stubs.active_projects,
            past_verdicts=stubs.past_verdicts,
            lang="ko",
        )
        graph = two_step(collabs)
        with self.assertRaises(OSError):
            graph.invoke({}, {"configurable": {"thread_id": "test-card-nosend"}})
        self.assertEqual(stubs.records, [])  # the card never went out — no confirmation log

    def test_no_past_approvals_means_no_line_no_confirmation_event(self):
        stubs = Stubs(approved=[])
        graph = self._build(stubs)
        out = graph.invoke({}, {"configurable": {"thread_id": "test-card-empty"}})
        self.assertIsNone(out["confirmation"])
        self.assertNotIn("지난번에 승인한", _blocks_text(self.sends[-1]))
        self.assertNotIn("card_confirmation", [r[0] for r in stubs.records])

    def test_card_proposal_and_confirmation_events_fire_for_every_row(self):
        # AC4: 3 proposals ship → 3 card_proposal events plus the existing
        # card_confirmation and the card's card_fit — 5 record calls, none dropped or
        # duplicated. The press-side card_verdict event is the plugin's fold of
        # card_press.effects, tested in test_card_press (the decision table) and
        # test_boring_card (the fold).
        self.graph.invoke({}, self.cfg)
        names = [name for name, _ in self.stubs.records]
        self.assertEqual(names.count("card_proposal"), 3)
        self.assertEqual(names.count("card_confirmation"), 1)
        self.assertEqual(names.count("card_fit"), 1)
        self.assertEqual(len(self.stubs.records), 5)
        proposal_fields = [fields for name, fields in self.stubs.records if name == "card_proposal"]
        self.assertEqual([p["idx"] for p in proposal_fields], [0, 1, 2])
        self.assertEqual({p["card_ts"] for p in proposal_fields}, {CARD_TS})

    def test_an_advice_row_the_card_left_out_leaves_no_card_proposal_and_no_handover_path(self):
        self.graph.invoke({}, self.cfg)
        full_chars = card_view.card_chars(self.sends[-1])
        all_paths = self.handovers[-1][2]
        stubs = Stubs()
        with mock.patch.object(card_view, "CARD_CHARS_BUDGET", full_chars - 1):
            self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-left-out"}})
        (fit,) = [f for e, f in stubs.records if e == "card_fit"]
        self.assertGreater(fit["left_out_advice"], 0)
        proposals = [f for e, f in stubs.records if e == "card_proposal"]
        self.assertEqual(len(proposals), 3 - fit["left_out_advice"])
        self.assertEqual({p["idx"] for p in proposals}, set(range(len(proposals))))
        self.assertEqual(len(self.handovers[-1][2]), len(all_paths) - fit["left_out_advice"])

    def test_a_card_with_every_advice_row_left_out_still_leaves_a_ledger_event_the_guard_reads(self):
        stubs = Stubs()
        with mock.patch.object(card_view, "CARD_CHARS_BUDGET", 1000):
            self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-all-left-out"}})
        (fit,) = [f for e, f in stubs.records if e == "card_fit"]
        self.assertEqual(fit["left_out_advice"], 3)
        self.assertEqual(fit["samples_shown"], 0)
        self.assertNotIn("card_proposal", [e for e, _ in stubs.records])
        # the confirmation line is dropped from the ledger so card_fit is the card's only trace
        events = [
            {"event": e, **f, "ts": datetime.now(UTC).isoformat()}
            for e, f in stubs.records
            if e == "card_fit"
        ]
        fake_event_log = mock.Mock()
        fake_event_log.recent_events.side_effect = lambda limit, event_name: [
            e for e in events if e["event"] == event_name
        ]
        with mock.patch.object(card, "event_log", fake_event_log):
            self.assertEqual(card._posted_today_ts(), CARD_TS)

    def test_a_recently_judged_note_is_skipped_before_any_model_call(self):
        past = [
            cc.PastVerdictPair(
                note=EXPECTED_NOTES[0],
                evidence_note=EXPECTED_NOTES[0],
                evidence_line=2,
                choice="do",
                at=datetime.now(UTC).isoformat(),
            )
        ]
        stubs = Stubs(past_verdict_pairs=past)

        def propose(prompt: str) -> str:
            if aw.is_revise_prompt(prompt):
                return _echo_revision(prompt)
            stubs.propose_calls.append(prompt)
            return _propose_by_subject(prompt)

        stubs.propose = propose
        graph = self._build(stubs)
        out = graph.invoke({}, {"configurable": {"thread_id": "test-suppress"}})
        # f64_risk's note (wiki-0900) carries the 해 verdict, so advise skips it with no
        # search and no call — the next three candidates fill the card.
        self.assertEqual(
            [p.note for p in out["proposals"]],
            ["/vault/wiki/wiki-0536.md", "/vault/wiki/wiki-0576.md", "/vault/wiki/wiki-0101.md"],
        )
        self.assertEqual(len(stubs.propose_calls), 3)
        self.assertIn("wiki-0536", stubs.propose_calls[0])
        self.assertEqual(out["advise_stats"].skipped_resting, 1)
        self.assertEqual(out["suppressed_count"], 0)
        # one read per cron run: the advice step's, then the card's own
        self.assertEqual(stubs.past_verdicts_calls, [card_verdicts.SUPPRESS_WINDOW_HOURS] * 2)

    def test_past_verdicts_failure_stops_the_run_before_any_send(self):
        # AC5: a card that cannot read its own judged history must not ship — mirrors
        # test_approved_failure_stops_the_run_before_any_send for the other read the resolve
        # node depends on.
        stubs = Stubs()

        def dead_events(since_hours: int):
            raise OSError("events unreachable")

        collabs = card.Collaborators(
            fetch=_fetch,
            search=stubs.search,
            read_note=stubs.read_note,
            propose=stubs.propose,
            advice_written=lambda: [],
            send=self._send,
            handover=self._handover,
            resolve=stubs.resolve,
            approved=stubs.approved,
            record=stubs.record,
            active_projects=stubs.active_projects,
            past_verdicts=dead_events,
            lang="ko",
        )
        graph = two_step(collabs)
        with self.assertRaises(OSError):
            graph.invoke({}, {"configurable": {"thread_id": "test-card-dead-events"}})
        self.assertEqual(self.sends, [])
        self.assertEqual(stubs.records, [])

    def test_active_projects_are_dialed_and_shared_subjects_are_deduplicated(self):
        # Every fixture project answers identical registers (the _fetch stub ignores its
        # project argument), so the global subject dedup in merge_project_candidates means
        # only the first-called project is credited with any candidates.
        stubs = Stubs(active_project_names=["proj-x", "proj-y"], responses=[NOT_WORTH_JSON] * 8)
        graph = self._build(stubs)
        out = graph.invoke({}, {"configurable": {"thread_id": "test-multi-project"}})
        self.assertEqual(out["projects"], ["proj-x", "proj-y", ""])
        self.assertEqual(set(out["per_project_candidates"]), {"proj-x"})
        self.assertEqual(out["per_project_candidates"]["proj-x"], 5)

    def test_the_lane_keeps_judged_same_name_and_unsure_and_drops_the_rest(self):
        # 판정 세계의 새 계약: generic·판정 없음·보류는 카드에 오르지 않고, 같은 이름·못 가름
        # 만 오른다. 문에서는 상한(REPAIRS_SCAN_LIMIT)을 받아와 거른다 — 거른 뒤 3개가 안
        # 차도 실패가 아니다.
        groups = [
            {"subject": s, "variants": [s.replace("-", " "), s], "rows": 10 - i, "notes": 1}
            for i, s in enumerate(
                ["next-step", "main-page", "make-check", "kb-agent", "test-suite", "spark-connect", "re-work"]
            )
        ]
        judgments = {
            (s, (s.replace("-", " "), s)): cc.RepairJudgment(
                subject=s, variants=[s.replace("-", " "), s], verdict="same_name", reason="같은 이름"
            )
            for s in ("spark-connect", "re-work")
        } | {
            ("next-step", ("next step", "next-step")): cc.RepairJudgment(
                subject="next-step",
                variants=["next step", "next-step"],
                verdict="same_name",
                reason="같은 이름",
            ),
            ("main-page", ("main page", "main-page")): cc.RepairJudgment(
                subject="main-page", variants=["main page", "main-page"], verdict="unsure", reason="못 가름"
            ),
            ("make-check", ("make check", "make-check")): cc.RepairJudgment(
                subject="make-check",
                variants=["make check", "make-check"],
                verdict="generic",
                reason="흔한 말",
            ),
            # kb-agent · test-suite: 판정이 아직 없다 — 카드에 오르지 않는다.
        }
        for held, shown in (
            (set(), ["next-step", "main-page", "spark-connect"]),
            ({"next-step"}, ["main-page", "spark-connect", "re-work"]),
        ):
            stubs = Stubs(
                repairs_payload={"groups": groups, "total_groups": 5},
                held_repair_subjects=held,
                repair_judgment_items=judgments,
            )
            out = self._build(stubs).invoke({}, {"configurable": {"thread_id": f"test-held-{len(held)}"}})
            self.assertEqual(stubs.repairs_calls, [card_live.REPAIRS_SCAN_LIMIT])
            self.assertEqual([r.subject for r in out["repairs"]], shown)

    def test_a_hold_on_a_group_matches_by_fold_when_its_name_moves(self):
        # C-CARD-POLISH1 W7: the group is named by its most-used spelling, so a hold written
        # under the folded name (or the other way round) must still rest the group.
        groups = [
            {
                "subject": "Foodspring_Front",
                "variants": ["Foodspring_Front", "foodspring front"],
                "rows": 9,
                "notes": 2,
            }
        ]
        judgments = {
            ("Foodspring_Front", ("Foodspring_Front", "foodspring front")): cc.RepairJudgment(
                subject="Foodspring_Front",
                variants=["Foodspring_Front", "foodspring front"],
                verdict="same_name",
                reason="같은 서비스",
            )
        }
        for held, shown in (
            (set(), ["Foodspring_Front"]),
            ({"foodspring-front"}, []),
            ({"Foodspring_Front"}, []),
        ):
            stubs = Stubs(
                repairs_payload={"groups": groups, "total_groups": 1},
                held_repair_subjects=held,
                repair_judgment_items=judgments,
            )
            out = self._build(stubs).invoke({}, {"configurable": {"thread_id": f"test-fold-{sorted(held)}"}})
            self.assertEqual([r.subject for r in out["repairs"]], shown, held)

    def test_the_judgment_rides_the_row_it_belongs_to(self):
        stubs = Stubs(
            repairs_payload={"groups": REPAIR_GROUPS, "total_groups": 5},
            repair_judgment_items=REPAIR_JUDGMENTS,
        )
        out = self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-judgment-rides"}})
        (row,) = out["repairs"]
        self.assertIsNotNone(row.judgment)
        self.assertEqual(row.judgment.verdict, "same_name")
        self.assertEqual(row.judgment.reason, "같은 서비스를 가리키는 갈라진 철자")
        self.assertEqual(row.judgment.variants, ["foodspring front", "foodspring-front"])

    def test_the_posted_card_stays_inside_the_size_budget(self):
        long = "가" * 300
        reviews = [
            cc.ProposedVerdict(
                session_id=f"s{i}",
                note=f"/vault/wiki/wiki-{700 + i:04d}.md",
                kind="used",
                at=f"t-{i}",
                reason=long,
                note_title=long,
                work=long,
            )
            for i in range(7)
        ]
        built = card_view.build_blocks([], reviews=reviews, lang="ko")
        self.assertGreater(card_view.card_chars(built), card_view.CARD_CHARS_BUDGET)
        self._build(Stubs(proposed_items=reviews)).invoke({}, {"configurable": {"thread_id": "test-budget"}})
        self.assertLessEqual(card_view.card_chars(self.sends[-1]), card_view.CARD_CHARS_BUDGET)

    def _sample(self, i: int) -> cc.ProposedVerdict:
        return cc.ProposedVerdict(
            session_id=f"x{i}", note=f"/vault/wiki/wiki-{900 + i:04d}.md", kind="used", at=f"t-{i}"
        )

    def test_the_scoreline_and_samples_ride_the_card_and_each_shown_sample_is_recorded(self):
        samples = [self._sample(1), self._sample(2)]
        review = cc.ProposedVerdict(session_id="sr", note="/vault/wiki/wiki-0700.md", kind="used", at="t-0")
        stubs = Stubs(
            proposed_items=[review],
            score_reading=cc.ScoreReading(score=cc.Scored(agreed=2, compared=3), samples=samples),
        )
        self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-score"}})
        text = _blocks_text(self.sends[-1])
        self.assertIn("에이전트 판정 점검 · 아직 건수가 모자라요 (3/20)", text)
        self.assertIn("확인용 무작위 표본", text)
        self.assertEqual(stubs.score_calls[0][0], [review])
        shown = [fields for event, fields in stubs.records if event == "verdict_sample_shown"]
        self.assertEqual(
            shown,
            [
                {"session_id": s.session_id, "note": s.note, "proposed_kind": "used", "card_ts": CARD_TS}
                for s in samples
            ],
        )

    def test_shown_records_are_written_before_handover_and_proposal_records(self):
        stubs = Stubs(
            score_reading=cc.ScoreReading(score=cc.Scored(agreed=2, compared=3), samples=[self._sample(1)])
        )
        order: list[str] = []
        stubs.record = lambda event, fields: order.append(event)
        real_handover = self._handover
        self._handover = lambda *a: order.append("handover") or real_handover(*a)
        self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-shown-first"}})
        self.assertEqual(order[0], "verdict_sample_shown")
        self.assertLess(order.index("verdict_sample_shown"), order.index("handover"))

    def test_every_repair_and_review_row_on_the_card_leaves_one_card_row_before_anything_else(self):
        # the buttons carry only their action_id; the row's values live in card_row, written
        # right after the send so a press that comes at once can read them
        review = cc.ProposedVerdict(session_id="sr", note="/vault/wiki/wiki-0700.md", kind="used", at="t-0")
        stubs = Stubs(
            repairs_payload={"groups": REPAIR_GROUPS, "total_groups": 5},
            repair_judgment_items=REPAIR_JUDGMENTS,
            proposed_items=[review],
            score_reading=cc.ScoreReading(samples=[self._sample(1)]),
        )
        self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-card-row"}})
        names = [e for e, _ in stubs.records]
        self.assertEqual(names[:2], ["card_row", "card_row"])
        rows = [f for e, f in stubs.records if e == "card_row"]
        self.assertEqual(len(rows), 2)  # one repair + one review: advice and 표본 rows carry their own value
        n_advice = len([f for e, f in stubs.records if e == "card_proposal"])
        self.assertEqual(
            rows,
            [
                {
                    "card_ts": CARD_TS,
                    "idx": 0,
                    "lane": "repair",
                    "shown": True,
                    "value": {
                        "lane": "repair",
                        "subject": "foodspring-front",
                        "variants": ["foodspring front", "foodspring-front"],
                    },
                },
                {
                    "card_ts": CARD_TS,
                    "idx": 1 + n_advice,
                    "lane": "review",
                    "shown": True,
                    "value": {
                        "lane": "review",
                        "session": "sr",
                        "kind": "used",
                        "note": "wiki-0700",
                        "slot": "judge_reason",
                    },
                },
            ],
        )
        # and the card's buttons really carry none of it
        buttons = [el for b in self.sends[-1] if b["type"] == "actions" for el in b["elements"]]
        self.assertTrue(any(el["action_id"] == "card:0:comment" for el in buttons))
        self.assertTrue(all("value" not in el for el in buttons if el["action_id"].startswith("card:0:")))

    def test_a_card_with_no_repair_or_review_row_writes_no_card_row(self):
        stubs = Stubs()
        self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-no-card-row"}})
        self.assertNotIn("card_row", [e for e, _ in stubs.records])

    def test_every_row_the_card_left_out_leaves_one_whole_card_row_and_no_record_that_it_was_seen(self):
        # 4,500 chars leaves a row out of every lane: the repair, the third advice row (advice
        # gives way last), all three reviews, the second sample. Each is kept whole in card_row (shown False) so the
        # [더보기] page can draw it; "seen" records (card_proposal, verdict_sample_shown, the
        # handover's paths) exist only for what rode, so a row nobody opened is tomorrow's candidate.
        reviews = [
            cc.ProposedVerdict(
                session_id=f"sr{i}", note=f"/vault/wiki/wiki-07{i:02d}.md", kind="used", at=f"t-{i}"
            )
            for i in range(3)
        ]
        stubs = Stubs(
            repairs_payload={"groups": REPAIR_GROUPS, "total_groups": 5},
            repair_judgment_items=REPAIR_JUDGMENTS,
            proposed_items=reviews,
            score_reading=cc.ScoreReading(samples=[self._sample(1), self._sample(2)]),
        )
        with mock.patch.object(card_view, "CARD_CHARS_BUDGET", 4500):
            self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-left-out-rows"}})
        left = [f for e, f in stubs.records if e == "card_row" and f["shown"] is False]
        self.assertEqual(
            [(f["idx"], f["lane"]) for f in left],
            [(0, "repair"), (3, "advice"), (4, "review"), (5, "review"), (6, "review"), (8, "sample")],
        )
        self.assertEqual({f["card_ts"] for f in left}, {CARD_TS})
        self.assertTrue(all(f["detail"]["item"] and "total" in f["detail"] for f in left))
        self.assertEqual(
            [f["detail"]["item"]["session_id"] for f in left if f["lane"] in ("review", "sample")],
            ["sr0", "sr1", "sr2", self._sample(2).session_id],
        )
        shown_notes = EXPECTED_NOTES[:2]
        self.assertEqual(
            [f["note"] for e, f in stubs.records if e == "card_proposal"],
            shown_notes,
        )
        self.assertEqual(self.handovers[-1][2], shown_notes)
        seen = [f["session_id"] for e, f in stubs.records if e == "verdict_sample_shown"]
        self.assertEqual(seen, [self._sample(1).session_id])
        lines = [b["block_id"] for b in self.sends[-1] if b["type"] == "section" and "accessory" in b]
        self.assertEqual(
            lines, ["card:more:repair", "card:more:advice", "card:more:review", "card:more:sample"]
        )

    def test_a_failed_send_records_no_shown_sample(self):
        stubs = Stubs(
            score_reading=cc.ScoreReading(score=cc.Scored(agreed=2, compared=3), samples=[self._sample(1)])
        )

        def boom(blocks):
            raise RuntimeError("slack down")

        self._send = boom
        with self.assertRaises(RuntimeError):
            self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-send-fail"}})
        self.assertEqual(stubs.records, [])

    def test_an_over_budget_card_leaves_rows_out_keeps_the_samples_and_says_so_in_card_fit(self):
        long = "가" * 300
        reviews = [
            cc.ProposedVerdict(
                session_id=f"s{i}",
                note=f"/vault/wiki/wiki-{700 + i:04d}.md",
                kind="used",
                at=f"t-{i}",
                reason=long,
                note_title=long,
                work=long,
            )
            for i in range(5)
        ]
        stubs = Stubs(
            proposed_items=reviews,
            score_reading=cc.ScoreReading(score=cc.Scored(agreed=2, compared=3), samples=[self._sample(1)]),
        )
        self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-score-budget"}})
        text = _blocks_text(self.sends[-1])
        self.assertIn("에이전트 판정 점검", text)
        self.assertIn("확인용 무작위 표본", text)
        self.assertEqual(
            [f["note"] for e, f in stubs.records if e == "verdict_sample_shown"],
            ["/vault/wiki/wiki-0901.md"],
        )
        (fit,) = [f for e, f in stubs.records if e == "card_fit"]
        self.assertEqual(fit["card_ts"], CARD_TS)
        self.assertEqual(fit["chars"], card_view.card_chars(self.sends[-1]))
        self.assertLessEqual(fit["chars"], card_view.CARD_CHARS_BUDGET)
        self.assertEqual(fit["text_max"], card_view.REVIEW_TEXT_MAX)
        self.assertGreater(fit["left_out_advice"] + fit["left_out_repairs"] + fit["left_out_reviews"], 0)
        self.assertEqual((fit["samples_asked"], fit["samples_shown"]), (1, 1))

    def test_an_unread_tally_prints_as_unreadable_and_nobody_asked_prints_nothing(self):
        failed = Stubs(score_reading=cc.ScoreReading(score=cc.ScoreUnreadable(reason="boom")))
        self._build(failed).invoke({}, {"configurable": {"thread_id": "test-score-fail"}})
        self.assertIn("에이전트 판정 점검 · 못 읽었어요", _blocks_text(self.sends[-1]))
        self._build(Stubs()).invoke({}, {"configurable": {"thread_id": "test-score-none"}})
        self.assertNotIn("에이전트 판정 점검", _blocks_text(self.sends[-1]))

    def test_read_repairs_populates_state_once_and_a_dead_door_refuses_the_card(self):
        # AC4: the door's GET is called exactly once, its groups land in state, and a
        # 5xx/unreachable door — same principle as /approved — refuses the card outright.
        stubs = Stubs(
            repairs_payload={"groups": REPAIR_GROUPS, "total_groups": 5},
            merged_yesterday_rows=12,
            repair_judgment_items=REPAIR_JUDGMENTS,
        )
        graph = self._build(stubs)
        out = graph.invoke({}, {"configurable": {"thread_id": "test-read-repairs"}})
        self.assertEqual(stubs.repairs_calls, [card_live.REPAIRS_SCAN_LIMIT])
        self.assertEqual(out["repairs_total_groups"], 5)
        self.assertEqual(out["merged_yesterday_rows"], 12)
        self.assertEqual([r.subject for r in out["repairs"]], ["foodspring-front"])

        def dead_repairs(limit: int) -> dict:
            raise OSError("door unreachable")

        dead_stubs = Stubs()
        collabs = card.Collaborators(
            fetch=_fetch,
            search=dead_stubs.search,
            read_note=dead_stubs.read_note,
            propose=dead_stubs.propose,
            advice_written=lambda: [],
            send=self._send,
            handover=self._handover,
            resolve=dead_stubs.resolve,
            approved=dead_stubs.approved,
            record=dead_stubs.record,
            active_projects=dead_stubs.active_projects,
            past_verdicts=dead_stubs.past_verdicts,
            lang="ko",
            repairs=dead_repairs,
            merged_yesterday=dead_stubs.merged_yesterday,
        )
        graph = two_step(collabs)
        sends_before = len(self.sends)
        with self.assertRaises(OSError):
            graph.invoke({}, {"configurable": {"thread_id": "test-read-repairs-dead"}})
        self.assertEqual(len(self.sends), sends_before)


class SkipStubs(Stubs):
    """Stubs over the three-subject skip world — search answers from SKIP_HITS."""

    def search(self, subject: str) -> list[dict]:
        self.search_calls.append(subject)
        return SKIP_HITS.get(subject, [])


class RestingNoteSkipTests(unittest.TestCase):
    """advise's pre-skip: a candidate whose note is resting must not cost a search or a
    model call — recurrences carry their own path, everything else resolves through the
    door, and an unresolvable subject is never skipped on this rule (today's behaviour)."""

    def setUp(self):
        self.sends = []

    def _build(self, stubs: Stubs):
        collabs = card.Collaborators(
            fetch=lambda path, project="": SKIP_FETCH_DATA[path],
            search=stubs.search,
            read_note=stubs.read_note,
            propose=stubs.propose,
            advice_written=lambda: [],
            send=lambda blocks: (self.sends.append(blocks), cc.PostedCard(channel=CARD_CH, ts=CARD_TS))[1],
            handover=lambda session, at, paths: {},
            resolve=stubs.resolve,
            approved=stubs.approved,
            record=stubs.record,
            active_projects=stubs.active_projects,
            past_verdicts=stubs.past_verdicts,
            lang="ko",
            repairs=stubs.repairs,
            merged_yesterday=stubs.merged_yesterday,
            proposed=stubs.proposed,
        )
        return two_step(collabs)

    def _stubs(self, **kwargs) -> SkipStubs:
        stubs = SkipStubs(resolutions=SKIP_RESOLUTIONS, approved=[], **kwargs)

        def propose(prompt: str) -> str:
            if aw.is_revise_prompt(prompt):
                return _echo_revision(prompt)
            stubs.propose_calls.append(prompt)
            return _approve_everything(prompt)

        stubs.propose = propose
        return stubs

    def test_resting_notes_are_skipped_before_any_model_call(self):
        # alpha's note is 해/빼-judged within 7 days, beta's shown-but-unanswered within
        # 사흘 — both are skipped, the model is asked only about gamma.
        now = datetime.now(UTC)
        stubs = self._stubs(
            past_verdict_pairs=[
                cc.PastVerdictPair(
                    note="/vault/wiki/note-alpha.md",
                    evidence_note="/vault/wiki/note-alpha.md",
                    evidence_line=2,
                    choice="drop",
                    at=now.isoformat(),
                )
            ],
            past_unanswered_pairs=[
                cc.PastUnansweredPair(
                    note="/vault/wiki/note-beta.md",
                    evidence_note="/vault/wiki/note-beta.md",
                    evidence_line=2,
                    at=now.isoformat(),
                )
            ],
        )
        out = self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-rest-skip"}})
        self.assertEqual(len(stubs.propose_calls), 1)
        self.assertIn("gamma_subj", stubs.propose_calls[0])
        self.assertEqual([p.note for p in out["proposals"]], ["/vault/wiki/note-gamma.md"])
        self.assertEqual(out["advise_stats"].skipped_resting, 2)
        # one read per cron run: the advice step's, then the card's own
        self.assertEqual(stubs.past_verdicts_calls, [card_verdicts.SUPPRESS_WINDOW_HOURS] * 2)

    def test_a_deferred_note_is_not_skipped(self):
        # 미뤄 판정이 있는 노트는 쉬지 않는다 — alpha 는 그대로 호출된다.
        now = datetime.now(UTC)
        stubs = self._stubs(
            past_verdict_pairs=[
                cc.PastVerdictPair(
                    note="/vault/wiki/note-alpha.md",
                    evidence_note="/vault/wiki/note-alpha.md",
                    evidence_line=2,
                    choice="defer",
                    at=now.isoformat(),
                )
            ]
        )
        out = self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-rest-defer"}})
        self.assertEqual(len(stubs.propose_calls), 3)
        self.assertIn("alpha_subj", stubs.propose_calls[0])
        self.assertEqual(out["advise_stats"].skipped_resting, 0)
        self.assertEqual(len(out["proposals"]), 3)

    def test_an_unanswered_pair_older_than_the_rest_window_is_not_skipped(self):
        # 사흘을 넘긴 무응답 짝은 쉬는 것이 아니다 — alpha 는 그대로 호출된다.
        at = (datetime.now(UTC) - timedelta(hours=card_verdicts.REST_HOURS + 1)).isoformat()
        stubs = self._stubs(
            past_unanswered_pairs=[
                cc.PastUnansweredPair(
                    note="/vault/wiki/note-alpha.md",
                    evidence_note="/vault/wiki/note-alpha.md",
                    evidence_line=2,
                    at=at,
                )
            ]
        )
        out = self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-rest-old"}})
        self.assertEqual(len(stubs.propose_calls), 3)
        self.assertIn("alpha_subj", stubs.propose_calls[0])
        self.assertEqual(out["advise_stats"].skipped_resting, 0)
        self.assertEqual(len(out["proposals"]), 3)


# The sufficiency world: one recurrence candidate whose path search would answer unrelated
# notes; the note's own text sits behind read_note, with a frontmatter title the card may
# search on for at most two more hits.
RECUR_PATH = "/vault/wiki/wiki-0697.md"
RECUR_TEXT = (
    "---\nid: wiki-0697\ntitle: relay sync\n---\n"
    "relay sync recurred three times this week and nobody wrote it down\n"
)
RECUR_QUOTE = "relay sync recurred three times this week and nobody wrote it down"
TITLE_HIT = {
    "source_path": "/vault/wiki/wiki-0536.md",
    "snippet": "older relay sync incident",
    "claims": [],
}
PATH_SEARCH_HITS = [
    {"source_path": "/vault/wiki/wiki-0862.md", "snippet": "unrelated", "claims": []},
    {"source_path": "/vault/wiki/wiki-0896.md", "snippet": "unrelated", "claims": []},
]
SUFFICIENCY_FETCH_DATA = {
    "/decisions": {"answer": "No decisions recorded yet.", "sources": [], "items": []},
    "/next_actions": {"answer": "next: none", "sources": []},
    "/risks": {"answer": "risk: none", "sources": []},
    "/stalled": {"answer": "stalled: none", "sources": []},
    "/recurrences": {
        "rows": [
            {
                "newer": {
                    "source_path": "/vault/wiki/wiki-0697.md",
                    "subject": "relay sync",
                    "predicate": "incident",
                    "value": "relay sync recurred",
                },
                "older": [],
            }
        ],
        "days": 30,
        "max_distance": 0.2,
        "min_days_apart": 3,
    },
}


# The topic-sufficiency world: one risks candidate resolving to note-risk, whose search
# answers three other notes. build_advice_prompt keeps hits[:3], so an own note riding
# last would fall off the prompt entirely — the test below pins it first.
TOPIC_SUBJECT = "risk_subj"
TOPIC_RISK_NOTE = "/vault/wiki/note-risk.md"
TOPIC_RISK_QUOTE = "리스크 노트 본문에서 인용할 수 있는 근거 줄입니다"
TOPIC_RISK_TEXT = f"머리말\n{TOPIC_RISK_QUOTE}\n끝"
TOPIC_OTHER_HITS = [
    {"source_path": "/vault/wiki/note-a.md", "snippet": "첫 번째 다른 노트의 스니펫", "claims": []},
    {"source_path": "/vault/wiki/note-b.md", "snippet": "두 번째 다른 노트의 스니펫", "claims": []},
    {"source_path": "/vault/wiki/note-c.md", "snippet": "세 번째 다른 노트의 스니펫", "claims": []},
]
TOPIC_NOTE_TEXTS = {
    TOPIC_RISK_NOTE: TOPIC_RISK_TEXT,
    "/vault/wiki/note-a.md": "머리말\n첫 번째 다른 노트의 본문입니다\n끝",
    "/vault/wiki/note-b.md": "머리말\n두 번째 다른 노트의 본문입니다\n끝",
    "/vault/wiki/note-c.md": "머리말\n세 번째 다른 노트의 본문입니다\n끝",
}
TOPIC_FETCH_DATA = {
    "/decisions": {"answer": "No decisions recorded yet.", "sources": [], "items": []},
    "/next_actions": {"answer": "next: none", "sources": []},
    "/risks": {"answer": "risk: 하나", "sources": [TOPIC_SUBJECT]},
    "/stalled": {"answer": "stalled: none", "sources": []},
    "/recurrences": {"rows": [], "days": 30, "max_distance": 0.2, "min_days_apart": 3},
}


class SufficiencyStubs(Stubs):
    """Records read_note; the path search stands for the live defect (unrelated answers)."""

    def __init__(self, note_texts: dict[str, str], resolutions: dict[str, str] | None = None):
        super().__init__(approved=[], resolutions=resolutions if resolutions is not None else RESOLUTIONS)
        self.note_texts = note_texts
        self.read_note_calls: list[str] = []

    def search(self, subject: str) -> list[dict]:
        self.search_calls.append(subject)
        if subject == "relay sync":
            return [dict(TITLE_HIT)]
        if subject in SKIP_HITS:
            return [dict(h) for h in SKIP_HITS[subject]]
        return [dict(h) for h in PATH_SEARCH_HITS]

    def read_note(self, note: str) -> str | None:
        self.read_note_calls.append(note)
        return self.note_texts.get(note)

    def propose(self, prompt: str) -> str:
        if aw.is_revise_prompt(prompt):
            self.revise_calls.append(prompt)
            return _echo_revision(prompt)
        self.propose_calls.append(prompt)
        if "wiki-0697" in prompt:
            return _advice_json(
                "recurrence bottleneck sentence",
                "recurrence today-do sentence",
                RECUR_PATH,
                RECUR_QUOTE,
            )
        return NOT_WORTH_JSON


class SufficiencyTests(unittest.TestCase):
    """The card checks it retrieved the candidate's own note before asking the model. A
    recurrence subject is a note path whose path search answers unrelated notes only —
    the card must skip it, read the note itself, and put its text first in the prompt's
    hits. A topic subject already carrying its own note costs no extra read; an unreadable
    own note and an unresolved subject are recorded reasons, never guesses."""

    def setUp(self):
        self.sends = []

    def _build(self, fetch_data, stubs):
        collabs = card.Collaborators(
            fetch=lambda path, project="": fetch_data[path],
            search=stubs.search,
            read_note=stubs.read_note,
            propose=stubs.propose,
            advice_written=lambda: [],
            send=lambda blocks: (self.sends.append(blocks), cc.PostedCard(channel=CARD_CH, ts=CARD_TS))[1],
            handover=lambda session, at, paths: {},
            resolve=stubs.resolve,
            approved=stubs.approved,
            record=stubs.record,
            active_projects=stubs.active_projects,
            past_verdicts=stubs.past_verdicts,
            lang="ko",
            repairs=stubs.repairs,
            merged_yesterday=stubs.merged_yesterday,
            proposed=stubs.proposed,
        )
        return two_step(collabs)

    def test_a_recurrence_candidate_is_grounded_on_its_own_note(self):
        # The path search would answer unrelated notes (PATH_SEARCH_HITS). The card skips
        # it, reads the candidate note itself, puts its body first in the prompt, and the
        # frontmatter-title search adds the one related hit beside it — the quote
        # verifies against the note's own text and the proposal ships.
        stubs = SufficiencyStubs(
            {RECUR_PATH: RECUR_TEXT, "/vault/wiki/wiki-0536.md": NOTE_TEXTS["/vault/wiki/wiki-0536.md"]}
        )
        out = self._build(SUFFICIENCY_FETCH_DATA, stubs).invoke(
            {}, {"configurable": {"thread_id": "test-sufficient-recur"}}
        )
        self.assertEqual([p.note for p in out["proposals"]], [RECUR_PATH])
        prompt = stubs.propose_calls[0]
        self.assertIn("relay sync recurred three times this week", prompt)
        self.assertIn("older relay sync incident", prompt)
        note_line = "노트 경로: "
        self.assertLess(prompt.index(note_line + RECUR_PATH), prompt.index("wiki-0536"))
        self.assertEqual(stubs.search_calls, ["relay sync"])  # the path search is never asked
        self.assertEqual(stubs.read_note_calls, [RECUR_PATH, "/vault/wiki/wiki-0536.md"])
        evidence = out["proposals"][0].evidence[0]
        self.assertEqual((evidence.note, evidence.line), (RECUR_PATH, 5))
        stats = out["advise_stats"]
        self.assertEqual(stats.refetched_own_note, 1)
        self.assertEqual(stats.sufficiency_reasons, [])

    def test_a_topic_candidate_carrying_its_own_note_costs_no_refetch(self):
        stubs = SufficiencyStubs(dict(NOTE_TEXTS), resolutions=SKIP_RESOLUTIONS)
        stubs.propose = lambda prompt: (stubs.propose_calls.append(prompt), _approve_everything(prompt))[1]
        out = self._build(SKIP_FETCH_DATA, stubs).invoke(
            {}, {"configurable": {"thread_id": "test-sufficient-topic"}}
        )
        self.assertEqual(len(out["proposals"]), 3)
        stats = out["advise_stats"]
        self.assertEqual(stats.refetched_own_note, 0)
        self.assertEqual(stats.sufficiency_reasons, [])
        self.assertEqual(stubs.search_calls, ["alpha_subj", "beta_subj", "gamma_subj"])
        self.assertEqual(
            sorted(stubs.read_note_calls),
            ["/vault/wiki/note-alpha.md", "/vault/wiki/note-beta.md", "/vault/wiki/note-gamma.md"],
        )

    def test_an_unreadable_own_note_records_the_reason_and_carries_on(self):
        # Nothing is readable, the candidate's own note included: no crash, the reason
        # lands in advise_stats, and the quote cannot verify without the body — the
        # live rejection, as a value.
        stubs = SufficiencyStubs({})
        out = self._build(SUFFICIENCY_FETCH_DATA, stubs).invoke(
            {}, {"configurable": {"thread_id": "test-sufficient-blind"}}
        )
        self.assertEqual(out["proposals"], [])
        stats = out["advise_stats"]
        self.assertEqual(stats.refetched_own_note, 0)
        self.assertEqual(stats.ungrounded, 1)
        self.assertEqual(len(stats.sufficiency_reasons), 1)
        self.assertIn(RECUR_PATH, stats.sufficiency_reasons[0])
        self.assertEqual(stubs.search_calls, [])
        self.assertEqual(stubs.read_note_calls, [RECUR_PATH])  # one try, no retry

    def test_an_unresolved_subject_abstains_with_a_reason_instead_of_guessing(self):
        stubs = SufficiencyStubs(
            {k: NOTE_TEXTS[k] for k in ("/vault/wiki/note-beta.md", "/vault/wiki/note-gamma.md")},
            resolutions={"beta_subj": "/vault/wiki/note-beta.md", "gamma_subj": "/vault/wiki/note-gamma.md"},
        )
        stubs.propose = lambda prompt: (stubs.propose_calls.append(prompt), _approve_everything(prompt))[1]
        out = self._build(SKIP_FETCH_DATA, stubs).invoke(
            {}, {"configurable": {"thread_id": "test-sufficient-unknown"}}
        )
        self.assertEqual(
            [p.note for p in out["proposals"]],
            ["/vault/wiki/note-beta.md", "/vault/wiki/note-gamma.md"],
        )
        stats = out["advise_stats"]
        self.assertEqual(stats.refetched_own_note, 0)
        self.assertEqual(len(stats.sufficiency_reasons), 1)
        self.assertIn("unresolved", stats.sufficiency_reasons[0])
        # alpha's note was read once as an ordinary hit, never refetched.
        self.assertEqual(stubs.read_note_calls.count("/vault/wiki/note-alpha.md"), 1)


class TopicSufficiencyStubs(SufficiencyStubs):
    """The topic world: /search answers three notes, none of them the candidate's own."""

    def search(self, subject: str) -> list[dict]:
        self.search_calls.append(subject)
        return [dict(h) for h in TOPIC_OTHER_HITS]

    def propose(self, prompt: str) -> str:
        if aw.is_revise_prompt(prompt):
            self.revise_calls.append(prompt)
            return _echo_revision(prompt)
        self.propose_calls.append(prompt)
        if TOPIC_SUBJECT in prompt:
            return _advice_json(
                "리스크 병목 한 문장 열자 이상입니다",
                "리스크 오늘 할 일 열자 이상입니다",
                TOPIC_RISK_NOTE,
                TOPIC_RISK_QUOTE,
            )
        return NOT_WORTH_JSON


class OwnNoteFirstTests(unittest.TestCase):
    """A topic candidate whose own note is missing from the search hits costs one read_note,
    and the refetched note must ride FIRST in the prompt's hits — build_advice_prompt keeps
    only hits[:3], so an own note appended last would fall off the prompt unseen. The quote
    from it must still verify, or the proposal cannot ship."""

    def setUp(self):
        self.sends = []

    def _build(self, stubs):
        collabs = card.Collaborators(
            fetch=lambda path, project="": TOPIC_FETCH_DATA[path],
            search=stubs.search,
            read_note=stubs.read_note,
            propose=stubs.propose,
            advice_written=lambda: [],
            send=lambda blocks: (self.sends.append(blocks), cc.PostedCard(channel=CARD_CH, ts=CARD_TS))[1],
            handover=lambda session, at, paths: {},
            resolve=stubs.resolve,
            approved=stubs.approved,
            record=stubs.record,
            active_projects=stubs.active_projects,
            past_verdicts=stubs.past_verdicts,
            lang="ko",
            repairs=stubs.repairs,
            merged_yesterday=stubs.merged_yesterday,
            proposed=stubs.proposed,
        )
        return two_step(collabs)

    def test_a_topic_candidates_refetched_own_note_rides_first_past_three_other_hits(self):
        stubs = TopicSufficiencyStubs(TOPIC_NOTE_TEXTS, resolutions={TOPIC_SUBJECT: TOPIC_RISK_NOTE})
        out = self._build(stubs).invoke({}, {"configurable": {"thread_id": "test-own-note-first"}})
        self.assertEqual([p.note for p in out["proposals"]], [TOPIC_RISK_NOTE])
        prompt = stubs.propose_calls[0]
        self.assertIn(TOPIC_RISK_QUOTE, prompt)
        own_at = prompt.index(TOPIC_RISK_QUOTE)
        for hit in TOPIC_OTHER_HITS[:2]:  # hits[:3] keeps the own note plus the first two
            self.assertLess(own_at, prompt.index(hit["snippet"]))
        evidence = out["proposals"][0].evidence[0]
        self.assertEqual((evidence.note, evidence.line), (TOPIC_RISK_NOTE, 2))
        stats = out["advise_stats"]
        self.assertEqual(stats.refetched_own_note, 1)
        self.assertEqual(stats.sufficiency_reasons, [])
        self.assertEqual(stubs.search_calls, [TOPIC_SUBJECT])
        self.assertEqual(
            stubs.read_note_calls,
            [TOPIC_RISK_NOTE] + [h["source_path"] for h in TOPIC_OTHER_HITS],
        )


class DryRunWiringTests(unittest.TestCase):
    """AC5: CARD_DRY_RUN must run the graph with the dry collaborators — never the live Slack
    send, the live handover, or the live event log. A mutant that wired `_run_dry`'s
    Collaborators to `send=_env_send, handover=card_live._live_handover` survived all existing
    tests because nothing exercised `_run_dry` directly; this drives it end to end with every
    live network/model seam stubbed and asserts which functions were actually called."""

    def test_dry_run_never_calls_live_send_handover_or_record(self):
        calls = {"live_send": 0, "live_handover": 0, "live_record": 0}
        dry_calls = {"send": 0, "handover": 0, "record": 0}

        def fake_env_send(blocks):
            calls["live_send"] += 1
            raise AssertionError("dry run must not call the live Slack send")

        def fake_live_handover(session, at, paths):
            calls["live_handover"] += 1
            raise AssertionError("dry run must not call the live handover")

        def fake_live_record(event, fields):
            calls["live_record"] += 1
            raise AssertionError("dry run must not call the live event log")

        real_dry_send, real_dry_handover, real_dry_record = (
            card._dry_send,
            card._dry_handover,
            card._dry_record,
        )

        def counting_dry_send(blocks):
            dry_calls["send"] += 1
            return real_dry_send(blocks)

        def counting_dry_handover(session, at, paths):
            dry_calls["handover"] += 1
            return real_dry_handover(session, at, paths)

        def counting_dry_record(event, fields):
            dry_calls["record"] += 1
            return real_dry_record(event, fields)

        stubs = Stubs(responses=[NOT_WORTH_JSON] * 8)
        buf = io.StringIO()

        patches = [
            mock.patch.object(card, "_env_send", side_effect=fake_env_send),
            mock.patch.object(card_live, "_live_handover", side_effect=fake_live_handover),
            mock.patch.object(card_live, "_live_record", side_effect=fake_live_record),
            mock.patch.object(card, "_dry_send", side_effect=counting_dry_send),
            mock.patch.object(card, "_dry_handover", side_effect=counting_dry_handover),
            mock.patch.object(card, "_dry_record", side_effect=counting_dry_record),
            mock.patch.object(card_live, "_live_fetch", side_effect=_fetch),
            mock.patch.object(card_live, "_live_search", side_effect=stubs.search),
            mock.patch.object(card_live, "_live_read_note", side_effect=stubs.read_note),
            mock.patch.object(card_live, "_live_resolve", side_effect=stubs.resolve),
            mock.patch.object(card_live, "_live_approved", side_effect=stubs.approved),
            mock.patch.object(card_live, "_live_active_projects", side_effect=stubs.active_projects),
            mock.patch.object(card_live, "_live_past_verdicts", side_effect=stubs.past_verdicts),
            mock.patch.object(card_live, "_live_proposed", side_effect=stubs.proposed),
            mock.patch.object(card_live, "_live_score", side_effect=stubs.score),
            mock.patch.object(
                card_live, "_live_repairs", side_effect=lambda limit: {"groups": [], "total_groups": 0}
            ),
            mock.patch.object(card_live, "_live_merged_yesterday", side_effect=lambda: None),
            mock.patch.object(
                card_live,
                "_live_concept_repairs",
                side_effect=lambda limit: {"groups": [], "total_groups": 0},
            ),
            mock.patch.object(card_live, "_live_repair_judgments", side_effect=lambda: {}),
            mock.patch.object(card_live, "_held_repair_subjects", side_effect=set),
            mock.patch.object(card, "make_propose", return_value=stubs.propose),
        ]
        with contextlib.ExitStack() as stack:
            for patch in patches:
                stack.enter_context(patch)
            stack.enter_context(contextlib.redirect_stdout(buf))
            rc = card._run_dry()

        self.assertEqual(rc, 0)
        self.assertEqual(calls, {"live_send": 0, "live_handover": 0, "live_record": 0})
        self.assertEqual(dry_calls["send"], 1)
        self.assertEqual(dry_calls["handover"], 1)
        self.assertEqual(dry_calls["record"], 2)  # PAST_APPROVED is non-empty → confirmation + card_fit

        # AC5 telemetry: the dry-run JSON also carries the counters the contract asks the
        # executor to be able to quote back.
        payload = json.loads(buf.getvalue())
        self.assertEqual(payload["calls"], 5)
        self.assertEqual(payload["proposals_passed"], 0)
        self.assertEqual(payload["not_worth"], 5)
        self.assertEqual(payload["ungrounded"], 0)
        self.assertEqual(len(payload["not_worth_reasons"]), 5)


class RenderOnlyTests(unittest.TestCase):
    """CARD_RENDER_ONLY draws a card and writes nothing: every write seam (Slack send, handover,
    event log, the engine sink) and every measured read (/search, the model) raises if reached."""

    PROPOSAL = cc.Proposal(
        subject="f64_risk",
        note="/vault/wiki/wiki-0900.md",
        register="risks",
        bottleneck="이미 올라간 병목 설명 열자 이상",
        advice="이미 올라간 오늘 할 일 열자 이상",
        evidence=[
            cc.Evidence(note="/vault/wiki/wiki-0900.md", quote="근거 인용문 열두자 이상입니다", line=2)
        ],
    )

    def _run(self, posted):
        def forbidden(name):
            return mock.patch.object(card_live, name, side_effect=AssertionError(f"{name} reached"))

        stubs = Stubs()
        buf = io.StringIO()
        patches = [
            forbidden("_live_search"),
            forbidden("_live_record"),
            forbidden("_live_handover"),
            mock.patch.object(card, "_env_send", side_effect=AssertionError("Slack send reached")),
            mock.patch.object(card, "make_propose", side_effect=AssertionError("model reached")),
            mock.patch.object(card.boring_config, "note_lang", return_value="ko"),
            mock.patch.object(
                card.event_log, "append_event", side_effect=AssertionError("event sink reached")
            ),
            mock.patch.object(card_live, "_live_fetch", side_effect=_fetch),
            mock.patch.object(card_live, "_live_read_note", side_effect=stubs.read_note),
            mock.patch.object(card_live, "_live_resolve", side_effect=stubs.resolve),
            mock.patch.object(card_live, "_live_approved", side_effect=stubs.approved),
            mock.patch.object(card_live, "_live_active_projects", side_effect=stubs.active_projects),
            mock.patch.object(card_live, "_live_past_verdicts", side_effect=stubs.past_verdicts),
            mock.patch.object(card_live, "_live_proposed", side_effect=stubs.proposed),
            mock.patch.object(card_live, "_live_score", side_effect=stubs.score),
            mock.patch.object(
                card_live, "_live_repairs", side_effect=lambda limit: {"groups": [], "total_groups": 0}
            ),
            mock.patch.object(card_live, "_live_merged_yesterday", side_effect=lambda: None),
            mock.patch.object(
                card_live,
                "_live_concept_repairs",
                side_effect=lambda limit: {"groups": [], "total_groups": 0},
            ),
            mock.patch.object(card_live, "_live_repair_judgments", side_effect=lambda: {}),
            mock.patch.object(card_live, "_held_repair_subjects", side_effect=set),
            mock.patch.object(card_live, "_live_posted_proposals", side_effect=lambda: posted),
        ]
        with contextlib.ExitStack() as stack:
            for patch in patches:
                stack.enter_context(patch)
            stack.enter_context(contextlib.redirect_stdout(buf))
            rc = card._run_render_only()
        return rc, json.loads(buf.getvalue())

    def test_it_prints_the_card_and_its_size_with_the_posted_advice_and_touches_no_write_seam(self):
        rc, out = self._run([self.PROPOSAL])
        self.assertEqual(rc, 0)
        self.assertEqual(out["card_chars"], card_view.card_chars(out["blocks"]))
        self.assertIn("이미 올라간 오늘 할 일 열자 이상", _blocks_text(out["blocks"]))
        self.assertEqual(out["fit"]["chars"], out["card_chars"])

    def test_posted_proposals_are_todays_newest_card_in_idx_order(self):
        now = datetime.now(UTC)

        def event(card_ts, idx, subject, at):
            attrs = {
                **card_verdicts.proposal_event_fields(
                    self.PROPOSAL.model_copy(update={"subject": subject}), "ko", card_ts, idx
                ),
                "ts": at.isoformat(),
            }
            return {"observed_at": at.isoformat(), "attributes": attrs}

        entries = [
            event("old", 0, "어제 카드", now - timedelta(days=2)),
            event("new", 4, "둘째", now),
            event("new", 3, "첫째", now),
        ]
        with mock.patch.object(card_live, "_live_events", return_value=entries):
            self.assertEqual([p.subject for p in card_live._live_posted_proposals()], ["첫째", "둘째"])
        with mock.patch.object(card_live, "_live_events", return_value=entries[:1]):
            self.assertEqual(card_live._live_posted_proposals(), [])

    def test_no_posted_card_today_means_an_empty_advice_lane_not_a_model_call(self):
        rc, out = self._run([])
        self.assertEqual(rc, 0)
        self.assertNotIn("이미 올라간", _blocks_text(out["blocks"]))
        self.assertEqual(out["blocks"][0]["text"]["text"], "☀️ 오늘 제안 0")


class LiveFetchTests(unittest.TestCase):
    """M1: _live_fetch must send `project` in the POST body — a mutant that calls
    `request("POST", path, {})` (project dropped) makes the whole project axis silently
    degrade to identical unfiltered reads. Patches DrudgeClient.request itself, not
    _live_fetch, so it observes exactly what goes over the wire."""

    def test_project_is_always_sent_in_the_post_body(self):
        from ohmyboring.result import Ok

        calls: list[tuple[str, str, dict]] = []

        def fake_request(self, method, path, payload=None, timeout=None):
            calls.append((method, path, payload))
            return Ok({"rows": []} if path == "/recurrences" else {"answer": "", "sources": []})

        with mock.patch.object(card_live.DrudgeClient, "request", fake_request):
            card_live._live_fetch("/risks", "proj-a")
            card_live._live_fetch("/recurrences", "")
        self.assertIn(("POST", "/risks", {"project": "proj-a"}), calls)
        self.assertIn(("POST", "/recurrences", {"project": ""}), calls)


class EnvSendTests(unittest.TestCase):
    """_env_send passes a non-empty top-level text (Slack's push/notification fallback),
    read from the card's own first block rather than rebuilt."""

    def test_env_send_passes_the_header_text_as_top_level_text(self):
        env = mock.patch.dict(os.environ, {"SLACK_BOT_TOKEN": "tok", "SLACK_CARD_CHANNEL": CARD_CH})
        web = mock.MagicMock()
        web.chat_postMessage.return_value = {"ts": CARD_TS}
        blocks = [{"type": "header", "text": {"type": "plain_text", "text": "오늘의 카드 3"}}]
        with env, mock.patch("slack_sdk.web.WebClient", return_value=web):
            card._env_send(blocks)
        self.assertEqual(web.chat_postMessage.call_args.kwargs["text"], "오늘의 카드 3")


class LiveConsumptionTests(unittest.TestCase):
    """The card button's verdict is the owner's own judgement. _live_consumption must send
    judge="owner" on every consumption payload, with the owner token beside it — the engine
    refuses an owner judge that arrives without one."""

    def test_button_verdict_carries_judge_owner_and_the_token(self):
        calls: list[tuple[str, str, dict, dict]] = []

        class _Resp(io.BytesIO):
            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

        def fake_urlopen(req, timeout=None):
            payload = json.loads(req.data)
            calls.append((req.get_method(), req.full_url, payload, dict(req.header_items())))
            return _Resp(
                json.dumps(
                    {
                        "session": payload["session_id"],
                        "used": 1,
                        "contested": 0,
                        "supersedes": 0,
                        "unknown": 0,
                    }
                ).encode()
            )

        with (
            mock.patch.dict(os.environ, {"BORING_OWNER_TOKEN": "tok-owner"}),
            mock.patch("urllib.request.urlopen", fake_urlopen),
        ):
            card_live._live_consumption("sess-1", "used", ["/vault/wiki/wiki-0001.md"])
            card_live._live_consumption("sess-1", "contested", ["/vault/wiki/wiki-0002.md"])
        (method, url, used_payload, used_headers) = calls[0]
        self.assertEqual(method, "POST")
        self.assertTrue(url.endswith("/consumption"))
        self.assertEqual(used_payload["judge"], "owner")
        self.assertEqual(used_payload["used"], ["/vault/wiki/wiki-0001.md"])
        self.assertNotIn("verdict", used_payload)
        self.assertEqual(used_headers.get("X-boring-owner-token"), "tok-owner")
        (_, _, contested_payload, contested_headers) = calls[1]
        self.assertEqual(contested_payload["judge"], "owner")
        self.assertEqual(contested_payload["contested"], ["/vault/wiki/wiki-0002.md"])
        self.assertEqual(contested_headers.get("X-boring-owner-token"), "tok-owner")


class LiveExecuteRepairTests(unittest.TestCase):
    """F2 (2026-09-22): the door's own 502 (sync failed, but delete+update already
    committed) must become a RepairFailed value carrying those committed counts — never an
    exception: the plugin's fold returns the value to a handler that logs one line, and a
    failed merge must not take the morning card down with it."""

    def test_engine_502_becomes_a_repairfailed_value_with_the_committed_counts(self):
        body = json.dumps(
            {
                "subject": "foodspring-front",
                "deleted_rows": 5,
                "reread_notes": 2,
                "remaining_variants": None,
                "sync": {"error": "engine unreachable: connection refused"},
            }
        ).encode()

        def fake_urlopen(req, timeout=None):
            import urllib.error

            raise urllib.error.HTTPError(req.full_url, 502, "Bad Gateway", {}, io.BytesIO(body))

        with (
            mock.patch.dict(os.environ, {"BORING_DOOR_URL": "http://door.invalid"}),
            mock.patch("urllib.request.urlopen", side_effect=fake_urlopen),
        ):
            result = card_live._live_execute_repair("foodspring-front")

        self.assertIsInstance(result, cc.RepairFailed)
        self.assertEqual(result.deleted_rows, 5)
        self.assertEqual(result.reread_notes, 2)
        self.assertEqual(result.reason, "engine unreachable: connection refused")

    def test_timeout_becomes_a_repairunanswered_value_with_no_counts(self):
        def fake_urlopen(req, timeout=None):
            raise TimeoutError("timed out")

        with (
            mock.patch.dict(os.environ, {"BORING_DOOR_URL": "http://door.invalid"}),
            mock.patch("urllib.request.urlopen", side_effect=fake_urlopen),
        ):
            result = card_live._live_execute_repair("foodspring-front")

        self.assertIsInstance(result, cc.RepairUnanswered)
        self.assertIn("door unreachable", result.reason)
        self.assertFalse(hasattr(result, "deleted_rows"))

    def test_engine_502_without_json_becomes_a_repairunanswered_value(self):
        def fake_urlopen(req, timeout=None):
            import urllib.error

            raise urllib.error.HTTPError(req.full_url, 502, "Bad Gateway", {}, io.BytesIO(b"Bad Gateway"))

        with (
            mock.patch.dict(os.environ, {"BORING_DOOR_URL": "http://door.invalid"}),
            mock.patch("urllib.request.urlopen", side_effect=fake_urlopen),
        ):
            result = card_live._live_execute_repair("foodspring-front")

        self.assertIsInstance(result, cc.RepairUnanswered)
        self.assertIn("door answered 502", result.reason)
        self.assertFalse(hasattr(result, "deleted_rows"))

    @staticmethod
    def _post(env: dict, answer: dict):
        seen: list = []

        def fake_urlopen(req, timeout=None):
            seen.append(req)
            return io.BytesIO(json.dumps(answer).encode())

        with (
            mock.patch.dict(os.environ, {"BORING_DOOR_URL": "http://door.invalid"}),
            mock.patch("urllib.request.urlopen", side_effect=fake_urlopen),
        ):
            os.environ.pop("BORING_OWNER_TOKEN", None)
            os.environ.update(env)
            result = card_live._live_execute_repair("foodspring-front")
        return result, seen[0]

    def test_the_merge_button_carries_the_owner_token_and_shows_what_the_door_held(self):
        answer = {"deleted_rows": 5, "reread_notes": 2, "owner_held": ["/vault/wiki/wiki-0001.md"]}
        result, req = self._post({"BORING_OWNER_TOKEN": "tok-owner"}, answer)
        self.assertEqual(req.get_header("X-boring-owner-token"), "tok-owner")
        self.assertEqual(result.owner_held, ["/vault/wiki/wiki-0001.md"])

    def test_without_a_token_or_a_held_field_the_merge_still_answers(self):
        result, req = self._post({}, {"deleted_rows": 5, "reread_notes": 2})
        self.assertIsNone(req.get_header("X-boring-owner-token"))
        self.assertEqual(result, cc.RepairDone(subject="foodspring-front", deleted_rows=5, reread_notes=2))


class LiveDoorFetchNamesTheUrl(unittest.TestCase):
    """card.py's refusal line folds every OSError into one `[card] 카드 거부:` row, and
    urllib's own message (`HTTP Error 404: Not Found`, `<urlopen error …>`) carries no
    URL — a dead door route was unanswerable from the log (the 09-24/25 404s). _door_json
    re-raises with the URL in front: same OSError kind, card.py's catching site untouched."""

    def test_a_door_404_names_the_url_it_refused(self):
        def fake_urlopen(url, timeout=None):
            import urllib.error

            raise urllib.error.HTTPError(url, 404, "Not Found", {}, io.BytesIO(b""))

        with (
            mock.patch.dict(os.environ, {"BORING_DOOR_URL": "http://door.invalid"}),
            mock.patch("urllib.request.urlopen", side_effect=fake_urlopen),
        ):
            with self.assertRaises(OSError) as ctx:
                card_live._live_approved(24)

        self.assertIn("http://door.invalid/approved?since_hours=24", str(ctx.exception))
        self.assertIn("404", str(ctx.exception))

    def test_a_good_answer_still_parses_through_the_helper(self):
        class _Resp(io.BytesIO):
            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

        def fake_urlopen(url, timeout=None):
            return _Resp(
                json.dumps(
                    {
                        "approved": [
                            {
                                "session": "s",
                                "note": "/vault/wiki/wiki-0001.md",
                                "at": "2026-09-25T00:00:00Z",
                            }
                        ]
                    }
                ).encode()
            )

        with (
            mock.patch.dict(os.environ, {"BORING_DOOR_URL": "http://door.invalid"}),
            mock.patch("urllib.request.urlopen", side_effect=fake_urlopen),
        ):
            result = card_live._live_approved(24)

        self.assertEqual(
            result,
            [cc.PastApproved(session="s", note="/vault/wiki/wiki-0001.md", at="2026-09-25T00:00:00Z")],
        )


class LivePastVerdictsTests(unittest.TestCase):
    """F5: a malformed or unjoined card_verdict/card_proposal row is a visible failure
    (ValueError), never a silently skipped one, and the proposal window must be wider than
    the verdict window (CARD_ANSWERABLE_HOURS)."""

    @staticmethod
    def _events(proposals: list[dict], verdicts: list[dict]):
        def fake(event_name: str, since_hours: int):
            return proposals if event_name == "card_proposal" else verdicts

        return fake

    def test_unmatched_verdict_raises(self):
        verdicts = [{"attributes": {"card_ts": "1.0", "idx": 0, "choice": "do"}, "observed_at": "t"}]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events([], verdicts)):
            with self.assertRaises(ValueError):
                card_live._live_past_verdicts(168)

    def test_proposal_without_evidence_raises(self):
        proposals = [{"attributes": {"card_ts": "1.0", "idx": 0, "note": "/n.md", "evidence": []}}]
        verdicts = [{"attributes": {"card_ts": "1.0", "idx": 0, "choice": "do"}, "observed_at": "t"}]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(proposals, verdicts)):
            with self.assertRaises(ValueError):
                card_live._live_past_verdicts(168)

    def test_missing_choice_raises(self):
        proposals = [
            {
                "attributes": {
                    "card_ts": "1.0",
                    "idx": 0,
                    "note": "/n.md",
                    "evidence": [{"note": "/e.md", "line": 2}],
                }
            }
        ]
        verdicts = [{"attributes": {"card_ts": "1.0", "idx": 0}, "observed_at": "t"}]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(proposals, verdicts)):
            with self.assertRaises(ValueError):
                card_live._live_past_verdicts(168)

    def test_well_formed_pair_parses(self):
        proposals = [
            {
                "attributes": {
                    "card_ts": "1.0",
                    "idx": 0,
                    "note": "/n.md",
                    "evidence": [{"note": "/e.md", "line": 4}],
                }
            }
        ]
        verdicts = [
            {
                "attributes": {"card_ts": "1.0", "idx": 0, "choice": "drop"},
                "observed_at": "2026-09-22T00:00:00+00:00",
            }
        ]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(proposals, verdicts)):
            out = card_live._live_past_verdicts(168)
        self.assertEqual(len(out.judged), 1)
        self.assertEqual(
            (
                out.judged[0].note,
                out.judged[0].evidence_note,
                out.judged[0].evidence_line,
                out.judged[0].choice,
            ),
            ("/n.md", "/e.md", 4, "drop"),
        )
        self.assertEqual(out.unanswered, [])

    def test_a_proposal_without_a_verdict_becomes_an_unanswered_pair(self):
        # the rest rule's read side: a shown-but-never-judged proposal (no card_verdict for
        # its card_ts+idx) comes back as an unanswered pair at the proposal's own time; a
        # proposal with a verdict — 미뤄 포함 — is judged, never unanswered.
        proposals = [
            {
                "attributes": {
                    "card_ts": "1.0",
                    "idx": 0,
                    "note": "/n.md",
                    "evidence": [{"note": "/e.md", "line": 4}],
                },
                "observed_at": "2026-09-25T08:23:00+00:00",
            },
            {
                "attributes": {
                    "card_ts": "1.0",
                    "idx": 1,
                    "note": "/n2.md",
                    "evidence": [{"note": "/e2.md", "line": 7}],
                },
                "observed_at": "2026-09-24T08:23:00+00:00",
            },
        ]
        verdicts = [
            {
                "attributes": {"card_ts": "1.0", "idx": 1, "choice": "defer"},
                "observed_at": "2026-09-24T08:24:00+00:00",
            }
        ]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(proposals, verdicts)):
            out = card_live._live_past_verdicts(168)
        self.assertEqual(
            [(p.note, p.evidence_note, p.evidence_line, p.choice) for p in out.judged],
            [("/n2.md", "/e2.md", 7, "defer")],
        )
        self.assertEqual(
            [(p.note, p.evidence_note, p.evidence_line, p.at) for p in out.unanswered],
            [("/n.md", "/e.md", 4, "2026-09-25T08:23:00+00:00")],
        )

    def test_a_left_out_advice_row_is_no_shown_proposal(self):
        # card_row (shown False) holds the advice row for [더보기]; the 72h rest and the 7-day
        # suppression read card_proposal — a reader that asks for card_row fails here.
        def fake(event_name: str, since_hours: int):
            assert event_name != "card_row", "no reader of 「보임」 reads card_row"
            return []

        with mock.patch.object(card_live, "_live_events", side_effect=fake):
            self.assertEqual(card_live._live_past_verdicts(168), cc.PastCardHistory())

    def test_the_posted_card_ignores_the_pages_rows_a_more_press_wrote(self):
        attrs = {
            "register": "stalled",
            "project": "",
            "subject": "s",
            "note": "/vault/wiki/wiki-0576.md",
            "bottleneck": "병목 열자 이상 문장입니다",
            "advice": "조언 열자 이상 문장입니다",
            "evidence": [{"note": "/vault/wiki/wiki-0576.md", "quote": "근거 인용문 열자 이상", "line": 1}],
            "card_ts": "1.0",
            "idx": 0,
        }
        now = datetime.now(UTC)
        later = (now + timedelta(seconds=1)).isoformat()
        entries = [
            {"observed_at": now.isoformat(), "attributes": attrs},
            {"observed_at": later, "attributes": {**attrs, "card_ts": "2.0", "more_of": "1.0", "idx": 1}},
        ]
        with mock.patch.object(card_live, "_live_events", return_value=entries):
            self.assertEqual(
                [p.note for p in card_live._live_posted_proposals()], ["/vault/wiki/wiki-0576.md"]
            )

    def test_proposal_window_is_wider_than_the_verdict_window(self):
        seen: dict[str, int] = {}

        def fake(event_name: str, since_hours: int):
            seen[event_name] = since_hours
            return []

        with mock.patch.object(card_live, "_live_events", side_effect=fake):
            card_live._live_past_verdicts(168)
        self.assertEqual(seen["card_verdict"], 168)
        self.assertGreater(seen["card_proposal"], 168)


class LiveProposedTests(unittest.TestCase):
    """r3.1: the review lane's surviving mutations — the verdict_proposed rows come back
    contested first, newest first, capped at REVIEW_LIMIT. A mutant dropping the contested
    sort, reversing the newest-first order, or removing the cap must each kill this. The
    rows now also carry the reason sentence, fold the same (note, kind) proposed by several
    sessions into one grouped row, leave a pair the owner held (보류) within the 이레
    window off the card, and carry a successful 「맡길게요」 judgment's 이유 in place of the
    scorer's sentence (the kind line stays the session's own claim; word-flag stamps and
    failure 사건 are not judgments and must not override anything)."""

    @staticmethod
    def _events(rows: list[dict], held: list[dict] | None = None, seen: dict | None = None):
        def fake(event_name: str, since_hours: int):
            if seen is not None:
                seen[event_name] = since_hours
            if event_name == "verdict_reviewed":
                return held or []
            assert event_name == "verdict_proposed"
            return rows

        return fake

    def test_contested_first_then_newest_first_capped_at_review_limit(self):
        rows = [
            {
                "attributes": {"session_id": f"s-{kind}-{i}", "note": f"/n{i}.md", "kind": kind},
                "observed_at": f"2026-09-2{i}T00:00:00+00:00",
            }
            for i, kind in enumerate(["used", "contested", "used", "contested", "contested"], start=1)
        ]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(rows)):
            out = card_live._live_proposed(24)
        self.assertEqual(
            [p.session_id for p in out],
            ["s-contested-5", "s-contested-4", "s-contested-2"],
        )
        self.assertEqual(len(out), card_live.REVIEW_LIMIT)

    def test_the_hold_window_read_uses_the_ire_window(self):
        seen: dict[str, list[int]] = {}
        rows = [
            {
                "attributes": {"session_id": "s-1", "note": "/n1.md", "kind": "used"},
                "observed_at": "2026-09-29T00:00:00+00:00",
            }
        ]

        def fake(event_name: str, since_hours: int):
            seen.setdefault(event_name, []).append(since_hours)
            return rows if event_name == "verdict_proposed" else []

        with mock.patch.object(card_live, "_live_events", side_effect=fake):
            card_live._live_proposed(24)
        # 보류 읽기는 이레 창, 맡긴 판정 읽기는 제안과 같은 창 — 각각 고정한다
        self.assertEqual(seen["verdict_proposed"], [24])
        self.assertEqual(sorted(seen["verdict_reviewed"]), [24, 168])

    def test_the_reason_sentence_rides_the_row_and_old_rows_say_none(self):
        rows = [
            {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000000700.md",
                    "kind": "contested",
                    "reason": "채점기가 잡은 문장입니다.",
                },
                "observed_at": "2026-09-29T00:00:00+00:00",
            },
            {
                "attributes": {
                    "session_id": "s-2",
                    "note": "/vault/wiki/wiki-00000000701.md",
                    "kind": "used",
                },
                "observed_at": "2026-09-28T00:00:00+00:00",
            },
        ]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(rows)):
            out = card_live._live_proposed(24)
        self.assertEqual(out[0].reason, "채점기가 잡은 문장입니다.")
        self.assertEqual(out[1].reason, "")

    def test_the_same_note_judged_the_same_way_folds_into_one_row(self):
        rows = [
            {
                "attributes": {
                    "session_id": "s-new",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "kind": "contested",
                    "reason": "첫째 근거 문장입니다.",
                },
                "observed_at": "2026-09-30T00:00:00+00:00",
            },
            {
                "attributes": {
                    "session_id": "s-old",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "kind": "contested",
                },
                "observed_at": "2026-09-29T00:00:00+00:00",
            },
            {
                "attributes": {
                    "session_id": "s-other",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "kind": "used",
                },
                "observed_at": "2026-09-28T00:00:00+00:00",
            },
        ]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(rows)):
            out = card_live._live_proposed(24)
        # contested가 머리고, 같은 (노트, 판정) 묶음이 한 줄 — 작업만 다륾던 두 줄이 사라졌다
        self.assertEqual([p.session_id for p in out], ["s-new", "s-other"])
        grouped = out[0]
        self.assertEqual(grouped.sessions, ["s-new", "s-old"])
        self.assertEqual(grouped.reason, "첫째 근거 문장입니다.")
        ungrouped = out[1]
        self.assertEqual(ungrouped.sessions, [])
        self.assertEqual(ungrouped.reason, "")

    def test_a_pair_held_within_the_ire_window_stays_off_the_card(self):
        rows = [
            {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "kind": "contested",
                },
                "observed_at": "2026-09-30T00:00:00+00:00",
            },
            {
                "attributes": {
                    "session_id": "s-2",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "kind": "used",
                },
                "observed_at": "2026-09-29T00:00:00+00:00",
            },
        ]
        held = [
            {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "proposed_kind": "contested",
                    "card_ts": "1.0",
                    "sessions": ["s-1"],
                    "choice": "defer",
                },
                "observed_at": "2026-09-30T12:00:00+00:00",
            }
        ]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(rows, held=held)):
            out = card_live._live_proposed(24)
        # 보류한 짝(틀린 노트)만 빠지고, 다른 판정(쓴 노트)은 그대로 오른다
        self.assertEqual([p.kind for p in out], ["used"])

        # 판정을 남긴 줄(agree/flip/delegate)은 억제하지 않는다 — 보류 사걸만 본다
        judged = [{**held[0], "attributes": {**held[0]["attributes"], "choice": "agree"}}]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(rows, held=judged)):
            out = card_live._live_proposed(24)
        self.assertEqual([p.kind for p in out], ["contested", "used"])

    def test_a_malformed_hold_row_raises_not_skips(self):
        rows = [
            {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "kind": "contested",
                },
                "observed_at": "2026-09-30T00:00:00+00:00",
            }
        ]
        held = [{"attributes": {"choice": "defer", "note": "/vault/wiki/wiki-00000002498.md"}}]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(rows, held=held)):
            with self.assertRaises(ValueError):
                card_live._live_proposed(24)

    def test_a_delegated_judgments_reason_replaces_the_rows_reason(self):
        # 맡긴 판정의 이유 한 줄이 다음 카드에 보인다 — 짝의 종류 줄은 세션이 말한 것을
        # 말하는 문구라 판정에 따라 바뀌지 않고, 판정 종류(뒤집힘 포함)는 엔진 간선에만 실린다
        rows = [
            {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "kind": "contested",
                    "reason": "채점이 잡은 옛 문장",
                },
                "observed_at": "2026-09-30T00:00:00+00:00",
            },
            {
                "attributes": {
                    "session_id": "s-2",
                    "note": "/vault/wiki/wiki-00000002300.md",
                    "kind": "used",
                },
                "observed_at": "2026-09-29T00:00:00+00:00",
            },
        ]
        delegated = [
            {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "proposed_kind": "contested",
                    "card_ts": "1.0",
                    "choice": "delegate",
                    "judge": "agent:delegated",
                    "kind": "used",  # 모델이 '틀리다' — 뒤집힌 판정
                    "reason": "모델이 본 이유",
                },
                "observed_at": "2026-09-30T12:00:00+00:00",
            }
        ]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(rows, held=delegated)):
            out = card_live._live_proposed(24)
        self.assertEqual(
            [(p.note, p.kind) for p in out],
            [
                ("/vault/wiki/wiki-00000002498.md", "contested"),
                ("/vault/wiki/wiki-00000002300.md", "used"),
            ],
        )
        self.assertEqual(out[0].reason, "모델이 본 이유")
        self.assertEqual(out[1].reason, "")

    def test_delegate_stamps_and_failures_are_not_judgments(self):
        # b300c46 가 찍던 옛 도장 사건(choice=delegate 인데 kind·reason 이 없음)과 실패
        # 사건(error)은 판정이 아니다 — 행의 이유를 덮지 않는다. 덮는 변이가 이 시험으로 사망
        rows = [
            {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "kind": "contested",
                    "reason": "원래 근거 문장",
                },
                "observed_at": "2026-09-30T00:00:00+00:00",
            }
        ]
        base = {
            "session_id": "s-1",
            "note": "/vault/wiki/wiki-00000002498.md",
            "proposed_kind": "contested",
            "card_ts": "1.0",
            "choice": "delegate",
            "judge": "agent:delegated",
        }
        old_stamp = [{**base, "attributes": dict(base)}]
        old_stamp[0]["attributes"].pop("judge")
        failure = [
            {
                "attributes": {**base, "error": "모델 답이 JSON 이 아니다"},
                "observed_at": "2026-09-30T12:00:00+00:00",
            }
        ]
        old_stamp[0]["observed_at"] = "2026-09-30T11:00:00+00:00"
        for reviewed in (old_stamp, failure):
            with mock.patch.object(card_live, "_live_events", side_effect=self._events(rows, held=reviewed)):
                out = card_live._live_proposed(24)
            self.assertEqual(out[0].reason, "원래 근거 문장")

    def test_the_newest_delegated_judgment_wins(self):
        rows = [
            {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "kind": "contested",
                    "reason": "원래 근거 문장",
                },
                "observed_at": "2026-09-30T00:00:00+00:00",
            }
        ]
        delegated = [
            {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "proposed_kind": "contested",
                    "card_ts": "1.0",
                    "choice": "delegate",
                    "kind": "contested",
                    "reason": "첫째 판정 이유",
                },
                "observed_at": "2026-09-30T11:00:00+00:00",
            },
            {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000002498.md",
                    "proposed_kind": "contested",
                    "card_ts": "2.0",
                    "choice": "delegate",
                    "kind": "used",
                    "reason": "둘째 판정 이유",
                },
                "observed_at": "2026-09-30T12:00:00+00:00",
            },
        ]
        with mock.patch.object(card_live, "_live_events", side_effect=self._events(rows, held=delegated)):
            out = card_live._live_proposed(24)
        self.assertEqual(out[0].reason, "둘째 판정 이유")

    def test_a_repeated_row_shows_once_with_the_note_title_and_the_session_note(self):
        with tempfile.TemporaryDirectory() as vault:
            wiki = os.path.join(vault, "wiki")
            os.makedirs(wiki)
            with open(os.path.join(wiki, "wiki-00000002216.md"), "w", encoding="utf-8") as f:
                f.write("---\nid: wiki-00000002216\ntitle: '폴더 관례'\nproject: ohmyboring\n---\nbody\n")
            with open(os.path.join(wiki, "wiki-00000002300.md"), "w", encoding="utf-8") as f:
                f.write(
                    "---\nid: wiki-00000002300\ntitle: 구조 개편 조각 3d\nproject: ohmyboring\n"
                    "date: 2026-09-29\nomb_session_id: s-1\n---\nbody\n"
                )
            row = {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000002216.md",
                    "kind": "used",
                },
                "observed_at": "2026-09-29T23:54:47+00:00",
            }
            with (
                mock.patch.dict(os.environ, {"BORING_VAULT_DIR": vault}),
                mock.patch.object(card_live, "_live_events", side_effect=self._events([row, dict(row)])),
            ):
                out = card_live._live_proposed(24)
        self.assertEqual(len(out), 1)
        self.assertEqual(out[0].note_title, "폴더 관례")
        self.assertEqual(out[0].work, "ohmyboring · 09-29 · 구조 개편 조각 3d")

    def test_a_non_utf8_note_and_a_second_session_note_do_not_change_the_row(self):
        with tempfile.TemporaryDirectory() as vault:
            wiki = os.path.join(vault, "wiki")
            os.makedirs(wiki)
            with open(os.path.join(wiki, "wiki-00000000100.md"), "w", encoding="utf-8") as f:
                f.write("---\ntitle: 첫 노트\nproject: p\ndate: 2026-09-01\nomb_session_id: s-1\n---\nb\n")
            with open(os.path.join(wiki, "wiki-00000000200.md"), "w", encoding="utf-8") as f:
                f.write("---\ntitle: 둘째 노트\nproject: p\ndate: 2026-09-02\nomb_session_id: s-1\n---\nb\n")
            with open(os.path.join(wiki, "wiki-00000000300.md"), "wb") as f:
                f.write(b"---\ntitle: \xff\xfe broken\n---\n")
            row = {
                "attributes": {
                    "session_id": "s-1",
                    "note": "/vault/wiki/wiki-00000000300.md",
                    "kind": "used",
                },
                "observed_at": "2026-09-29T23:54:47+00:00",
            }
            with (
                mock.patch.dict(os.environ, {"BORING_VAULT_DIR": vault}),
                mock.patch.object(card_live, "_live_events", side_effect=self._events([row])),
            ):
                out = card_live._live_proposed(24)
        self.assertEqual(out[0].work, "p · 09-02 · 둘째 노트", "the latest note on or before the proposal")
        self.assertIn("broken", out[0].note_title)

    def test_the_work_line_is_the_session_note_latest_at_or_before_the_proposal(self):
        def work_at(observed_at: str) -> str:
            with tempfile.TemporaryDirectory() as vault:
                wiki = os.path.join(vault, "wiki")
                os.makedirs(wiki)
                for n, day, title in (("0100", "2026-09-24", "초기"), ("0200", "2026-10-07", "후기")):
                    with open(os.path.join(wiki, f"wiki-{n}.md"), "w", encoding="utf-8") as f:
                        f.write(
                            f"---\ntitle: {title}\nproject: p\ndate: {day}\nomb_session_id: s-1\n---\nb\n"
                        )
                row = {
                    "attributes": {
                        "session_id": "s-1",
                        "note": "/vault/wiki/wiki-00000000900.md",
                        "kind": "used",
                    },
                    "observed_at": observed_at,
                }
                with (
                    mock.patch.dict(os.environ, {"BORING_VAULT_DIR": vault}),
                    mock.patch.object(card_live, "_live_events", side_effect=self._events([row])),
                ):
                    return card_live._live_proposed(24)[0].work

        self.assertEqual(work_at("2026-10-12T03:00:00+00:00"), "p · 10-07 · 후기")
        self.assertEqual(work_at("2026-09-30T03:00:00+00:00"), "p · 09-24 · 초기")
        self.assertEqual(
            work_at("2026-09-20T03:00:00+00:00"), "p · 09-24 · 초기", "none yet → the first note"
        )

    def test_a_used_proposal_whose_reason_reports_writing_the_note_is_hidden_and_counted(self):
        def row(session: str, note: str, kind: str, reason: str) -> dict:
            return {
                "attributes": {"session_id": session, "note": note, "kind": kind, "reason": reason},
                "observed_at": "2026-10-12T03:00:00+00:00",
            }

        rows = [
            row("s-1", "/vault/wiki/wiki-1.md", "used", "ohmyboring(wiki-3868)에도 남겼어요"),
            row("s-2", "/vault/wiki/wiki-2.md", "used", "per wiki-2 this is the recycled-socket case"),
            row("s-3", "/vault/wiki/wiki-3.md", "contested", "wiki-3 is outdated, 노트에 남겼어요"),
        ]
        err = io.StringIO()
        with (
            mock.patch.object(card_live, "_live_events", side_effect=self._events(rows)),
            mock.patch.object(card_live, "_session_works", return_value={}),
            contextlib.redirect_stderr(err),
        ):
            out = card_live._live_proposed(24)
        self.assertEqual(sorted(r.session_id for r in out), ["s-2", "s-3"])
        self.assertIn("[card] 1 used proposal(s) hidden", err.getvalue())

        with (
            mock.patch.object(card_live, "_live_events", side_effect=self._events(rows[1:])),
            mock.patch.object(card_live, "_session_works", return_value={}),
            contextlib.redirect_stderr(err := io.StringIO()),
        ):
            card_live._live_proposed(24)
        self.assertNotIn("hidden", err.getvalue())


class MainTests(unittest.TestCase):
    """Slice ③ (wiki-2049): card.py posts and exits — it never opens the socket hermes
    owns. A mutant that re-adds a SocketModeClient construction to main() fails the
    socket assertion here; one that drops the `[card] posted ts=` line fails the stdout
    assertion (doctor a2e and schedule-card.sh parse that line)."""

    def _run_main(self):
        web_module = mock.MagicMock()
        socket_module = mock.MagicMock()
        fake_graph = mock.Mock()
        fake_graph.invoke.return_value = {"message": cc.PostedCard(channel=CARD_CH, ts=CARD_TS)}
        fake_event_log = mock.Mock()
        fake_event_log.recent_events.return_value = []  # no card yet this morning
        buf = io.StringIO()
        with (
            mock.patch.dict(
                os.environ,
                {
                    "SLACK_BOT_TOKEN": "tok",
                    "SLACK_CARD_CHANNEL": CARD_CH,
                    "BORING_DOOR_URL": "http://door.invalid",
                    "CARD_DRY_RUN": "",
                },
            ),
            mock.patch.dict(
                sys.modules, {"slack_sdk.web": web_module, "slack_sdk.socket_mode": socket_module}
            ),
            mock.patch.object(card, "build_graph", return_value=fake_graph),
            mock.patch.object(card, "event_log", fake_event_log),
            contextlib.redirect_stdout(buf),
        ):
            rc = card.main()
        return rc, buf.getvalue(), socket_module, fake_graph

    def test_main_posts_prints_the_ts_line_and_never_builds_a_socket_client(self):
        rc, out, socket_module, fake_graph = self._run_main()
        self.assertEqual(rc, 0)
        self.assertIn(f"[card] posted ts={CARD_TS}", out)
        socket_module.SocketModeClient.assert_not_called()
        fake_graph.invoke.assert_called_once()


class PostedTodayGuardTests(unittest.TestCase):
    """The once-per-morning guard (launchd→hermes handover): the second runner of one KST
    day reads the first card's own events (card_proposal/card_confirmation) and exits 0
    with one line — the graph never builds, Slack never opens. A mutant that deletes the
    guard fails test_main_stops_before_the_graph here: build_graph would run."""

    def _env(self):
        return {
            "SLACK_BOT_TOKEN": "tok",
            "SLACK_CARD_CHANNEL": CARD_CH,
            "BORING_DOOR_URL": "http://door.invalid",
            "CARD_DRY_RUN": "",
        }

    def _today_event(self, card_ts="1727480000.000100", name="card_confirmation"):
        now = datetime.now(UTC)
        return {"event": name, "card_ts": card_ts, "ts": now.isoformat()}

    def _run_main(self, events, graph_side_effect="default"):
        fake_event_log = mock.Mock()
        fake_event_log.recent_events.side_effect = lambda limit, event_name: [
            e for e in events if e.get("event") == event_name
        ]
        web_module = mock.MagicMock()
        fake_graph = mock.Mock()
        fake_graph.invoke.return_value = {"message": cc.PostedCard(channel=CARD_CH, ts=CARD_TS)}
        graph_patch = (
            mock.patch.object(card, "build_graph", side_effect=graph_side_effect)
            if graph_side_effect != "default"
            else mock.patch.object(card, "build_graph", return_value=fake_graph)
        )
        buf = io.StringIO()
        with (
            mock.patch.dict(os.environ, self._env()),
            mock.patch.dict(sys.modules, {"slack_sdk.web": web_module}),
            mock.patch.object(card, "event_log", fake_event_log),
            graph_patch,
            contextlib.redirect_stdout(buf),
        ):
            rc = card.main()
        return rc, buf.getvalue(), fake_event_log

    def test_main_stops_before_the_graph_when_todays_card_exists(self):
        rc, out, fake_event_log = self._run_main(
            [self._today_event()], graph_side_effect=AssertionError("the graph must not run")
        )
        self.assertEqual(rc, 0)
        self.assertIn("[card] already posted today (ts=1727480000.000100)", out)
        self.assertEqual(out.strip().count("\n"), 0, "one line, said so")
        self.assertEqual(
            {c.kwargs["event_name"] for c in fake_event_log.recent_events.call_args_list},
            {"card_proposal", "card_confirmation", "verdict_sample_shown", "card_fit"},
        )

    def test_a_quiet_card_with_samples_blocks_a_second_run_the_same_day(self):
        """A card with no proposals and no approvals leaves only verdict_sample_shown;
        the guard must still see it, or a second run draws two more samples."""
        events = [self._today_event(name="verdict_sample_shown")]
        rc, out, _ = self._run_main(events, graph_side_effect=AssertionError("the graph must not run"))
        self.assertEqual(rc, 0)
        self.assertIn("[card] already posted today (ts=1727480000.000100)", out)

    def test_a_card_row_the_card_left_out_is_no_posted_card_on_the_ledger(self):
        rc, out, fake_event_log = self._run_main([self._today_event(name="card_row")])
        self.assertEqual(rc, 0)
        self.assertIn(f"[card] posted ts={CARD_TS}", out)
        self.assertNotIn(
            "card_row", {c.kwargs["event_name"] for c in fake_event_log.recent_events.call_args_list}
        )

    def test_a_card_with_only_card_fit_blocks_a_second_run_the_same_day(self):
        events = [self._today_event(name="card_fit")]
        rc, out, _ = self._run_main(events, graph_side_effect=AssertionError("the graph must not run"))
        self.assertEqual(rc, 0)
        self.assertIn("[card] already posted today (ts=1727480000.000100)", out)

    def test_main_runs_when_yesterdays_card_is_the_newest(self):
        yesterday = (datetime.now(UTC) - timedelta(days=1)).isoformat()
        rc, out, _ = self._run_main([{"event": "card_confirmation", "card_ts": "old", "ts": yesterday}])
        self.assertEqual(rc, 0)
        self.assertIn(f"[card] posted ts={CARD_TS}", out)

    def test_posted_today_picks_the_newest_ts_and_reads_the_kst_calendar(self):
        """15:30 UTC is 00:30 the next day KST: the 15:10 UTC confirmation counts as
        today's card even though its UTC date is still yesterday; at 23:30 KST the same
        events are both already tomorrow's, so the morning still belongs to nobody."""
        now = datetime(2026, 9, 27, 15, 30, tzinfo=UTC)  # 2026-09-28 00:30 KST
        events = [
            {"event": "card_proposal", "card_ts": "older", "ts": "2026-09-27T15:00:00+00:00"},
            {"event": "card_confirmation", "card_ts": "newer", "ts": "2026-09-27T15:10:00+00:00"},
        ]
        fake_event_log = mock.Mock()
        fake_event_log.recent_events.return_value = events
        with mock.patch.object(card, "event_log", fake_event_log):
            self.assertEqual(card._posted_today_ts(now=now), "newer")
            self.assertIsNone(
                card._posted_today_ts(now=datetime(2026, 9, 27, 14, 30, tzinfo=UTC))  # 23:30 KST 09-27
            )

    def test_rows_without_card_ts_or_with_unparseable_ts_are_skipped(self):
        now = datetime.now(UTC)
        fake_event_log = mock.Mock()
        fake_event_log.recent_events.return_value = [
            {"event": "card_confirmation", "ts": now.isoformat()},  # no card_ts
            {"event": "card_confirmation", "card_ts": "x", "ts": "not a timestamp"},
        ]
        with mock.patch.object(card, "event_log", fake_event_log):
            self.assertIsNone(card._posted_today_ts())


def _event(at: str, **attrs) -> dict:
    return {"observed_at": at, "attributes": attrs}


def _pressed(at: str, choice: str, session: str, note: str, **extra) -> dict:
    return _event(at, choice=choice, session_id=session, note=note, proposed_kind="used", **extra)


class ScoreAndSampleTests(unittest.TestCase):
    POP = [
        cc.ProposedVerdict(
            session_id=f"s{i}",
            note=f"/vault/wiki/wiki-{100 + i:011}.md",
            kind="used",
            at=f"2026-10-0{i + 1}T00:00:00+00:00",
        )
        for i in range(8)
    ]
    DAY = datetime(2026, 10, 6).date()

    def _picked(self, population=None, **kw) -> list[str]:
        args = {"excluded": set(), "day": self.DAY, "compared": 3, **kw}
        return [p.session_id for p in card_live.pick_confirm_samples(population or self.POP, **args)]

    def test_a_shown_record_outlives_the_population_it_was_drawn_from(self):
        self.assertGreaterEqual(card_live.SAMPLE_SHOWN_WINDOW_HOURS, card_live.SAMPLE_POPULATION_HOURS)

    def test_the_tally_counts_agree_and_flip_once_per_pair_last_press_wins(self):
        rows = [
            _pressed("t1", "agree", "s1", "/vault/wiki/a.md"),
            _pressed("t2", "agree", "s2", "/vault/wiki/a.md"),
            _pressed("t3", "flip", "s3", "/vault/wiki/b.md"),
            _pressed("t4", "flip", "s1", "/vault/wiki/a.md"),  # s1 changed its mind
            _pressed("t5", "defer", "s9", "/vault/wiki/c.md", sessions=["s9", "s8"]),
            _pressed("t6", "delegate", "s7", "/vault/wiki/d.md", judge="agent:delegated"),
        ]
        self.assertEqual(card_live.tally(rows), cc.Scored(agreed=1, compared=3))
        with self.assertRaises(ValueError):
            card_live.tally([_event("t", choice="agree", note="/vault/wiki/a.md")])

    def test_the_draw_is_the_same_for_the_same_date_and_capped_at_two(self):
        self.assertEqual(self._picked(), ["s2", "s0"])
        self.assertEqual(self._picked(), self._picked(list(reversed(self.POP))))
        self.assertEqual(len(self._picked()), card_live.CONFIRM_SAMPLE_MAX)
        other_day = [
            p.session_id
            for p in card_live.pick_confirm_samples(
                self.POP, excluded=set(), day=datetime(2026, 10, 7).date(), compared=3
            )
        ]
        self.assertNotEqual(other_day, self._picked())

    def test_the_draw_is_random_not_newest_first(self):
        newest_two = [p.session_id for p in sorted(self.POP, key=lambda p: p.at, reverse=True)[:2]]
        self.assertNotEqual(self._picked(), newest_two)

    def test_at_the_floor_the_draw_stops_by_itself(self):
        self.assertEqual(self._picked(compared=card_live.label_core.MIN_COMPARED - 1), ["s2", "s0"])
        self.assertEqual(self._picked(compared=card_live.label_core.MIN_COMPARED), [])

    def test_excluded_pairs_never_come_back(self):
        taken = {(p.session_id, p.note) for p in self.POP if p.session_id in ("s2", "s0")}
        self.assertNotIn("s2", self._picked(excluded=taken))
        self.assertNotIn("s0", self._picked(excluded=taken))
        self.assertEqual(self._picked(excluded={(p.session_id, p.note) for p in self.POP}), [])

    def _score(self, reviewed, shown=(), population=None, reviews=()):
        def fake(name, since_hours):
            return {
                "verdict_reviewed": reviewed,
                "verdict_sample_shown": list(shown),
                "verdict_proposed": [
                    _event(p.at, session_id=p.session_id, note=p.note, kind=p.kind)
                    for p in (population or self.POP)
                ],
            }[name]

        with tempfile.TemporaryDirectory() as vault, mock.patch.dict(os.environ, {"BORING_VAULT_DIR": vault}):
            with mock.patch.object(card_live, "_live_events", side_effect=fake):
                return card_live._live_score(list(reviews), self.DAY)

    def test_a_confirm_press_raises_compared_by_one_and_leaves_the_pool(self):
        owner_rows = [
            _pressed("t1", "agree", "s5", "/vault/wiki/wiki-00000000105.md"),
            _pressed("t2", "agree", "s6", "/vault/wiki/wiki-00000000106.md"),
            _pressed("t3", "flip", "s4", "/vault/wiki/wiki-00000000104.md"),
        ]
        before = self._score(owner_rows)
        self.assertEqual(before.score, cc.Scored(agreed=2, compared=3))
        self.assertEqual(len(before.samples), 2)
        drawn = before.samples[0]
        confirm = _pressed("t4", "agree", drawn.session_id, drawn.note, sample="confirm")
        after = self._score([*owner_rows, confirm])
        self.assertEqual(after.score, cc.Scored(agreed=3, compared=4))
        self.assertNotIn(drawn.session_id, [s.session_id for s in after.samples])
        self.assertEqual(len(after.samples), 2)

    def test_shown_pairs_and_todays_review_rows_are_left_out(self):
        shown = [_event("t", session_id="s2", note="/vault/wiki/wiki-00000000102.md", proposed_kind="used")]
        on_lane = [
            cc.ProposedVerdict(session_id="s0", note="/vault/wiki/wiki-00000000100.md", kind="used", at="t")
        ]
        out = self._score([], shown=shown, reviews=on_lane)
        self.assertEqual(out.score, cc.Scored(agreed=0, compared=0))
        self.assertTrue({"s2", "s0"}.isdisjoint(s.session_id for s in out.samples))
        self.assertEqual(len(out.samples), 2)

    def test_a_left_out_sample_or_review_row_is_neither_shown_nor_pressed(self):
        # a left-out row lives in card_row only. The 표본 exclusion reads verdict_sample_shown and
        # the 채점 줄 reads verdict_reviewed: _score's fake answers only those names, so a reader
        # that reached for card_row would KeyError here, and the pool stays whole.
        out = self._score([])
        self.assertEqual(out.score, cc.Scored(agreed=0, compared=0))
        self.assertEqual([s.session_id for s in out.samples], ["s2", "s0"])

    def test_an_unreadable_log_is_a_value_and_a_dead_sample_pool_keeps_the_tally(self):
        with mock.patch.object(card_live, "_live_events", side_effect=OSError("door down")):
            out = card_live._live_score([], self.DAY)
        self.assertEqual(out, cc.ScoreReading(score=cc.ScoreUnreadable(reason="door down")))

        def fake(name, since_hours):
            if name == "verdict_reviewed":
                return []
            raise OSError("pool down")

        err = io.StringIO()
        with mock.patch.object(card_live, "_live_events", side_effect=fake), contextlib.redirect_stderr(err):
            out = card_live._live_score([], self.DAY)
        self.assertEqual(out, cc.ScoreReading(score=cc.Scored(agreed=0, compared=0)))
        self.assertIn("확인 표본을 못 뽑았다", err.getvalue())


class AdviceAheadTests(unittest.TestCase):
    """The advice moved out of the 08:00 run: a step before the card writes it, the card only
    reads what was stored."""

    def setUp(self):
        self.sends: list = []
        self.handovers: list = []

    def _collabs(self, stubs: Stubs, propose=None, advice_written=None) -> "card.Collaborators":
        def send(blocks):
            self.sends.append(blocks)
            return cc.PostedCard(channel=CARD_CH, ts=CARD_TS)

        def handover(session, at, paths):
            self.handovers.append((session, at, paths))
            return {}

        return card.Collaborators(
            fetch=_fetch,
            search=stubs.search,
            read_note=stubs.read_note,
            propose=propose or stubs.propose,
            advice_written=advice_written or (lambda: []),
            send=send,
            handover=handover,
            resolve=stubs.resolve,
            approved=stubs.approved,
            record=stubs.record,
            active_projects=stubs.active_projects,
            past_verdicts=stubs.past_verdicts,
            lang="ko",
            repairs=stubs.repairs,
            merged_yesterday=stubs.merged_yesterday,
            proposed=stubs.proposed,
            held_repairs=stubs.held_repairs,
            repair_judgments=stubs.repair_judgments,
            score=stubs.score,
        )

    def _stored(self, subject: str, note: str) -> cc.Proposal:
        return cc.Proposal(
            subject=subject,
            note=note,
            project="",
            register="risks",
            bottleneck=f"{subject} 병목 한 문장 열자 이상",
            advice=f"{subject} 오늘 할 일 열자 이상",
            evidence=[cc.Evidence(note=note, quote=NOTE_TEXTS[note].splitlines()[1], line=2)],
        )

    def _boom(self, prompt: str) -> str:
        raise AssertionError(f"the 08:00 card called the model: {prompt[:60]!r}")

    def test_the_card_run_makes_zero_model_calls(self):
        stored = [self._stored("f64_risk", "/vault/wiki/wiki-0900.md")]
        collabs = self._collabs(Stubs(), propose=self._boom, advice_written=lambda: stored)
        out = card.build_graph(collabs).invoke({}, {"configurable": {"thread_id": "t"}})
        self.assertEqual(len(self.sends), 1)
        self.assertEqual([p.subject for p in out["proposals"]], ["f64_risk"])
        self.assertIn("f64_risk 병목", _blocks_text(self.sends[0]))

    def test_no_stored_advice_leaves_the_advice_section_empty_instead_of_writing_it(self):
        stubs = Stubs()
        collabs = self._collabs(stubs, propose=self._boom, advice_written=lambda: [])
        out = card.build_graph(collabs).invoke({}, {"configurable": {"thread_id": "t"}})
        self.assertEqual(out["proposals"], [])
        self.assertEqual(len(self.sends), 1)
        self.assertEqual(self.sends[0][0]["text"]["text"], "☀️ 오늘 제안 0")
        self.assertEqual(stubs.search_calls, [])

    def test_the_advice_step_stores_one_event_per_proposal_and_posts_nothing(self):
        stubs = Stubs()
        events: list[tuple[str, dict]] = []
        collabs = self._collabs(stubs)._replace(record=lambda name, fields: events.append((name, fields)))
        card.build_advice_graph(collabs).invoke({}, {"configurable": {"thread_id": "t"}})
        written = [fields for name, fields in events if name == aw.EVENT]
        self.assertEqual([f["rank"] for f in written], [0, 1, 2])
        self.assertEqual({f["revise"] for f in written}, {"rewritten"})
        self.assertEqual({f["day"] for f in written}, {aw.today_kst()})
        self.assertEqual(len(stubs.revise_calls), 3)
        self.assertEqual(len(stubs.propose_calls), 3)
        # the rewrite reads what the first write read of the hits (card polish 2)
        # ... and each proposal gets its own records and its own evidence quote, no other's
        seen = []
        for call in stubs.revise_calls:
            subject = call.split("병목: ", 1)[1].split(" 병목", 1)[0]
            note = CANDIDATE_HITS[subject][0]["source_path"]
            quote = NOTE_TEXTS[note].splitlines()[1]
            self.assertEqual(
                [line for line in call.splitlines() if line.startswith("근거: ")], [f"근거: {quote}"]
            )
            block = call.split("\n과거 기록:\n", 1)[1].split("\n\n", 1)[0]
            # the search hit's snippet, or — for a recurrence, whose own note is read whole — its text
            own = (
                NOTE_TEXTS[note].splitlines()[1]
                if subject.startswith("/vault/")
                else CANDIDATE_HITS[subject][0]["snippet"]
            )
            lines = block.splitlines()
            self.assertIn(own, lines)
            for other in set(CANDIDATE_HITS) - {subject}:
                other_note = CANDIDATE_HITS[other][0]["source_path"]
                self.assertNotIn(NOTE_TEXTS[other_note].splitlines()[1], lines)
                self.assertNotIn(CANDIDATE_HITS[other][0]["snippet"], lines)
            seen.append(subject)
        self.assertEqual(len(set(seen)), 3)
        self.assertEqual(self.sends, [])
        self.assertEqual(self.handovers, [])
        self.assertEqual([name for name, _ in events if name != aw.EVENT], [aw.RUN_EVENT])

    def test_each_candidate_prompt_carries_the_projects_newest_decisions_read_once(self):
        subjects = [f"결정{i}" for i in range(5)]
        rows = "\n".join(
            f"* {s} — decided: 값{i} (kind=decision, confidence=high)" for i, s in enumerate(subjects)
        )
        answer = f"Showing 5 of 5 matching claims (limit_applied=false).\n{rows}"
        door_calls: list[tuple[str, str]] = []

        def fetch(path: str, project: str = "") -> dict:
            door_calls.append((path, project))
            if path == "/decisions":
                items = [
                    {"subject": s, "source_path": f"/vault/wiki/wiki-{1000 + i}.md"}
                    for i, s in enumerate(subjects)
                ]
                return {"answer": answer, "sources": subjects, "items": items}
            return FETCH_DATA[path]

        stubs = Stubs(resolutions=RESOLUTIONS)
        events: list[tuple[str, dict]] = []
        collabs = self._collabs(stubs)._replace(
            fetch=fetch, record=lambda name, fields: events.append((name, fields))
        )
        card.build_advice_graph(collabs).invoke({}, {"configurable": {"thread_id": "t"}})
        run_row = next(fields for name, fields in events if name == aw.RUN_EVENT)
        self.assertEqual(
            run_row["decisions"],
            {"": {"lines": 3, "notes": ["wiki-1000", "wiki-1001", "wiki-1002"]}},
        )
        self.assertEqual(len(stubs.propose_calls), 3)
        self.assertEqual(door_calls.count(("/decisions", "")), 1)
        # the note numbers ride in /decisions items: no /claim-source round trip per decision row
        self.assertEqual([c for c in stubs.resolve_calls if c[0] in subjects], [])
        for prompt in stubs.propose_calls:
            head, _, rest = prompt.partition("「과거 결정」\n")
            section = rest.split("\n\n", 1)[0].splitlines()
            self.assertTrue(rest, prompt)
            self.assertLessEqual(len(section), 3)
            for line in section:
                self.assertRegex(line, r"^- wiki-\d+ — ")
            self.assertLess(len(head), prompt.index("이 주어가"))

    def test_a_run_with_no_proposal_still_leaves_one_row_with_the_reasons(self):
        stubs = Stubs(responses=[NOT_WORTH_JSON] * len(CANDIDATE_QUEUE))
        events: list[tuple[str, dict]] = []
        collabs = self._collabs(stubs)._replace(record=lambda name, fields: events.append((name, fields)))
        card.build_advice_graph(collabs).invoke({}, {"configurable": {"thread_id": "t"}})
        self.assertEqual([name for name, _ in events], [aw.RUN_EVENT])
        row = events[0][1]
        self.assertEqual(row["day"], aw.today_kst())
        self.assertEqual(row["written"], 0)
        self.assertEqual(row["candidates"], len(CANDIDATE_QUEUE))
        self.assertEqual(row["calls"], len(CANDIDATE_QUEUE))
        self.assertEqual(row["proposals_passed"], 0)
        self.assertEqual(row["not_worth"], len(CANDIDATE_QUEUE))
        self.assertEqual(row["not_worth_reasons"], ["근거가 약하다"] * len(CANDIDATE_QUEUE))
        self.assertEqual((row["unresolved"], row["same_note"], row["suppressed"]), (0, 0, 0))

    def test_a_still_flagged_rewrite_is_stored_as_the_original_and_marked(self):
        stubs = Stubs()

        def flagged_rewrite(prompt: str) -> str:
            if aw.is_revise_prompt(prompt):
                return json.dumps(
                    {
                        "bottleneck": "advise_stats 가 비어 있다는 걸 알았다",
                        "advice": "오늘 할 일은 열자 이상이다",
                    },
                    ensure_ascii=False,
                )
            return stubs.propose(prompt)

        events: list[tuple[str, dict]] = []
        collabs = self._collabs(stubs, propose=flagged_rewrite)._replace(
            record=lambda name, fields: events.append((name, fields))
        )
        card.build_advice_graph(collabs).invoke({}, {"configurable": {"thread_id": "t"}})
        written = [fields for name, fields in events if name == aw.EVENT]
        self.assertEqual({f["revise"] for f in written}, {"kept_original"})
        self.assertEqual(written[0]["bottleneck"], "f64_risk 병목 한 문장 열자 이상")

    def test_the_card_reads_what_the_advice_step_stored_through_the_live_reader(self):
        stored = aw.event_fields(
            self._stored("f64_risk", "/vault/wiki/wiki-0900.md"),
            day=aw.today_kst(),
            run="r1",
            rank=0,
            revise="rewritten",
        )
        asked: list[tuple[str, int]] = []

        def fake_events(name, since_hours):
            asked.append((name, since_hours))
            return [{"observed_at": "2026-10-19T00:00:00Z", "attributes": stored}]

        with mock.patch.object(card_live, "_live_events", side_effect=fake_events):
            got = card_live._live_advice_written()
        self.assertEqual([p.subject for p in got], ["f64_risk"])
        self.assertEqual(asked, [(aw.EVENT, aw.WINDOW_HOURS)])


class WorkAtFallbackTests(unittest.TestCase):
    def test_no_note_by_proposal_day_names_the_smallest_wiki_number(self) -> None:
        # `_session_works` is string-sorted, so wiki-10000 comes ahead of wiki-9999.
        # An unnumbered note (daily-brief-*) is stored as number 0 and must not win.
        notes = [
            (0, "2026-11-03", "daily"),
            (10000, "2026-11-02", "work 10000"),
            (9999, "2026-11-01", "work 9999"),
        ]
        self.assertEqual(card_live._work_at(notes, "2026-10-01"), "work 9999")


class HeldRepairSubjectsTests(unittest.TestCase):
    """C-CARD-POLISH1 W7: a hold, a drop or an owner's comment rests the group for the 이레 window."""

    @staticmethod
    def _events(held: list[dict], comments: list[dict]):
        def read(name: str, since_hours: int) -> list[dict]:
            self_calls.append((name, since_hours))
            return {"repair_reviewed": held, "card_comment": comments}.get(name, [])

        self_calls: list[tuple[str, int]] = []
        return read, self_calls

    def test_an_owner_comment_on_a_repair_row_rests_the_group(self):
        comment = {
            "attributes": {"judge": "owner", "lane": "repair", "subject": "next-step", "text": "합치지 마"}
        }
        read, calls = self._events([], [comment])
        with mock.patch.object(card_live, "_live_events", side_effect=read):
            self.assertEqual(card_live._held_repair_subjects(), {"next-step"})
        self.assertIn(("card_comment", 168), calls)

    def test_a_hold_and_a_comment_both_count(self):
        held = [{"attributes": {"subject": "a-b"}}]
        comment = {"attributes": {"judge": "owner", "lane": "repair", "subject": "c-d", "text": "x"}}
        read, _ = self._events(held, [comment])
        with mock.patch.object(card_live, "_live_events", side_effect=read):
            self.assertEqual(card_live._held_repair_subjects(), {"a-b", "c-d"})

    def test_comments_that_are_not_the_owners_or_not_on_a_repair_row_do_not_rest_it(self):
        others = [
            {"attributes": {"judge": "agent:x", "lane": "repair", "subject": "s1", "text": "x"}},
            {"attributes": {"judge": "owner", "lane": "review", "note": "n", "text": "x"}},
        ]
        read, _ = self._events([], others)
        with mock.patch.object(card_live, "_live_events", side_effect=read):
            self.assertEqual(card_live._held_repair_subjects(), set())

    def test_a_repair_comment_without_a_subject_is_refused(self):
        bad = {"attributes": {"judge": "owner", "lane": "repair", "text": "x"}}
        read, _ = self._events([], [bad])
        with mock.patch.object(card_live, "_live_events", side_effect=read), self.assertRaises(ValueError):
            card_live._held_repair_subjects()


class RepairBodyNamesTheSpellingItMergesIntoTests(unittest.TestCase):
    """C-CARD-POLISH1 W7 (owner 12-17): the card says 「`변종` → `대표`」 and the merge writes exactly
    that 대표 (door/engine: the group is merged INTO its most-used spelling)."""

    @staticmethod
    def _text(subject: str, variants: list[str]) -> str:
        from ohmyboring.i18n import ko

        repair = cc.Repair(subject=subject, variants=variants, rows=9, notes=3, change_rows=4, change_notes=2)
        block = card_view._repair_section_block(repair, ko.STRINGS)
        return block["text"]["text"]

    def test_the_dotted_trio_is_merged_into_the_dotted_spelling(self):
        text = self._text("claude.md", ["claude md", "claude-md", "claude.md"])
        self.assertTrue(text.startswith("`claude md`, `claude-md` → `claude.md`\n"), text)

    def test_the_spelling_it_merges_into_is_never_shown_as_the_one_that_changes(self):
        # sorted() puts `Claude_MD` first; listing it as a spelling that changes would be empty
        text = self._text("Claude_MD", ["Claude_MD", "claude md"])
        self.assertTrue(text.startswith("`claude md` → `Claude_MD`\n"), text)


class FoldSubjectTests(unittest.TestCase):
    def test_it_folds_like_the_engines_group_key(self):
        self.assertEqual(cc.fold_subject("  OH-my  Boring  DB "), "oh-my-boring-db")
        self.assertEqual(cc.fold_subject("a_b--c"), "a-b-c")
        # a dot counts like `-`, `_` and a space (C-CARD-POLISH1 W7, owner 12-17)
        self.assertEqual(cc.fold_subject("Claude.MD"), "claude-md")
        self.assertEqual(cc.fold_subject("claude.md"), cc.fold_subject("claude md"))


class WorkLineTests(unittest.TestCase):
    """C-CARD-POLISH1 W4: a project or a day the title already names is not said twice."""

    def test_the_project_and_day_ride_when_the_title_does_not_name_them(self) -> None:
        fields = {"project": "ds-pilot", "date": "2026-12-16T09:00:00", "title": "발표 주제 선정"}
        self.assertEqual(card_live._work_line(fields), "ds-pilot · 12-16 · 발표 주제 선정")

    def test_a_project_and_a_day_inside_the_title_are_left_out(self) -> None:
        title = "[FEDEV-1301] 시계 표시 정리 (ds-pilot, 2026-12-16)"
        fields = {"project": "ds-pilot", "date": "2026-12-16T09:00:00", "title": title}
        self.assertEqual(card_live._work_line(fields), title)

    def test_only_the_repeated_part_goes(self) -> None:
        fields = {"project": "ds-pilot", "date": "2026-12-16T09:00:00", "title": "정리 (ds-pilot)"}
        self.assertEqual(card_live._work_line(fields), "12-16 · 정리 (ds-pilot)")


if __name__ == "__main__":
    unittest.main()
