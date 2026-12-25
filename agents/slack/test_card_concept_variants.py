#!/usr/bin/env python3
"""C-ENTITY3-RS — concept-name suffix variants ride the card's repair lane.

The lane's rows come from the door's GET /repairs/concept-variants; a press on one is a POST
/repairs/concept-variants through the same effect list the claim-subject merge uses. Nothing
here sends to Slack: the card is built and the door is stubbed.

Run: python3 agents/slack/test_card_concept_variants.py
"""

import io
import json
import os
import sys
import unittest
import urllib.error
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))

import card  # noqa: E402
import card_effects  # noqa: E402
import card_live  # noqa: E402
import card_press as cp  # noqa: E402
import card_types as cc  # noqa: E402
import card_view as cv  # noqa: E402

OWNER = "U_OWNER"
CARD_TS = "1.0"
CARD_CH = "C1"

GROUP = {
    "subject": "handoff",
    "variants": ["handoff", "handoffs", "handoffing"],
    "rows": 9,
    "notes": 7,
    "canonical": "handoff",
    "members": ["handoff", "handoffs", "handoffing"],
}
SUBJECT_REPAIR = cc.Repair(
    subject="foodspring-front",
    variants=["foodspring front", "foodspring-front"],
    rows=3218,
    notes=212,
    change_rows=1100,
    change_notes=70,
)


def _concept() -> cc.Repair:
    return cc.Repair(**GROUP, kind="concept")


def _payload(action_id: str) -> dict:
    return {
        "type": "block_actions",
        "actions": [{"action_id": action_id, "value": ""}],
        "user": {"id": OWNER},
        "message": {"ts": CARD_TS},
        "channel": {"id": CARD_CH},
    }


class ViewTests(unittest.TestCase):
    def test_a_concept_row_says_what_changes_and_a_claim_subject_row_is_untouched(self):
        blocks = cv.build_blocks([], repairs=[SUBJECT_REPAIR, _concept()], repairs_total_groups=2, lang="ko")
        text = json.dumps(blocks, ensure_ascii=False)
        self.assertIn("개념 이름 합치기", text)
        self.assertIn("`handoffs`, `handoffing`", text)  # the names that change, never the canonical
        self.assertIn("`handoffs`, `handoffing` → `handoff`", text)
        self.assertIn("끝만 다른 개념 이름을 합칩니다 (노트 7개)", text)
        self.assertIn("이름 맞추기", text)  # the claim-subject row keeps its own label
        self.assertEqual(cv._repair_row_value(SUBJECT_REPAIR).get("kind"), None)
        self.assertEqual(cv._repair_row_value(_concept())["kind"], "concept")

    def test_a_done_concept_merge_names_the_notes_it_rewrote(self):
        done = cc.RepairDone(
            subject="handoff", deleted_rows=0, reread_notes=7, rewritten_notes=7, kind="concept"
        )
        block = cv._repair_verdict_block(
            cc.ButtonVerdict(idx=0, choice="do", user=OWNER, at="2026-12-09T00:00:00Z"),
            done,
            cv.card_i18n.STRINGS["ko"],
        )
        self.assertEqual(block["elements"][0]["text"], "✓ 합침 — 고친 노트 7 · 다시 읽는 노트 7")


class PressTests(unittest.TestCase):
    def test_the_button_value_round_trips_the_kind_into_the_effect(self):
        press = cp.parse_press(_payload("card:0:do"), owner_id=OWNER, row=cv._repair_row_value(_concept()))
        self.assertEqual(press.kind, "concept")
        self.assertEqual(cp.effects(press), [cc.ExecuteRepair(subject="handoff", kind="concept")])
        held = cp.effects(press.model_copy(update={"choice": "defer"}))
        self.assertEqual(held[0].fields["kind"], "concept")

    def test_an_old_claim_subject_value_has_no_kind_and_still_posts_the_old_merge(self):
        press = cp.parse_press(
            _payload("card:0:do"), owner_id=OWNER, row=cv._repair_row_value(SUBJECT_REPAIR)
        )
        self.assertEqual(press.kind, "subject")
        self.assertEqual(cp.effects(press), [cc.ExecuteRepair(subject="foodspring-front")])

    def test_run_hands_the_kind_only_when_it_is_not_the_old_one(self):
        calls = []

        def execute(*args):
            calls.append(args)
            return cc.RepairUnanswered(subject=args[0], reason="stub")

        card_effects.run(
            [cc.ExecuteRepair(subject="a"), cc.ExecuteRepair(subject="b", kind="concept")],
            lambda *_: None,
            lambda *_: None,
            execute,
        )
        self.assertEqual(calls, [("a",), ("b", "concept")])


