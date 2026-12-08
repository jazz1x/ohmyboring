"""엔티티 조회 시험 — 순수 함수(슬러그·인자·후보 순위·창·흔한 낱말)는 DB 없이, SQL 은 일회용 스키마에서.

슬러그 예시는 drudge/src/ingest.rs 시험(slugify_collapses_separators)에서 그대로 옮겼다.
Run: BORING_TEST_DATABASE_URL=postgresql://… python3 ohmyboring/registers/test_entity.py — 없으면 DB 시험만 건너뛴다.
"""

from __future__ import annotations

import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))

import psycopg  # noqa: E402

from ohmyboring.registers import entity  # noqa: E402
from ohmyboring.result import Err, Ok  # noqa: E402

DSN = os.environ.get("BORING_TEST_DATABASE_URL")
SCHEMA = "omb_entity_test"


def _e(id: str, notes: int = 5) -> entity.Entity:
    return entity.Entity(id, id.split(":")[0], id.split(":")[1], notes)


class SlugTests(unittest.TestCase):
    def test_pinned_to_ingest_rs(self):
        self.assertEqual(entity.slugify("macos keychain"), "macoskeychain")
        self.assertEqual(entity.slugify("macos_keychain"), "macoskeychain")
        self.assertEqual(entity.slugify("c++"), "cpp")

    def test_lowercase_and_aliases(self):
        self.assertEqual(entity.slugify("Handoff"), "handoff")
        self.assertEqual(entity.slugify("hand-off"), "handoff")
        self.assertEqual(entity.slugify("C#"), "csharp")
        self.assertEqual(entity.slugify("ASP.NET"), "aspdotnet")

    def test_non_ascii_is_dropped(self):
        self.assertEqual(entity.slugify("인계"), "")
        self.assertEqual(entity.slugify("rust 한글"), "rust")

    def test_stem_strips_one_suffix_and_keeps_short_words(self):
        self.assertEqual(entity.stem("handoffs"), "handoff")
        self.assertEqual(entity.stem("testing"), "test")
        self.assertEqual(entity.stem("tested"), "test")
        self.assertEqual(entity.stem("bus"), "bus")
        self.assertEqual(entity.stem("handoff"), "handoff")


class ArgsTests(unittest.TestCase):
    def _parse(self, args):
        return entity.parse_args(args)

    def test_exactly_one_of_name_or_text(self):
        for args in ({}, {"name": "a", "text": "b"}):
            self.assertEqual(
                self._parse(args), Err(entity.Rejected("exactly one of name or text is required"))
            )

    def test_limit_default_and_clamp(self):
        self.assertEqual(self._parse({"name": "x"}).value.limit, 10)
        self.assertEqual(self._parse({"name": "x", "limit": 0}).value.limit, 1)
        self.assertEqual(self._parse({"name": "x", "limit": 999}).value.limit, 50)
        self.assertEqual(self._parse({"text": "x", "limit": 7}).value.limit, 7)

    def test_bad_limit_and_empty_values_are_rejected(self):
        self.assertIsInstance(self._parse({"name": "x", "limit": "3"}), Err)
        self.assertIsInstance(self._parse({"name": "x", "limit": True}), Err)
        self.assertIsInstance(self._parse({"name": "  "}), Err)
        self.assertIsInstance(self._parse({"name": "인계"}), Err)

    def test_query_string_to_args(self):
        self.assertEqual(entity.args_from_query({"name": "a", "limit": "3"}), {"name": "a", "limit": 3})
        self.assertEqual(entity.args_from_query({"name": "a", "limit": "x"}), {"name": "a", "limit": "x"})


class CandidateTests(unittest.TestCase):
    def test_stem_then_prefix_then_contains(self):
        pool = [
            _e("concept:handoffprocess", 99),
            _e("concept:handoffs", 1),
            _e("concept:thehandoffs", 50),
            _e("concept:handoff", 7),
        ]
        ranked = entity.rank_candidates("handoff", pool)
        self.assertEqual(
            [(how, e.id) for how, e in ranked],
            [
                ("stem", "concept:handoffs"),
                ("prefix", "concept:handoffprocess"),
                ("contains", "concept:thehandoffs"),
            ],
            "자기 자신은 빠지고, 같은 어간 → 접두 → 포함 순",
        )

    def test_same_rank_prefers_more_notes_and_caps_at_five(self):
        pool = [_e(f"concept:docker{i}", i) for i in range(1, 9)]
        ranked = entity.rank_candidates("docker", pool)
        self.assertEqual(len(ranked), entity.CANDIDATE_LIMIT)
        self.assertEqual([e.note_count for _, e in ranked], [8, 7, 6, 5, 4])


