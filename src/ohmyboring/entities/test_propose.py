#!/usr/bin/env python3
"""고립 노트 개념 제안(C-ENTITY2) 시험 — 고르는 쪽 해석, 실행 루프, 반영·되돌리기, 그리고 작은 벡터의 순위.

Run: BORING_TEST_DATABASE_URL=postgresql://… python3 src/ohmyboring/entities/test_propose.py
순위·고립 판정 시험은 변수가 없으면 건너뛴다. 연결 안에 TEMP 표(chunk·edge·document)를 만들어 실표를
가린다 — 3차원 벡터, 연결이 닫히면 사라지고 실표는 읽지도 않는다.
Mutation targets: parse_picks 의 후보 필터 · MAX_PICKS 자르기 · revert 의 출처 목록 · 순위 정렬 방향.
"""

from __future__ import annotations

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parents[2]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from ohmyboring.entities import propose  # noqa: E402
from ohmyboring.result import Err, Ok  # noqa: E402

DSN = os.environ.get("BORING_TEST_DATABASE_URL")
CANDS = ["alpha", "beta", "gamma"]


def picks_of(reply: str, cands=CANDS):
    match propose.parse_picks(reply, cands):
        case Ok(value):
            return value
        case Err(failure):
            return failure


class ParsePicksTests(unittest.TestCase):
    def test_keeps_only_slugs_from_the_candidate_list(self):
        self.assertEqual(picks_of('{"picks": ["alpha", "invented", "gamma"]}'), ["alpha", "gamma"])

    def test_fenced_json_and_trailing_prose(self):
        self.assertEqual(picks_of('```json\n{"picks": ["beta"]}\n```'), ["beta"])
        self.assertEqual(picks_of('{"picks": ["beta"]} that is all'), ["beta"])

    def test_empty_picks_is_a_valid_answer(self):
        self.assertEqual(picks_of('{"picks": []}'), [])

    def test_at_most_four_and_no_duplicates(self):
        cands = ["a", "b", "c", "d", "e", "f"]
        self.assertEqual(picks_of('{"picks": ["a","a","b","c","d","e","f"]}', cands), ["a", "b", "c", "d"])

    def test_non_string_entries_are_dropped(self):
        self.assertEqual(picks_of('{"picks": [1, null, "alpha", ["beta"]]}'), ["alpha"])

    def test_garbage_is_a_typed_failure(self):
        self.assertEqual(picks_of("I cannot help with that").kind, "no_json")
        self.assertEqual(picks_of("").kind, "no_json")
        self.assertEqual(picks_of('{"picks": "alpha"}').kind, "bad_picks")
        self.assertEqual(picks_of('{"other": []}').kind, "bad_picks")
        self.assertEqual(picks_of('["alpha"]').kind, "no_json")


class PromptTests(unittest.TestCase):
    def test_shuffle_is_stable_per_note_and_keeps_every_candidate(self):
        a = propose.shuffled(CANDS * 3, "/vault/wiki/x.md")
        self.assertEqual(a, propose.shuffled(CANDS * 3, "/vault/wiki/x.md"))
        self.assertEqual(sorted(a), sorted(CANDS * 3))

    def test_prompt_carries_title_excerpt_and_candidates(self):
        p = propose.build_prompt("T", "body text", ["alpha", "beta"])
        self.assertIn("제목: T", p)
        self.assertIn("body text", p)
        self.assertTrue(p.endswith("CANDIDATES: alpha, beta"))

    def test_strip_frontmatter(self):
        self.assertEqual(propose.strip_frontmatter("---\ntitle: x\n---\n\nbody"), "body")
        self.assertEqual(propose.strip_frontmatter("no front"), "no front")