class _Reply(io.BytesIO):
    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False


class DoorTests(unittest.TestCase):
    def setUp(self):
        patcher = mock.patch.dict(os.environ, {"BORING_DOOR_URL": "http://door.test"})
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_the_merge_posts_the_canonical_to_the_concept_route(self):
        seen = {}

        def urlopen(req, timeout):
            seen["url"] = req.full_url
            seen["body"] = json.loads(req.data)
            return _Reply(
                json.dumps(
                    {"canonical": "handoff", "rewritten_notes": 5, "reread_notes": 5, "owner_held": []}
                ).encode()
            )

        with mock.patch.object(card_effects.urllib.request, "urlopen", urlopen):
            done = card_effects._live_execute_repair("handoff", None, "concept")
        self.assertEqual(seen["url"], "http://door.test/repairs/concept-variants")
        self.assertEqual(seen["body"]["canonical"], "handoff")
        self.assertEqual(
            done,
            cc.RepairDone(
                subject="handoff", deleted_rows=0, reread_notes=5, rewritten_notes=5, kind="concept"
            ),
        )

    def test_a_refusal_comes_home_as_a_value_with_the_engines_reason(self):
        def urlopen(req, timeout):
            raise urllib.error.HTTPError(
                req.full_url, 404, "nf", {}, io.BytesIO(b'{"error": "no concept-variant group"}')
            )

        with mock.patch.object(card_effects.urllib.request, "urlopen", urlopen):
            out = card_effects._live_execute_repair("handoff", None, "concept")
        self.assertIsInstance(out, cc.RepairUnanswered)
        self.assertIn("404: no concept-variant group", out.reason)

    def test_the_read_goes_to_the_concept_route(self):
        with mock.patch.object(
            card_live, "_door_json", return_value={"groups": [], "total_groups": 0}
        ) as read:
            card_live._live_concept_repairs(50)
        read.assert_called_once_with("http://door.test/repairs/concept-variants?limit=50&plural=exclude")


def _collabs(**over) -> card.Collaborators:
    base = dict(
        fetch=lambda *_a, **_k: {},
        search=lambda s: [],
        read_note=lambda p: "",
        propose=lambda *_a, **_k: None,
        advice_written=lambda: [],
        send=lambda *_a, **_k: None,
        handover=lambda *_a, **_k: {},
        resolve=lambda *_a, **_k: None,
        approved=lambda h: [],
        record=lambda *_a, **_k: None,
        active_projects=lambda d: [],
        past_verdicts=lambda h: None,
        lang="ko",
    )
    return card.Collaborators(**{**base, **over})


class ReadRepairsTests(unittest.TestCase):
    def _read(self, **over):
        return card._nodes(_collabs(**over))["read_repairs"]({})

    def test_one_slot_of_the_lane_is_kept_for_the_concept_group(self):
        groups = [
            {"subject": f"s{i}", "variants": [f"S{i}", f"s{i}"], "rows": 2, "notes": 1} for i in range(5)
        ]
        judged = {
            (g["subject"], tuple(sorted(g["variants"]))): cc.RepairJudgment(
                subject=g["subject"], variants=g["variants"], verdict="same_name", reason="r"
            )
            for g in groups
        }
        out = self._read(
            repairs=lambda limit: {"groups": groups, "total_groups": 5},
            repair_judgments=lambda: judged,
            concept_repairs=lambda limit: {"groups": [GROUP], "total_groups": 213},
        )
        self.assertEqual(
            [(r.subject, r.kind) for r in out["repairs"]],
            [("s0", "subject"), ("s1", "subject"), ("handoff", "concept")],
        )
        self.assertEqual(out["repairs_total_groups"], 218)
        self.assertIsNone(out["repairs"][2].judgment)

    def test_a_held_concept_group_stays_off_and_a_claim_subject_hold_does_not_hide_it(self):
        read = lambda held: self._read(  # noqa: E731
            concept_repairs=lambda limit: {"groups": [GROUP], "total_groups": 1},
            held_repairs=lambda: held,
        )
        self.assertEqual(read({"concept:handoff"})["repairs"], [])
        self.assertEqual([r.subject for r in read({"handoff"})["repairs"]], ["handoff"])

    def test_no_concept_endpoint_data_leaves_the_lane_as_it_was(self):
        self.assertEqual(self._read()["repairs"], [])