class ExtractTests(unittest.TestCase):
    def test_windows_fold_one_to_four_tokens(self):
        w = entity.windows("Security-Guardrails with C++ and .NET")
        self.assertEqual(w["securityguardrails"], "Security Guardrails")
        self.assertEqual(w["cpp"], "C++")
        self.assertEqual(w["dotnet"], ".NET")
        self.assertNotIn("a", w)

    def test_windows_stop_at_four_tokens(self):
        w = entity.windows("a1 b2 c3 d4 e5")
        self.assertIn("a1b2c3d4", w)
        self.assertNotIn("a1b2c3d4e5", w)

    def test_body_pattern(self):
        self.assertEqual(entity.body_pattern("Global Judge"), "\\mglobal[^a-z0-9]*judge\\M")
        self.assertIsNone(entity.body_pattern("C++"))

    def test_common_word_is_dropped_but_tagged_one_stays(self):
        surfaces = {"main": "main", "handoff": "handoff", "rare": "rare"}
        found = [_e("concept:main", 2), _e("concept:handoff", 400), _e("concept:rare", 2)]
        body_notes = {"main": 4000, "handoff": 500}
        items, dropped = entity.extraction_of(found, surfaces, 10, body_notes)
        self.assertEqual([i["id"] for i in items], ["concept:handoff", "concept:rare"])
        self.assertEqual(dropped, 1)

    def test_unmeasured_body_frequency_never_drops(self):
        items, dropped = entity.extraction_of([_e("concept:c", 2)], {"c": "c"}, 10, {})
        self.assertEqual((len(items), dropped), (1, 0))

    def test_ranked_by_note_count_and_limited(self):
        surfaces = {"aa": "aa", "bb": "bb", "cc": "cc"}
        found = [_e("concept:aa", 3), _e("concept:bb", 9), _e("tool:cc", 5)]
        items, _ = entity.extraction_of(found, surfaces, 2, {})
        self.assertEqual([i["id"] for i in items], ["concept:bb", "tool:cc"])
        self.assertEqual(items[0]["matched"], "bb")

    def test_single_note_entities_are_not_established(self):
        items, _ = entity.extraction_of([_e("concept:aa", 1)], {"aa": "aa"}, 10, {})
        self.assertEqual(items, [])


@unittest.skipIf(DSN is None, "BORING_TEST_DATABASE_URL not set")
class EntityQueryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.conn = psycopg.connect(DSN, autocommit=True)
        with cls.conn.cursor() as cur:
            cur.execute(f"DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;")
            cur.execute(f"CREATE SCHEMA {SCHEMA};")
            cur.execute(f"SET search_path TO {SCHEMA}, pg_catalog, public;")
            cur.execute(
                "CREATE TABLE document (source_path text PRIMARY KEY, origin text NOT NULL DEFAULT 'personal',"
                " title text, updated_at timestamptz NOT NULL DEFAULT now());"
                " CREATE TABLE chunk (source_path text NOT NULL, chunk_idx int NOT NULL, content text NOT NULL);"
                " CREATE TABLE node (id text PRIMARY KEY, kind text NOT NULL, label text NOT NULL DEFAULT '');"
                " CREATE TABLE edge (src text NOT NULL, dst text NOT NULL, kind text NOT NULL);"
            )
            for i in range(1, 7):
                origin = "company" if i == 6 else "personal"
                cur.execute(
                    "INSERT INTO document VALUES (%s, %s, %s, %s)",
                    (f"/v/n{i}.md", origin, f"note {i}", f"2026-12-0{i} 00:00+00"),
                )
                # 본문 8장 중 handoff 는 태그된 노트에서만, main 은 모든 노트에서 나온다.
                body = "main " + ("handoff process" if i <= 3 else "")
                cur.execute("INSERT INTO chunk VALUES (%s, 0, %s)", (f"/v/n{i}.md", body))
            cur.execute(
                "INSERT INTO node VALUES ('concept:handoff','concept','Handoff'),"
                " ('concept:handoffs','concept','Handoffs'),('tool:git','tool','git'),"
                " ('concept:main','concept','main'),('concept:solo','concept','solo')"
            )
            edges = [(i, "concept:handoff", "about") for i in (1, 2, 3, 6)]
            edges += [(i, "tool:git", "uses") for i in (1, 2)]
            edges += [(i, "concept:main", "about") for i in (1, 2)]
            edges += [(1, "concept:handoffs", "about"), (1, "concept:solo", "about")]
            for i, dst, kind in edges:
                cur.execute("INSERT INTO edge VALUES (%s, %s, %s)", (f"doc:/v/n{i}.md", dst, kind))

    @classmethod
    def tearDownClass(cls):
        with cls.conn.cursor() as cur:
            cur.execute(f"DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;")
        cls.conn.close()

    def _answer(self, args: dict, ex: tuple[str, ...] = ("company",)) -> dict:
        match entity.parse_args(args):
            case Ok(parsed):
                pass
        match entity.answer(self.conn, parsed, ex):
            case Ok(payload):
                return payload
            case Err(message):
                self.fail(message)

    def test_find_counts_distinct_notes_and_respects_origin_policy(self):
        self.assertEqual(self._answer({"name": "Hand-Off"})["note_count"], 3)
        self.assertEqual(self._answer({"name": "handoff"}, ex=())["note_count"], 4)

    def test_find_lists_latest_notes_and_co_occurring(self):
        out = self._answer({"name": "handoff", "limit": 2})
        self.assertEqual([n["source_path"] for n in out["latest_notes"]], ["/v/n3.md", "/v/n2.md"])
        self.assertEqual(out["limit_applied"], 2)
        co = {c["id"]: c["shared_notes"] for c in out["co_occurring"]}
        self.assertEqual(co["tool:git"], 2)
        self.assertEqual(co["concept:main"], 2)

    def test_miss_gives_candidates_with_counts(self):
        out = self._answer({"name": "handof"})
        self.assertFalse(out["found"])
        self.assertEqual(out["candidates"][0]["id"], "concept:handoff")
        self.assertEqual(out["candidates"][0]["note_count"], 3)
        self.assertEqual(self._answer({"name": "zzzz"})["candidates"], [])

    def test_extract_drops_common_word_but_keeps_tagged_entity(self):
        text = "We did the main handoff process with git. solo too."
        out = self._answer({"text": text}, ex=())
        ids = [e["id"] for e in out["entities"]]
        self.assertIn("concept:handoff", ids)
        self.assertIn("tool:git", ids)
        self.assertNotIn("concept:solo", ids, "노트 1장짜리는 확립된 엔티티가 아니다")


if __name__ == "__main__":
    unittest.main()