class RunTests(unittest.TestCase):
    def deps(self, reply):
        return propose.Deps(
            rank=lambda p: (
                Err(propose.Failure("no_embedding", p))
                if p.endswith("noemb.md")
                else Ok([("alpha", 0.9), ("beta", 0.5)])
            ),
            excerpt=lambda p: Ok(("T", "body")),
            ask=reply,
            model="m",
        )

    def test_one_failed_note_does_not_stop_the_run_and_resume_skips_done(self):
        replies = iter(
            [Ok('{"picks": ["alpha"]}'), Err(propose.Failure("llm_unreachable", "down")), Ok("junk")]
        )
        deps = self.deps(lambda _prompt: next(replies))
        with tempfile.TemporaryDirectory() as d:
            out = Path(d) / "p.jsonl"
            stats = propose.run_proposals(["/a.md", "/noemb.md", "/b.md", "/c.md"], deps, out)
            self.assertEqual(stats, {"processed": 4, "with_picks": 1, "picks": 1, "errors": 3})
            lines = [json.loads(x) for x in out.read_text().splitlines()]
            self.assertEqual([x["source_path"] for x in lines], ["/a.md", "/noemb.md", "/b.md", "/c.md"])
            self.assertEqual(lines[0]["picks"], ["alpha"])
            self.assertEqual(lines[0]["candidates"], ["alpha", "beta"])
            self.assertEqual(lines[1]["error"]["kind"], "no_embedding")
            self.assertEqual(lines[2]["error"]["kind"], "llm_unreachable")
            self.assertIsNone(lines[2]["picks"])
            self.assertEqual(lines[3]["error"]["kind"], "no_json")
            done = propose.already_done(out)
            self.assertEqual(done, {"/a.md", "/noemb.md", "/b.md", "/c.md"})
            self.assertEqual(
                propose.select_paths(["/a.md", "/z.md", "/y.md"], done, None, None), ["/z.md", "/y.md"]
            )

    def test_limit_and_seed(self):
        paths = [f"/{i}.md" for i in range(20)]
        self.assertEqual(propose.select_paths(paths, set(), 3, None), paths[:3])
        a = propose.select_paths(paths, set(), 5, 7)
        self.assertEqual(a, propose.select_paths(paths, set(), 5, 7))
        self.assertNotEqual(a, paths[:5])

    def test_resume_tolerates_a_torn_last_line(self):
        with tempfile.TemporaryDirectory() as d:
            out = Path(d) / "p.jsonl"
            out.write_text('{"source_path": "/a.md"}\n{"source_pa', encoding="utf-8")
            self.assertEqual(propose.already_done(out), {"/a.md"})


NOTE = """---
id: n1
title: 노트
concepts:
- existing
tags:
- t
claims:
- subject: s
  predicate: p
---

body
"""
NOTE_NO_CONCEPTS = "---\nid: n2\ntags:\n- t\n---\n\nbody\n"


class ApplyRevertTests(unittest.TestCase):
    def roundtrip(self, text, picks):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "n.md"
            f.write_text(text, encoding="utf-8")
            self.assertEqual(propose.apply_file(f, picks), Ok(True))
            applied = f.read_text(encoding="utf-8")
            self.assertEqual(propose.revert_file(f), Ok(True))
            return applied, f.read_text(encoding="utf-8")

    def test_apply_adds_after_existing_and_records_only_the_added(self):
        applied, reverted = self.roundtrip(NOTE, ["existing", "new1", "new2"])
        self.assertIn("concepts:\n- existing\n- new1\n- new2\ntags:", applied)
        self.assertIn("concepts_proposed:\n- new1\n- new2\n", applied)
        self.assertIn("concepts_proposed_by: entity-propose", applied)
        self.assertEqual(reverted, NOTE)

    def test_apply_creates_the_key_when_absent_and_revert_removes_it(self):
        applied, reverted = self.roundtrip(NOTE_NO_CONCEPTS, ["x"])
        self.assertIn("concepts:\n- x\nconcepts_proposed:\n- x\n", applied)
        self.assertEqual(reverted, NOTE_NO_CONCEPTS)

    def test_empty_inline_concepts_comes_back_as_empty_inline(self):
        empty = "---\nid: n3\nconcepts: []\ntags:\n- t\n---\n\nbody\n"
        applied, reverted = self.roundtrip(empty, ["x"])
        self.assertIn("concepts:\n- x\n", applied)
        self.assertEqual(reverted, empty)

    def test_body_is_untouched(self):
        applied, _ = self.roundtrip(NOTE, ["new1"])
        self.assertTrue(applied.endswith("---\n\nbody\n"))

    def test_second_apply_is_refused_until_reverted(self):
        match propose.apply_picks(propose.apply_picks(NOTE, ["a"]).value, ["b"]):
            case Err(f):
                self.assertEqual(f.kind, "already_proposed")
            case other:
                self.fail(other)

    def test_nothing_new_leaves_the_text_alone(self):
        self.assertEqual(propose.apply_picks(NOTE, ["existing"]), Ok(NOTE))

    def test_revert_without_provenance_is_a_noop_and_keeps_hand_edits(self):
        self.assertEqual(propose.revert_picks(NOTE), Ok(NOTE))
        applied = propose.apply_picks(NOTE, ["new1"]).value.replace("- existing", "- existing\n- by_hand")
        reverted = propose.revert_picks(applied).value
        self.assertIn("- by_hand", reverted)
        self.assertNotIn("new1", reverted)

    def test_inline_list_is_read_and_unreadable_shapes_fail_typed(self):
        inline = "---\nconcepts: [a, b]\n---\nbody"
        self.assertIn("- a\n- b\n- c\n", propose.apply_picks(inline, ["c"]).value)
        match propose.apply_picks("---\nconcepts: scalar\n---\nbody", ["c"]):
            case Err(f):
                self.assertEqual(f.kind, "unsupported_frontmatter")
            case other:
                self.fail(other)
        match propose.apply_picks("no front", ["c"]):
            case Err(f):
                self.assertEqual(f.kind, "no_frontmatter")
            case other:
                self.fail(other)