#: C-MERGE-BATCH1 — what the door's GET sends when some bundles differ only by a plural.
PLURAL_BATCH = {
    "bundles": 192,
    "notes": 640,
    "examples": [{"to": "handoff", "from": ["handoffs"]}, {"to": "test", "from": ["tests", "testes"]}],
}
REST_GROUP = {
    "subject": "build",
    "variants": ["build", "building"],
    "rows": 4,
    "notes": 3,
    "canonical": "build",
    "members": ["build", "building"],
    "plural_only": False,
}
PLURAL_GROUP = {**GROUP, "plural_only": True}


def _batch_payload(groups) -> dict:
    return {"groups": groups, "total_groups": len(groups), "plural_batch": PLURAL_BATCH}


def _batch() -> cc.Repair:
    return cc.PluralBatchRepair(
        subject=cc.PLURAL_BATCH_SUBJECT,
        variants=["handoff", "handoffs", "test", "tests", "testes"],
        rows=192,
        notes=640,
        examples=["handoffs → handoff", "tests, testes → test"],
        kind="concept-plural",
    )


class BatchViewTests(unittest.TestCase):
    def test_the_batch_row_says_how_many_bundles_and_that_the_singular_stays(self):
        blocks = cv.build_blocks([], repairs=[_batch(), _concept()], repairs_total_groups=2, lang="ko")
        text = json.dumps(blocks, ensure_ascii=False)
        self.assertIn("복수형만 다른 개념 이름 한꺼번에 합치기", text)
        self.assertIn("192묶음", text)
        self.assertIn("노트 640개", text)
        self.assertIn("단수형", text)
        self.assertIn("handoffs → handoff", text)
        self.assertEqual(cv._repair_row_value(_batch())["kind"], "concept-plural")

    def test_every_language_has_the_three_batch_strings(self):
        for lang, strings in cv.card_i18n.STRINGS.items():
            for key in (
                "repair_tag_label_concept_plural",
                "repair_body_concept_plural",
                "repair_verdict_done_concept_plural",
            ):
                self.assertIn(key, strings, (lang, key))

    def test_a_done_batch_names_bundles_and_notes(self):
        done = cc.RepairDone(
            subject=cc.PLURAL_BATCH_SUBJECT,
            deleted_rows=0,
            reread_notes=600,
            rewritten_notes=600,
            kind="concept-plural",
            bundles=192,
        )
        block = cv._repair_verdict_block(
            cc.ButtonVerdict(idx=0, choice="do", user=OWNER, at="2026-12-22T00:00:00Z"),
            done,
            cv.card_i18n.STRINGS["ko"],
        )
        self.assertEqual(
            block["elements"][0]["text"], "✓ 합침 — 192묶음 · 고친 노트 600 · 다시 읽는 노트 600"
        )


class BatchPressTests(unittest.TestCase):
    def test_the_press_is_one_effect_that_asks_for_the_whole_batch(self):
        press = cp.parse_press(_payload("card:0:do"), owner_id=OWNER, row=cv._repair_row_value(_batch()))
        self.assertEqual(press.kind, "concept-plural")
        self.assertEqual(
            cp.effects(press),
            [cc.ExecuteRepair(subject=cc.PLURAL_BATCH_SUBJECT, kind="concept-plural")],
        )

    def test_holding_or_dropping_the_batch_merges_nothing(self):
        press = cp.parse_press(_payload("card:0:defer"), owner_id=OWNER, row=cv._repair_row_value(_batch()))
        out = cp.effects(press)
        self.assertEqual([e.effect for e in out], ["record"])
        self.assertEqual(out[0].fields["kind"], "concept-plural")