@unittest.skipIf(DSN is None, "BORING_TEST_DATABASE_URL unset — DB test skipped")
class RankingTests(unittest.TestCase):
    """x축 개념 둘·y축 개념 둘·한 문서만 건 개념 하나, 고립 문서 셋(x 쪽·y 쪽·벡터 없음)."""

    def setUp(self):
        import psycopg

        self.conn = psycopg.connect(DSN, autocommit=True)
        self.cur = self.conn.cursor()
        self.cur.execute("CREATE TEMP TABLE document (source_path text, title text)")
        self.cur.execute(
            "CREATE TEMP TABLE chunk (source_path text, chunk_idx int, content text, embedding vector(3))"
        )
        self.cur.execute("CREATE TEMP TABLE edge (src text, dst text, kind text)")
        docs = {
            "/ax1": "[1,0.1,0]", "/ax2": "[1,-0.1,0]", "/by1": "[0.1,1,0]", "/by2": "[-0.1,1,0]",
            "/solo": "[0,0,1]", "/iso_x": "[0.9,0.2,0]", "/iso_y": "[0.2,0.9,0]",
        }  # fmt: skip
        for p, v in docs.items():
            self.cur.execute("INSERT INTO document VALUES (%s, %s)", (p, p))
            self.cur.execute("INSERT INTO chunk VALUES (%s, 0, %s, %s::vector)", (p, f"body of {p}", v))
        self.cur.execute("INSERT INTO document VALUES ('/iso_none', 'none')")
        for src, dst in [
            ("/ax1", "xa"), ("/ax2", "xa"), ("/ax1", "xb"), ("/ax2", "xb"),
            ("/by1", "ya"), ("/by2", "ya"), ("/solo", "lonely"),
        ]:  # fmt: skip
            self.cur.execute("INSERT INTO edge VALUES (%s, %s, 'about')", (f"doc:{src}", f"concept:{dst}"))
        self.cur.execute("INSERT INTO edge VALUES ('doc:/ax1', 'tag:t', 'tagged')")

    def tearDown(self):
        self.conn.close()

    def test_established_concepts_need_two_docs(self):
        self.assertEqual(propose.build_concept_tables(self.cur), 3)

    def test_isolated_are_docs_without_an_established_concept(self):
        propose.build_concept_tables(self.cur)
        self.assertEqual(propose.isolated_paths(self.cur), ["/iso_none", "/iso_x", "/iso_y", "/solo"])

    def test_nearest_concepts_first_and_k_cut(self):
        propose.build_concept_tables(self.cur)
        x = propose.rank_candidates(self.cur, "/iso_x", 3).value
        self.assertEqual([s for s, _ in x][:2], ["xa", "xb"])
        self.assertEqual(x[2][0], "ya")
        self.assertGreater(x[0][1], x[2][1])
        y = propose.rank_candidates(self.cur, "/iso_y", 1).value
        self.assertEqual([s for s, _ in y], ["ya"])

    def test_doc_without_vectors_is_a_typed_failure(self):
        propose.build_concept_tables(self.cur)
        match propose.rank_candidates(self.cur, "/iso_none", 3):
            case Err(f):
                self.assertEqual(f.kind, "no_embedding")
            case other:
                self.fail(other)

    def test_excerpt_joins_chunks_without_frontmatter(self):
        self.cur.execute("INSERT INTO chunk VALUES ('/ax1', 1, 'second', '[1,0,0]')")
        self.cur.execute(
            "UPDATE chunk SET content = E'---\\nid: z\\n---\\nfirst' WHERE source_path = '/ax1' AND chunk_idx = 0"
        )
        self.assertEqual(propose.note_excerpt(self.cur, "/ax1"), Ok(("/ax1", "first\nsecond")))
        match propose.note_excerpt(self.cur, "/iso_none"):
            case Err(f):
                self.assertEqual(f.kind, "no_body")
            case other:
                self.fail(other)


if __name__ == "__main__":
    unittest.main()