class BatchDoorTests(unittest.TestCase):
    def setUp(self):
        patcher = mock.patch.dict(os.environ, {"BORING_DOOR_URL": "http://door.test"})
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_the_press_posts_the_batch_marker_and_no_canonical(self):
        seen = {}

        def urlopen(req, timeout):
            seen["url"], seen["body"] = req.full_url, json.loads(req.data)
            seen["owner"] = {k.lower(): v for k, v in req.header_items()}.get("x-boring-owner-token")
            return _Reply(
                json.dumps(
                    {
                        "batch": "plural",
                        "bundles": 192,
                        "merged_bundles": 190,
                        "rewritten_notes": 600,
                        "reread_notes": 600,
                        "owner_held": [],
                    }
                ).encode()
            )

        with mock.patch.object(card_effects.urllib.request, "urlopen", urlopen):
            done = card_effects._live_execute_repair(cc.PLURAL_BATCH_SUBJECT, None, "concept-plural")
        self.assertEqual(seen["url"], "http://door.test/repairs/concept-variants")
        self.assertEqual(seen["body"], {"batch": "plural"})
        self.assertEqual(
            done,
            cc.RepairDone(
                subject=cc.PLURAL_BATCH_SUBJECT,
                deleted_rows=0,
                reread_notes=600,
                rewritten_notes=600,
                kind="concept-plural",
                bundles=190,
            ),
        )

    def test_a_refusal_comes_home_as_a_value(self):
        def urlopen(req, timeout):
            raise urllib.error.HTTPError(
                req.full_url, 403, "no", {}, io.BytesIO(b'{"error": "owner token required"}')
            )

        with mock.patch.object(card_effects.urllib.request, "urlopen", urlopen):
            out = card_effects._live_execute_repair(cc.PLURAL_BATCH_SUBJECT, None, "concept-plural")
        self.assertIsInstance(out, cc.RepairUnanswered)
        self.assertIn("403: owner token required", out.reason)


class BatchReadTests(unittest.TestCase):
    def _read(self, **over):
        return card._nodes(_collabs(**over))["read_repairs"]({})

    def test_the_batch_row_comes_first_then_the_rest_one_by_one(self):
        out = self._read(
            concept_repairs=lambda limit: _batch_payload([REST_GROUP, PLURAL_GROUP]),
        )
        self.assertEqual(
            [(r.subject, r.kind) for r in out["repairs"]],
            [(cc.PLURAL_BATCH_SUBJECT, "concept-plural"), ("build", "concept")],
        )
        batch = out["repairs"][0]
        self.assertEqual((batch.rows, batch.notes), (192, 640))
        self.assertEqual(batch.examples, ["handoffs → handoff", "tests, testes → test"])

    def test_reading_the_card_merges_nothing(self):
        def boom(*_a, **_k):
            raise AssertionError("a card read must not POST a merge")

        with mock.patch.object(card_effects.urllib.request, "urlopen", boom):
            self._read(concept_repairs=lambda limit: _batch_payload([REST_GROUP]))

    def test_a_plural_only_bundle_is_never_its_own_row(self):
        out = self._read(concept_repairs=lambda limit: _batch_payload([PLURAL_GROUP]))
        self.assertEqual([r.kind for r in out["repairs"]], ["concept-plural"])

    def test_no_plural_bundle_left_means_no_batch_row(self):
        payload = {"groups": [REST_GROUP], "total_groups": 1, "plural_batch": {**PLURAL_BATCH, "bundles": 0}}
        out = self._read(concept_repairs=lambda limit: payload)
        self.assertEqual([r.kind for r in out["repairs"]], ["concept"])

    def test_a_held_batch_stays_off(self):
        out = self._read(
            concept_repairs=lambda limit: _batch_payload([]),
            held_repairs=lambda: {cc.PLURAL_BATCH_SUBJECT},
        )
        self.assertEqual(out["repairs"], [])


if __name__ == "__main__":
    unittest.main()
