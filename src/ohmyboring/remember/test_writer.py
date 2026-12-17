#!/usr/bin/env python3
"""remember 쓰기 시험 — 문 안의 파이썬 쓰기 길(writer.py)이 엔진 remember 와 같은 결정·같은
행·같은 응답을 내는지 가짜 연결(문자 그대로의 SQL 기록)·임시 볼트·가짜 임베딩으로 본다.

Run: python3 ohmyboring/remember/test_writer.py   (no pytest dependency)

갈래별: 새 노트(번호 max+1·파일·행·간선·claim·사건) · 걸너뜀(아무것도 안 씀, 응답 duplicate)
· 대체(supersedes 간선 + 다시 말한 슬롯만 닫는 부분 봉인 SQL) · 이름한 교정(unknown 세기)
· PII 차단(쓰기 0) · owner 거절(쓰기 0, owner_supersede_refused 사건) · 응답 모양.

Mutation targets: 기본값·max+1·부분 봉인·PII 게이트·owner 거절·응답 문장을 바꾸는 변이가
각각 여기서 사망 확인. E3c-2 시간 칸 — claim 임베딩·연결+커밋·근접 문서·사건 기록·디스크
훑기 파싱을 칸에서 빼는 변이는 test_elapsed_boxes_sum_to_total·
test_claim_embeds_counted_in_embedding_box·test_nearest_and_event_elapsed_boxes_recorded·
test_disk_fallback_scan_parse_is_counted 에서 사망 확인. 문의 스위치 갈래(기본 engine)는
agents/door/test_door.py 가 본다.
"""

from __future__ import annotations

import hashlib
import os
import shutil
import sys
import tempfile
import time
import unittest
from datetime import UTC, datetime
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[3]
for path in (ROOT / "src", ROOT / "agents" / "shared"):
    if str(path) not in sys.path:
        sys.path.insert(0, str(path))

from vault_note import split_frontmatter  # noqa: E402

from ohmyboring.remember import dedup as dedup_mod  # noqa: E402
from ohmyboring.remember import writer  # noqa: E402
from ohmyboring.remember.parse import Claim  # noqa: E402
from ohmyboring.remember.render import render_wiki_note  # noqa: E402
from ohmyboring.result import Err, Ok  # noqa: E402

_DIM = 1024


class _FakeCursor:
    """문자 그대로의 SQL 과 파라미터를 기록하고, 핸들러가 낸 행을 fetch 로 돌려준다."""

    def __init__(self, handler, log: list) -> None:
        self._handler = handler
        self._log = log
        self._rows: list = []

    def execute(self, sql, params=None):
        self._log.append((sql, params))
        self._rows = self._handler(sql, params)
        return self

    def fetchone(self):
        return self._rows[0] if self._rows else None

    def fetchall(self):
        return list(self._rows)

    def __enter__(self):
        return self

    def __exit__(self, *args):
        return False


class _FakeConn:
    def __init__(self, handler, log: list) -> None:
        self._handler = handler
        self._log = log
        self.exited = False

    def cursor(self):
        return _FakeCursor(self._handler, self._log)

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.exited = True
        return False


def _sha_rows(log, params, sha_by_path) -> list:
    """document INSERT 가 기록된 경로는 그 뒤의 sha 조회에 보인다(문 안의 진짜와 같이)."""
    sha = (sha_by_path or {}).get(params["path"])
    if sha:
        return [(sha,)]
    for stmt, stmt_params in reversed(log):
        if stmt.startswith("INSERT INTO document") and stmt_params["path"] == params["path"]:
            return [(stmt_params["sha"],)]
    return []


def _handler(  # noqa: PLR0913
    log, doc_paths=(), sha_by_path=None, owner_paths=(), claim_rows=(), seal_rows=()
):
    """SELECT 별 정해진 답 — 나머지는 영향 없는 빈 결과. seal_rows 는 봉인 뒤 은퇴 목록 읽기가 돌려줄 행."""

    def handle(sql, params):
        rows: list = []
        if "ORDER BY c.subject, c.predicate" in sql:
            rows = list(seal_rows)
        elif "AND author = 'owner'" in sql:
            rows = [(p,) for p in owner_paths]
        elif sql.startswith("SELECT source_path FROM document"):
            rows = [(p,) for p in doc_paths]
        elif sql.startswith("SELECT sha FROM document"):
            rows = _sha_rows(log, params, sha_by_path)
        elif sql.startswith("SELECT 1 FROM claim"):
            rows = list(claim_rows)
        return rows

    return handle


def _embed(text: str):
    return Ok([0.001] * _DIM)


#: E3c-2 시간 칸 시험들이 싣는 같은 모양의 쓰기 — 새 노트·claim 4개·조각 1개(운영 두 건과 같다).
_WRITE_ARGS = {
    "title": "E3c-2 시간 시험",
    "body": "본문이다. " * 8,
    "tags": ["e3c2"],
    "tools": ["Python"],
    "concepts": ["door"],
    "claims": [
        {
            "subject": "Door",
            "predicate": "times",
            "value": "모든 구간",
            "kind": "fact",
            "confidence": "certain",
        },
        {
            "subject": "Door",
            "predicate": "counts",
            "value": "claim 임베딩",
            "kind": "fact",
            "confidence": "certain",
        },
        {
            "subject": "Door",
            "predicate": "prefers",
            "value": "일회용 장소",
            "kind": "preference",
            "confidence": "likely",
        },
        {
            "subject": "Door",
            "predicate": "avoids",
            "value": "운영 기록",
            "kind": "intent",
            "confidence": "likely",
        },
    ],
    "author": "agent:tester",
}


class _Events:
    def __init__(self) -> None:
        self.rows: list[tuple] = []

    def append(self, component, event, status, **fields):
        self.rows.append((component, event, status, fields))
        return True

    def by_event(self, name: str) -> list[dict]:
        return [{"status": status, **fields} for (_c, event, status, fields) in self.rows if event == name]


class WriterCase(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = Path(tempfile.mkdtemp(prefix="e3c1-writer-"))
        self.vault = str(self._tmp / "vault")
        os.makedirs(os.path.join(self.vault, "wiki"))
        os.makedirs(os.path.join(self.vault, "rules"))
        self.sql: list[tuple] = []
        self.events = _Events()

    def p(self, name: str) -> str:
        """문 안의 진짜 경로 규약 — writer가 낼 절대 경로(임시 볼트 기준)."""
        return os.path.join(self.vault, "wiki", name)

    def tearDown(self) -> None:
        shutil.rmtree(self._tmp, ignore_errors=True)

    # ── helpers ──────────────────────────────────────────────────────────────

    def deps(  # noqa: PLR0913
        self,
        handler=None,
        *,
        is_owner=False,
        scanner=None,
        embed=None,
        nearest_document=None,
        append_event=None,
        connect=None,
        doc_paths=(),
        **handler_kw,
    ):
        handler = handler or _handler(self.sql, doc_paths=doc_paths, **handler_kw)
        return writer.WriterDeps(
            vault_dir=self.vault,
            connect=connect or (lambda: _FakeConn(handler, self.sql)),
            read_note=lambda vault, note_id: _read_note(vault, note_id),
            split_frontmatter=split_frontmatter,
            list_notes=lambda: sorted(
                name[: -len(".md")]
                for name in os.listdir(os.path.join(self.vault, "wiki"))
                if name.endswith(".md")
            ),
            pii_scanner=scanner,
            is_owner=is_owner,
            nearest_document=nearest_document or (lambda text, exclude: Ok(None)),
            embed=embed or _embed,
            append_event=append_event or self.events.append,
            clock=lambda: datetime(2026, 10, 2, tzinfo=UTC),
        )

    def write(self, arguments, deps=None, route="remember"):
        request = writer.WriteRequest(
            route=route, arguments=arguments, omb_session_id=arguments.get("omb_session_id")
        )
        return writer.run_write(request, deps or self.deps())

    def seed_note(self, note_id: str, title: str, body: str, **front) -> str:
        """임시 볼트에 디스크 노트 하나 — 중복 문 스캔이 읽는 것."""
        wiki_id = note_id
        defaults = dict(
            title=title,
            kind="note",
            origin="personal",
            project="",
            date="2026-09-30",
            tags=(),
            tools=(),
            concepts=(),
            claims=(),
            sources=(),
            omb_session_id=None,
            author="unknown",
        )
        defaults.update(front)
        from ohmyboring.remember.parse import FrontMatter

        fm = FrontMatter(**defaults)
        text = render_wiki_note(wiki_id, fm, body)
        path = os.path.join(self.vault, "wiki", f"{wiki_id}.md")
        with open(path, "w", encoding="utf-8") as handle:
            handle.write(text)
        return f"/vault/wiki/{wiki_id}.md"

    def sql_with(self, needle: str) -> list[tuple]:
        return [(sql, params) for (sql, params) in self.sql if needle in sql]

    def written_files(self) -> list[str]:
        return sorted(os.listdir(os.path.join(self.vault, "wiki")))

    def block_rule(self) -> None:
        """PII block 규칙 하나 — SECRET+digits 를 막는다."""
        rules = Path(self.vault) / "rules" / "pii.yaml"
        rules.write_text(
            "version: '1.0'\n"
            "policy:\n"
            "  default_action: flag\n"
            "rules:\n"
            "  - name: block_test\n"
            "    regex: 'SECRET\\d+'\n"
            "    action: block\n"
            "    severity: critical\n"
            "    reason: 시험 차단 규칙\n",
            encoding="utf-8",
        )
        from ohmyboring.remember.pii import load_from_vault

        match load_from_vault(self.vault):
            case Ok(scanner):
                self._scanner = scanner
            case Err(reason):
                self.fail(f"pii fixture: {reason}")

    # ── 새 노트 ──────────────────────────────────────────────────────────────

    def test_stored_writes_note_rows_edges_claims_and_events(self):
        args = {
            "title": "E3c-1 저장 시험",
            "body": "본문이다. ## 검증\n명령 결과를 기록한다.",
            "tags": ["e3c1"],
            "tools": ["Python", "FastAPI"],
            "concepts": ["door"],
            "claims": [
                {
                    "subject": "Door",
                    "predicate": "Writes",
                    "value": "notes",
                    "kind": "fact",
                    "confidence": "certain",
                }
            ],
            "author": "agent:tester",
        }
        deps = self.deps()
        outcome = self.write(args, deps)
        self.assertIsInstance(outcome, writer.Written)
        assert isinstance(outcome, writer.Written)
        self.assertEqual(outcome.wiki_id, "wiki-00000000001")
        self.assertIsNone(outcome.duplicate)
        self.assertEqual((outcome.supersedes, outcome.unknown), (0, 0))
        self.assertEqual(
            outcome.message,
            "remembered → wiki/wiki-00000000001.md · chunks 1 · graph(tools 2 concepts 1 claims 1) — recallable now",
        )

        # 파일 — id·날짜(시계 주입)·relates_to 빈 칸·author.
        note_path = os.path.join(self.vault, "wiki", "wiki-00000000001.md")
        self.assertEqual(self.written_files(), ["wiki-00000000001.md"])
        text = Path(note_path).read_text(encoding="utf-8")
        self.assertIn("id: wiki-00000000001", text)
        self.assertIn("date: '2026-10-02'", text)
        self.assertIn("relates_to: []", text)
        self.assertIn("author: agent:tester", text)

        # document 행 — sha 는 파일 내용 해시(읽어 온 것과 같아야 sync 가 0 변경으로 본다).
        doc = self.sql_with("INSERT INTO document")[0][1]
        self.assertEqual(doc["path"], self.p("wiki-00000000001.md"))
        self.assertEqual(doc["title"], "E3c-1 저장 시험")
        self.assertEqual(doc["author"], "agent:tester")
        self.assertEqual(doc["tags"], ["e3c1"])
        sha = hashlib.sha256(text.encode("utf-8")).hexdigest()
        self.assertEqual(doc["sha"], sha)

        # chunk 행 — path#0, 본문 그대로, 이어 prune.
        chunks = self.sql_with("INSERT INTO chunk")
        self.assertEqual(len(chunks), 1)
        self.assertEqual(chunks[0][1]["id"], f"{self.p('wiki-00000000001.md')}#0")
        self.assertIn("본문이다.", chunks[0][1]["content"])
        prunes = self.sql_with("DELETE FROM chunk")
        self.assertEqual(prunes[0][1]["from_idx"], 1)

        # 간선 — uses 둘·about 하나·claims 하나·tagged 하나, 프로젝트 없어 in_project 없음.
        edges = [p for (_s, p) in self.sql_with("INSERT INTO edge")]
        kinds = sorted((e["kind"], e["dst"]) for e in edges)
        self.assertIn(("uses", "tool:python"), kinds)
        self.assertIn(("uses", "tool:fastapi"), kinds)
        self.assertIn(("about", "concept:door"), kinds)
        self.assertIn(("claims", "claim:door:writes"), kinds)
        self.assertIn(("tagged", "topic:e3c1"), kinds)
        self.assertNotIn("in_project", [k for k, _ in kinds])

        # claim 행 — 캐논 슬롯·era unanchored·fact 봉인은 fact 범위 SQL.
        claim = self.sql_with("INSERT INTO claim")[0][1]
        self.assertEqual(claim["subject"], "door")
        self.assertEqual(claim["predicate"], "writes")
        self.assertEqual(claim["kind"], "fact")
        self.assertEqual(claim["confidence"], "certain")
        self.assertIsNone(claim["anchor"])
        self.assertEqual(len(self.sql_with("seal old claims")), 0)
        self.assertTrue(self.sql_with("FROM (SELECT c.subject, c.predicate, max(c.valid_from)"))
        self.assertTrue(self.sql_with("SET superseded_at = NULL"))

    def test_stored_emits_dedup_and_written_events(self):
        args = {
            "title": "E3c-1 저장 시험",
            "body": "본문이다. ## 검증\n명령 결과를 기록한다.",
            "tags": ["e3c1"],
            "tools": ["Python", "FastAPI"],
            "concepts": ["door"],
            "claims": [
                {
                    "subject": "Door",
                    "predicate": "Writes",
                    "value": "notes",
                    "kind": "fact",
                    "confidence": "certain",
                }
            ],
            "author": "agent:tester",
        }
        self.write(args)
        # 사건 — dedup_decision(엔진 이름·모양) + remember_written(대조가 남는 한 줄).
        dedup = self.events.by_event("dedup_decision")
        self.assertEqual(len(dedup), 1)
        self.assertEqual(dedup[0]["status"], "stored")
        self.assertNotIn("existing_score", dedup[0])
        self.assertEqual(dedup[0]["replace_min_delta"], 8)
        self.assertIn("incoming_score", dedup[0])
        written_events = self.events.by_event("remember_written")
        self.assertEqual(len(written_events), 1)
        event = written_events[0]
        self.assertEqual(event["decision"], "stored")
        self.assertEqual(event["source_path"], self.p("wiki-00000000001.md"))
        self.assertEqual(event["chunks"], 1)
        self.assertEqual(event["edges"], 4)
        self.assertEqual(event["claims"], 1)
        self.assertTrue(event["relates_to"].startswith("deferred"), event["relates_to"])
        for key in (
            "elapsed_total_s",
            "elapsed_embedding_s",
            "elapsed_db_s",
            "elapsed_vault_s",
            "elapsed_parse_s",
        ):
            self.assertIn(key, event)

    def test_elapsed_boxes_sum_to_total(self):
        """칸들의 합이 전체를 설명한다 — 잰 밖에 둔 구간이 남지 않는다(E3c-2).

        각 면이 재기 쉽게 지연되는 목을 싣고, 사건 칸의 합과 전체의 차가 0.1s 를
        넘지 않는지 본다. claim 임베딩·연결+커밋·근접 문서·사건 기록을 칸에서 빼는
        변이에서 이 시험이 red 가 된다."""

        def sleepy_embed(text):
            time.sleep(0.03)
            return Ok([0.001] * _DIM)

        def sleepy_nearest(text, exclude):
            time.sleep(0.04)
            return Ok(None)

        class _SleepyConn(_FakeConn):
            def __exit__(self, *args):
                time.sleep(0.12)  # commit/rollback 시간 — DB 칸에 잡혀야 한다
                return super().__exit__(*args)

        def sleepy_append(component, event, status, **fields):
            time.sleep(0.004)
            return self.events.append(component, event, status, **fields)

        deps = self.deps(
            embed=sleepy_embed,
            nearest_document=sleepy_nearest,
            append_event=sleepy_append,
            connect=lambda: _SleepyConn(_handler(self.sql), self.sql),
        )
        outcome = self.write(_WRITE_ARGS, deps)
        self.assertIsInstance(outcome, writer.Written)
        event = self.events.by_event("remember_written")[0]
        columns = sum(
            event[key]
            for key in (
                "elapsed_embedding_s",
                "elapsed_db_s",
                "elapsed_vault_s",
                "elapsed_parse_s",
                "elapsed_nearest_s",
                "elapsed_event_s",
            )
        )
        gap = event["elapsed_total_s"] - columns
        self.assertLessEqual(abs(gap), 0.1, f"칸 합({columns:.3f})이 전체({event['elapsed_total_s']})를 설명")

    def test_claim_embeds_counted_in_embedding_box(self):
        """임베딩 칸은 claim 임베딩까지 — claim 마다 따로 부르는 임베딩이 칸 밖에 있던 것을 본다."""

        calls = {"n": 0}

        def counting_sleepy_embed(text):
            calls["n"] += 1
            time.sleep(0.02)
            return Ok([0.001] * _DIM)

        self.write(_WRITE_ARGS, self.deps(embed=counting_sleepy_embed))
        self.assertEqual(calls["n"], 5, "청크 1 + claim 4")
        event = self.events.by_event("remember_written")[0]
        self.assertGreaterEqual(
            event["elapsed_embedding_s"], 0.07, "claim 4건의 임베딩(≥80ms)이 임베딩 칸에 잡힌다"
        )

    def test_nearest_and_event_elapsed_boxes_recorded(self):
        """근접 문서 프로브와 사건 기록의 칸이 있고, 각각의 지연을 담는다."""
        sleeps = {"nearest": 0.0, "events": 0}

        def sleepy_nearest(text, exclude):
            time.sleep(0.03)
            sleeps["nearest"] += 1
            return Ok(None)

        def sleepy_append(component, event, status, **fields):
            time.sleep(0.005)
            sleeps["events"] += 1
            return self.events.append(component, event, status, **fields)

        self.write(_WRITE_ARGS, self.deps(nearest_document=sleepy_nearest, append_event=sleepy_append))
        event = self.events.by_event("remember_written")[0]
        self.assertGreaterEqual(event["elapsed_nearest_s"], 0.025)
        self.assertGreaterEqual(
            event["elapsed_event_s"], 0.004, "dedup_decision 기록 시간이 사건 칸에 잡힌다"
        )
        self.assertGreaterEqual(sleeps["nearest"], 1)
        self.assertGreaterEqual(sleeps["events"], 2, "dedup_decision + remember_written")

    def test_duplicate_scan_counted_in_vault_box(self):
        """중복 문 스캔(파일 갈래의 세션 추정 — 후보 본문 마다 토큰 집합 계산)이 볼트 칸에 잡힌다.

        요청에 omb_session_id 가 있으면 세션 추정이 후보 본문을 토큰화한다 — 운영에서 이
        시간이 칸 밖에 있어 잔차 0.6~0.7s 로 샜다(E3c-2, omb_session_id 유무와 잔차의
        상관으로 확인). 스캔을 칸에서 빼는 변이에서 이 시험이 red 가 된다."""
        self.seed_note("wiki-0001", "기존 하나", "본문 " * 50, omb_session_id="sess-a")
        self.seed_note("wiki-0002", "기존 둘", "다른 본문 " * 50, omb_session_id="sess-b")
        args = {**_WRITE_ARGS, "omb_session_id": "sess-c"}
        real_token_set = dedup_mod.token_set

        def sleepy_token_set(text):
            time.sleep(0.02)
            return real_token_set(text)

        with mock.patch.object(dedup_mod, "token_set", sleepy_token_set):
            self.write(args, self.deps())
        event = self.events.by_event("remember_written")[0]
        self.assertGreaterEqual(event["elapsed_vault_s"], 0.04, "중복 문 스캔이 볼트 칸에 잡힌다")
        columns = sum(
            event[key]
            for key in (
                "elapsed_embedding_s",
                "elapsed_db_s",
                "elapsed_vault_s",
                "elapsed_parse_s",
                "elapsed_nearest_s",
                "elapsed_event_s",
            )
        )
        self.assertLessEqual(event["elapsed_total_s"] - columns, 0.1, "칸 합이 전체를 설명")

    def test_disk_fallback_scan_parse_is_counted(self):
        """색인이 없어 중복 문 스캔이 디스크 훑기로 떨어질 때 — 노트 파싱이 파싱 칸에 잡힌다.

        이 파싱이 칸 밖에 있어서 첫 운영 쓰기의 「재지 않은 2.3s」가 됐다(E3c-2). 파싱을
        칸에서 빼는 변이에서 이 시험이 red 가 된다(색인 없음 = 이 시험의 갈래 전부)."""
        for i in range(200):
            self.seed_note(f"wiki-{i + 1:04}", f"제목 {i}", f"본문 {i} " + "내용 " * 20)
        self.write({"title": "훑기 시험", "body": "본문"}, self.deps())
        event = self.events.by_event("remember_written")[0]
        self.assertGreater(event["elapsed_parse_s"], 0.004, "디스크 훑기의 노트 파싱이 파싱 칸에 잡힌다")
        columns = sum(
            event[key]
            for key in (
                "elapsed_embedding_s",
                "elapsed_db_s",
                "elapsed_vault_s",
                "elapsed_parse_s",
                "elapsed_nearest_s",
                "elapsed_event_s",
            )
        )
        self.assertLessEqual(event["elapsed_total_s"] - columns, 0.1, "칸 합이 전체를 설명")

    def test_wiki_number_is_max_plus_one_and_never_fills_gaps(self):
        # 디스크 1·2·4 + DB 만 있는 9 — 다음은 10이고 3·5의 빈칸은 채우지 않는다.
        for note_id in ("wiki-0001", "wiki-0002", "wiki-0004"):
            self.seed_note(note_id, f"제목 {note_id}", "본문")
        deps = self.deps(doc_paths=("/vault/wiki/wiki-0009.md",))
        outcome = self.write({"title": "번호 시험", "body": "본문"}, deps)
        self.assertIsInstance(outcome, writer.Written)
        assert isinstance(outcome, writer.Written)
        self.assertEqual(outcome.wiki_id, "wiki-00000000010")
        self.assertEqual(
            self.written_files(),
            ["wiki-00000000010.md", "wiki-0001.md", "wiki-0002.md", "wiki-0004.md"],
        )

    def test_wiki_number_passes_u32_and_reads_eleven_digit_names(self):
        self.seed_note("wiki-0005", "작은 번호", "본문")
        deps = self.deps(doc_paths=("/vault/wiki/wiki-05000000000.md",))
        outcome = self.write({"title": "큰 번호 시험", "body": "본문"}, deps)
        assert isinstance(outcome, writer.Written)
        self.assertEqual(outcome.wiki_id, "wiki-05000000001")
        self.assertEqual(self.written_files(), ["wiki-0005.md", "wiki-05000000001.md"])

    def test_after_wiki_9999_comes_wiki_00000010000_in_eleven_digits(self):
        self.seed_note("wiki-9999", "넷 자리 끝", "본문")
        outcome = self.write({"title": "다섯 자리 첫 노트", "body": "본문"}, self.deps())
        assert isinstance(outcome, writer.Written)
        self.assertEqual(outcome.wiki_id, "wiki-00000010000")

    def test_a_new_note_file_is_not_executable(self):
        outcome = self.write({"title": "권한 시험", "body": "본문"})
        assert isinstance(outcome, writer.Written)
        mode = os.stat(os.path.join(self.vault, "wiki", f"{outcome.wiki_id}.md")).st_mode
        self.assertEqual(mode & 0o111, 0)

    def test_wiki_number_ignores_non_numeric_and_negative_stems(self):
        for name in ("wiki-abcd.md", "wiki--1.md", "notes.md"):
            with open(os.path.join(self.vault, "wiki", name), "w", encoding="utf-8") as handle:
                handle.write("---\n---\n")
        outcome = self.write({"title": "번호 시험", "body": "본문"})
        self.assertIsInstance(outcome, writer.Written)
        assert isinstance(outcome, writer.Written)
        self.assertEqual(outcome.wiki_id, "wiki-00000000001")

    # ── 걸너뜀 ──────────────────────────────────────────────────────────────

    def test_skip_writes_nothing_and_answers_duplicate(self):
        existing = self.seed_note("wiki-0001", "같은 제목", "옛 본문")
        outcome = self.write({"title": "같은 제목", "body": "새로운 본문이다. 충분히 다르다."})
        self.assertIsInstance(outcome, writer.Written)
        assert isinstance(outcome, writer.Written)
        self.assertEqual(outcome.duplicate, existing)
        self.assertEqual(outcome.wiki_id, "wiki-0001")
        self.assertEqual(outcome.source_path, existing)
        self.assertEqual(outcome.message, f"skipped — duplicate of {existing}")
        # 아무것도 안 씀 — 파일도 행도 간선도.
        self.assertEqual(self.written_files(), ["wiki-0001.md"])
        self.assertEqual(self.sql_with("INSERT INTO document"), [])
        self.assertEqual(self.sql_with("INSERT INTO chunk"), [])
        self.assertEqual(self.sql_with("INSERT INTO edge"), [])
        dedup = self.events.by_event("dedup_decision")
        self.assertEqual(dedup[0]["status"], "skipped")
        self.assertEqual(dedup[0]["reason"], "exact_title")
        self.assertEqual(dedup[0]["existing_source_path"], existing)
        self.assertEqual(self.events.by_event("remember_written")[0]["decision"], "skipped")

    def test_skip_event_carries_incoming_title_and_claims_capped(self):
        self.seed_note("wiki-0001", "같은 제목", "옛 본문")
        claims = [
            {"subject": f"slot {n}", "predicate": "state", "value": f"v{n}", "kind": "fact"}
            for n in range(10)
        ]
        self.write({"title": "같은 제목", "body": "새로운 본문이다. 충분히 다르다.", "claims": claims})
        dedup = self.events.by_event("dedup_decision")[0]
        self.assertEqual(dedup["status"], "skipped")
        self.assertEqual(dedup["incoming_title"], "같은 제목")
        self.assertEqual(
            dedup["incoming_claims"],
            [{"subject": f"slot {n}", "predicate": "state", "value": f"v{n}"} for n in range(8)],
        )
        self.assertEqual(dedup["incoming_claim_count"], 10)
        self.assertTrue(dedup["claims_truncated"])

    # ── 대체(중복 문 판정) ────────────────────────────────────────────────────

    def test_dedup_supersede_links_edge_and_partial_seal_only(self):
        old = self.seed_note(
            "wiki-0001",
            "세션 노트",
            "짧은 옛 노트",
            omb_session_id="sess-e3c1",
            claims=(
                Claim("slot a", "state", "old-a"),
                Claim("slot b", "state", "old-b"),
            ),
        )
        # 같은 세션 + 점수 +8 이상(claim 두 개) → 대체. (옛 노트에 document 행이 있어야
        # 간선이 이어진다 — 행 없는 디스크 노트는 엔진도 unknown 으로 세고 간선을 안 쓴다.)
        args = {
            "title": "세션 노트",
            "body": "같은 세션의 더 풍부한 노트. ## 결정\n근거가 있다.",
            "omb_session_id": "sess-e3c1",
            "claims": [
                {"subject": "slot a", "predicate": "state", "value": "new-a"},
                {"subject": "slot c", "predicate": "state", "value": "new-c"},
            ],
        }
        # 가짜 커서: 봉인 뒤 읽기가 (slot a, state) 하나만 닫혔다고 돌려준다 — slot b 는 다시 안 말했다.
        outcome = self.write(args, self.deps(sha_by_path={old: "sha"}, seal_rows=[("slot a", "state")]))
        self.assertIsInstance(outcome, writer.Written)
        assert isinstance(outcome, writer.Written)
        self.assertEqual(outcome.wiki_id, "wiki-00000000002")
        self.assertEqual(outcome.duplicate, old)
        self.assertEqual(outcome.supersedes, 1)
        self.assertEqual(
            outcome.message,
            "remembered → wiki/wiki-00000000002.md (supersedes wiki/wiki-0001.md) · chunks 1 · "
            "graph(tools 0 concepts 0 claims 2) — recallable now · supersedes linked 1"
            " · retired claims: slot a/state",
        )
        edges = [p for (_s, p) in self.sql_with("INSERT INTO edge")]
        super_edges = [e for e in edges if e["kind"] == "supersedes"]
        self.assertEqual(
            [(e["src"], e["dst"]) for e in super_edges],
            # src 는 새 노트의 진짜 경로, dst 는 중복 문이 이름한 옛 노트 경로(/vault 규약).
            [(f"doc:{self.p('wiki-00000000002.md')}", f"doc:{old}")],
        )
        # 부분 닫기 SQL — 새 노트가 다시 말한 슬롯 명단만 닫는다(통째 봉인 변이는 여기 빨갛다).
        seals = self.sql_with("IN (SELECT subject, predicate FROM claim WHERE source_path")
        self.assertEqual(len(seals), 1)
        self.assertIn("superseded_at IS NULL", seals[0][0])
        self.assertEqual(seals[0][1]["new"], self.p("wiki-00000000002.md"))
        self.assertEqual(seals[0][1]["old"], old)
        # 엔진의 통째 봉인 문자열(은퇴 조각)이 아니다.
        self.assertEqual(self.sql_with("AND EXISTS (SELECT 1 FROM edge e"), [])
        dedup = self.events.by_event("dedup_decision")[0]
        self.assertEqual(dedup["status"], "superseded")
        self.assertEqual(dedup["reason"], "same_session")
        self.assertIn("existing_score", dedup)
        self.assertIn("score_delta", dedup)

    # ── 이름한 교정 ─────────────────────────────────────────────────────────

    def test_named_supersedes_skips_gate_and_counts_unknown(self):
        existing = self.seed_note("wiki-0001", "교정 대상", "옛 본문")
        # 제목이 디스크 노트와 같아도 교정은 언제나 저장 — 중복 문을 안 탄다.
        args = {
            "title": "교정 대상",
            "body": "교정 본문",
            "supersedes": ["wiki/wiki-0001.md", "wiki/wiki-9999.md"],
        }
        outcome = self.write(args, self.deps(sha_by_path={existing: "sha"}))
        self.assertIsInstance(outcome, writer.Written)
        assert isinstance(outcome, writer.Written)
        self.assertIsNone(outcome.duplicate)
        self.assertEqual(outcome.supersedes, 1)
        self.assertEqual(outcome.unknown, 1)
        self.assertEqual(
            outcome.message,
            "remembered → wiki/wiki-00000000002.md · chunks 1 · graph(tools 0 concepts 0 claims 0)"
            " — recallable now · supersedes linked 1, not found 1 (/vault/wiki/wiki-9999.md)"
            " · retired claims: none",
        )
        dedup = self.events.by_event("dedup_decision")[0]
        self.assertEqual(dedup["status"], "stored")
        self.assertNotIn("reason", dedup)

    def test_retired_list_dedups_and_keeps_target_order(self):
        # 대상 둘이 같은 슬롯을 각자 닫아도 한 번만, 대상 순서대로.
        cur = _FakeCursor(
            _handler(
                self.sql,
                sha_by_path={"/vault/wiki/new.md": "s", "/vault/wiki/a.md": "s", "/vault/wiki/b.md": "s"},
                seal_rows=[("x", "p"), ("y", "q")],
            ),
            self.sql,
        )
        _linked, _unknown, _paths, retired = writer._record_supersedes(
            cur, "/vault/wiki/new.md", ["/vault/wiki/a.md", "/vault/wiki/b.md"], None
        )
        self.assertEqual(retired, [("x", "p"), ("y", "q")])

    def test_no_supersedes_message_has_no_retired_clause(self):
        # 통제군: supersedes 가 없는 remember 의 문장은 그대로다.
        outcome = self.write(
            {"title": "평범", "body": "본문", "claims": [{"subject": "s", "predicate": "p", "value": "v"}]}
        )
        self.assertIsInstance(outcome, writer.Written)
        assert isinstance(outcome, writer.Written)
        self.assertNotIn("retired claims", outcome.message)
        self.assertNotIn("supersedes linked", outcome.message)

    # ── 충돌 후보 (C-CONFLICT1) ──────────────────────────────────────────────

    _CONFLICT_ROW = (
        "/vault/wiki/wiki-00000022852.md",
        "주문서/contract1/coupon-issuer",
        "verdict",
        "couponIssuer 는 nullable 로 둔다",
        ["couponIssuer"],
    )

    def _decision_args(self, kind="decision", value="쿠폰 발급처(couponIssuer)를 null 로 보낸다"):
        return {
            "title": "충돌 시험",
            "body": "본문이다. " * 6,
            "repo": "foodspring-front",
            "claims": [
                {"subject": "foodspring-front", "predicate": "root-cause", "value": value, "kind": kind}
            ],
        }

    def _conflict_deps(self, rows):
        def handler(sql, params):
            if "unnest(%(ids)s" in sql:
                return list(rows)
            return _handler(self.sql)(sql, params)

        return self.deps(handler)

    def test_decision_claim_fills_candidates_and_message_line(self):
        outcome = self.write(self._decision_args(), self._conflict_deps([self._CONFLICT_ROW]))
        assert isinstance(outcome, writer.Written)
        self.assertEqual([c.source_path for c in outcome.conflict_candidates], [self._CONFLICT_ROW[0]])
        self.assertIn(
            "\n후보: wiki-00000022852 주문서/contract1/coupon-issuer/verdict — 겹친 낱말 couponIssuer — couponIssuer 는",
            outcome.message,
        )
        (sql, params) = self.sql_with("unnest(%(ids)s")[0]
        self.assertEqual(params["ids"], ["couponIssuer"])
        self.assertEqual(params["project"], "foodspring-front")
        self.assertEqual(
            (params["slot_subjects"], params["slot_predicates"]), (["foodspring-front"], ["root-cause"])
        )
        self.assertEqual(params["own_path"], outcome.source_path)

    def test_failed_conflict_search_still_stores_and_names_the_failure(self):
        def raising(sql, params):
            if "unnest(%(ids)s" in sql:
                raise RuntimeError("statement timeout")
            return _handler(self.sql)(sql, params)

        outcome = self.write(self._decision_args(), self.deps(raising))
        self.assertIsInstance(outcome, writer.Written)
        assert isinstance(outcome, writer.Written)
        self.assertIn("\n후보 찾기 실패: statement timeout", outcome.message)
        self.assertEqual(outcome.conflict_candidates, ())
        executed = [sql for sql, _ in self.sql]
        self.assertIn("ROLLBACK TO SAVEPOINT conflict_search", executed)

    def test_control_fact_claim_runs_no_conflict_search(self):
        outcome = self.write(self._decision_args(kind="fact"), self._conflict_deps([self._CONFLICT_ROW]))
        assert isinstance(outcome, writer.Written)
        self.assertEqual(outcome.conflict_candidates, ())
        self.assertEqual(self.sql_with("unnest(%(ids)s"), [])
        self.assertNotIn("후보:", outcome.message)

    def test_control_no_identifier_runs_no_conflict_search(self):
        outcome = self.write(
            self._decision_args(value="쿠폰 발급처를 바꾼다"), self._conflict_deps([self._CONFLICT_ROW])
        )
        assert isinstance(outcome, writer.Written)
        self.assertEqual(self.sql_with("unnest(%(ids)s"), [])

    # ── 빈 노트 거절 (MCP 길만) ──────────────────────────────────────────────

    def test_mcp_refuses_note_with_no_project_and_no_claims(self):
        outcome = self.write({"title": "빈 노트", "body": "본문"}, route="mcp")
        self.assertIsInstance(outcome, writer.Refused)
        assert isinstance(outcome, writer.Refused)
        self.assertEqual(outcome.code, -32602)
        self.assertEqual(
            outcome.message,
            "refused: this note has no project and no claims — add the next step or decision it"
            " leaves as claims (kind=next or kind=decision), or pass repo",
        )
        self.assertEqual(self.written_files(), [])

    def test_mcp_accepts_note_with_one_claim(self):
        claim = {"subject": "door", "predicate": "decides", "value": "x", "kind": "decision"}
        outcome = self.write({"title": "claim 노트", "body": "본문", "claims": [claim]}, route="mcp")
        self.assertIsInstance(outcome, writer.Written)

    def test_mcp_accepts_repo_only_note(self):
        outcome = self.write({"title": "repo 노트", "body": "본문", "repo": "some-repo"}, route="mcp")
        self.assertIsInstance(outcome, writer.Written)

    def test_http_route_still_accepts_empty_note(self):
        outcome = self.write({"title": "정정 문", "body": "본문"}, route="remember")
        self.assertIsInstance(outcome, writer.Written)

    # ── PII 차단 ─────────────────────────────────────────────────────────────

    def test_pii_block_writes_nothing(self):
        self.block_rule()
        outcome = self.write(
            {"title": "PII 시험", "body": "여기 SECRET123 이 있다"}, self.deps(scanner=self._scanner)
        )
        self.assertIsInstance(outcome, writer.Refused)
        assert isinstance(outcome, writer.Refused)
        self.assertEqual(outcome.code, -32603)
        self.assertIn("PII gate blocked by rule 'block_test'", outcome.message)
        self.assertIn("matched sensitive text omitted", outcome.message)
        self.assertEqual(self.written_files(), [])
        self.assertEqual(self.sql_with("INSERT INTO"), [])
        self.assertEqual(self.events.rows, [])

    def test_pii_redact_persists_masked_note(self):
        rules = Path(self.vault) / "rules" / "pii.yaml"
        rules.write_text(
            "version: '1.0'\n"
            "policy:\n"
            "  default_action: flag\n"
            "rules:\n"
            "  - name: redact_test\n"
            "    regex: 'ACME\\d+'\n"
            "    action: redact\n"
            "    replacement: '[ACME]'\n"
            "    severity: warning\n"
            "    reason: 시험 가림 규칙\n",
            encoding="utf-8",
        )
        from ohmyboring.remember.pii import load_from_vault

        match load_from_vault(self.vault):
            case Ok(scanner):
                pass
            case Err(reason):
                self.fail(f"pii fixture: {reason}")
        outcome = self.write(
            {"title": "가림 시험", "body": "고객사 ACME42 계약"},
            self.deps(scanner=scanner),
        )
        self.assertIsInstance(outcome, writer.Written)
        text = Path(self.vault, "wiki", "wiki-00000000001.md").read_text(encoding="utf-8")
        self.assertIn("[ACME]", text)
        self.assertNotIn("ACME42", text)

    # ── owner 거절 ───────────────────────────────────────────────────────────

    def test_owner_author_without_token_refused_and_no_event(self):
        outcome = self.write({"title": "오너 노트", "body": "본문", "author": "owner"})
        self.assertIsInstance(outcome, writer.Refused)
        assert isinstance(outcome, writer.Refused)
        self.assertEqual(outcome.code, -32602)
        self.assertIn("owner door token", outcome.message)
        self.assertEqual(self.written_files(), [])
        self.assertEqual(self.sql_with("INSERT INTO"), [])
        self.assertEqual(self.events.rows, [])

    def test_owner_judge_without_token_refused(self):
        outcome = self.write(
            {"title": "판정 노트", "body": "본문", "judge": "owner"}, self.deps(is_owner=False)
        )
        self.assertIsInstance(outcome, writer.Refused)
        assert isinstance(outcome, writer.Refused)
        self.assertEqual(outcome.code, -32602)
        self.assertIn("owner door token", outcome.message)

    def test_owner_supersede_refused_event_and_zero_writes(self):
        target = "/vault/wiki/wiki-0001.md"
        deps = self.deps(
            _handler(self.sql, doc_paths=(target,), sha_by_path={target: "sha"}, owner_paths=(target,))
        )
        outcome = self.write({"title": "교정", "body": "본문", "supersedes": ["wiki/wiki-0001.md"]}, deps)
        self.assertIsInstance(outcome, writer.Refused)
        assert isinstance(outcome, writer.Refused)
        self.assertEqual(outcome.code, -32602)
        self.assertEqual(outcome.message, f"only the owner may supersede an owner-written note: {target}")
        refused = self.events.by_event("owner_supersede_refused")
        self.assertEqual(len(refused), 1)
        self.assertEqual(refused[0]["targets"], [target])
        self.assertEqual(refused[0]["door"], "remember")
        self.assertEqual(self.written_files(), [])
        self.assertEqual(self.sql_with("INSERT INTO"), [])

    def test_supersedes_names_a_note_by_number_whatever_the_width(self):
        target = "/vault/wiki/wiki-00000009572.md"
        deps = self.deps(_handler(self.sql, doc_paths=(target,), sha_by_path={target: "sha"}), is_owner=True)
        outcome = self.write({"title": "교정", "body": "본문", "supersedes": ["wiki/wiki-9572.md"]}, deps)
        assert isinstance(outcome, writer.Written)
        self.assertEqual((outcome.supersedes, outcome.unknown), (1, 0))
        [edge] = [p for (_s, p) in self.sql_with("INSERT INTO edge") if p["kind"] == "supersedes"]
        self.assertEqual(edge["dst"], f"doc:{target}")

    def test_owner_may_supersede_owner_note(self):
        target = "/vault/wiki/wiki-0001.md"
        deps = self.deps(
            _handler(self.sql, doc_paths=(target,), sha_by_path={target: "sha"}, owner_paths=(target,)),
            is_owner=True,
        )
        outcome = self.write({"title": "교정", "body": "본문", "supersedes": ["wiki/wiki-0001.md"]}, deps)
        self.assertIsInstance(outcome, writer.Written)
        assert isinstance(outcome, writer.Written)
        self.assertEqual(outcome.wiki_id, "wiki-00000000002")
        self.assertTrue(self.sql_with("INSERT INTO edge"), "supersedes 간선이 쓰여야 한다")
        self.assertEqual(self.events.by_event("owner_supersede_refused"), [])

    # ── 쓰기 길 고장 ─────────────────────────────────────────────────────────

    def test_embedding_dim_mismatch_refused_with_engine_message(self):
        outcome = self.write(
            {"title": "차원 시험", "body": "본문"},
            self.deps(embed=lambda text: Ok([0.0] * 512)),
        )
        self.assertIsInstance(outcome, writer.Failed, "쓰기 고장은 거절이 아니다")
        assert isinstance(outcome, writer.Failed)
        self.assertEqual(outcome.code, -32603)
        self.assertTrue(
            outcome.message.startswith("ingest: embedding dim mismatch: got 512, expected 1024."),
            outcome.message,
        )

    def test_embedding_unreachable_refused(self):
        outcome = self.write(
            {"title": "임베딩 불응", "body": "본문"},
            self.deps(embed=lambda text: Err("connect refused")),
        )
        self.assertIsInstance(outcome, writer.Failed)
        assert isinstance(outcome, writer.Failed)
        self.assertEqual(outcome.code, -32603)
        self.assertEqual(outcome.message, "ingest: connect refused")

    # ── 모양 ────────────────────────────────────────────────────────────────

    def test_empty_body_refused(self):
        outcome = self.write({"title": "빈 본문", "body": "   \n  "})
        self.assertEqual((outcome.code, outcome.message), (-32602, "missing argument: body"))
        self.assertEqual(self.written_files(), [])

    def test_empty_title_refused(self):
        outcome = self.write({"title": "  ", "body": "본문"})
        self.assertEqual((outcome.code, outcome.message), (-32602, "missing argument: title"))

    def test_non_fact_claim_uses_item_scope_seal(self):
        args = {
            "title": "결정 노트",
            "body": "본문",
            "claims": [{"subject": "팀", "predicate": "결정", "value": "문으로", "kind": "decision"}],
        }
        self.write(args)
        claim = self.sql_with("INSERT INTO claim")[0][1]
        self.assertEqual(claim["subject"], "팀")
        self.assertEqual(claim["kind"], "decision")
        self.assertEqual(claim["confidence"], "unknown")  # 빈 confidence 는 unknown
        # non-fact 는 노트 안 범위 봉인 — fact 범위 SQL 이 아니다.
        self.assertEqual(self.sql_with("FROM (SELECT c.subject, c.predicate, max(c.valid_from)"), [])
        self.assertTrue(self.sql_with("GROUP BY subject, predicate, source_path"))

    def test_a_merged_name_group_is_written_under_the_alias(self):
        # C-CARD-POLISH1 W7 (owner 12-17): 이름 합치기가 정한 철자(claim_subject_alias)로 쓴다 —
        # remember 가 다시 접은 이름으로 되돌리지 않는다. 별칭이 없으면 전과 같다(통제군).
        args = {
            "title": "합친 이름",
            "body": "본문",
            "claims": [{"subject": "Claude MD", "predicate": "rule", "value": "v", "kind": "fact"}],
        }
        base = _handler(self.sql)

        def with_alias(sql, params):
            if "FROM claim_subject_alias" in sql:
                return [("claude-md", "claude.md")] if "claude-md" in params["keys"] else []
            return base(sql, params)

        self.write(args, self.deps(with_alias))
        claim = self.sql_with("INSERT INTO claim")[0][1]
        self.assertEqual(claim["subject"], "claude.md")
        self.assertIn(
            ("claims", "claim:claude.md:rule"),
            [(p["kind"], p["dst"]) for _, p in self.sql_with("INSERT INTO edge")],
        )

        self.sql.clear()
        self.write({**args, "title": "합치지 않은 이름", "body": "다른 본문"}, self.deps())
        self.assertEqual(self.sql_with("INSERT INTO claim")[0][1]["subject"], "claude-md")

    def test_anchor_ported_from_body_citation(self):
        args = {
            "title": "앵커 시험",
            "body": "근거는 src/thing.py:42 에 있다",
            "repo": "e3c1scratch",
            "claims": [{"subject": "door", "predicate": "anchors", "value": "see src/thing.py:42"}],
        }
        self.write(args)
        claim = self.sql_with("INSERT INTO claim")[0][1]
        self.assertEqual(claim["anchor"], "e3c1scratch:src/thing.py:L42")

    def test_same_path_supersedes_pair_counts_unknown(self):
        # 자기 자신을 가리키는 쌍은 간선·봉인 없이 unknown — split_supersedes(store.rs:153-164).
        cur = _FakeCursor(_handler(self.sql), self.sql)
        linked, unknown, paths, retired = writer._record_supersedes(
            cur, "/vault/wiki/wiki-0003.md", ["/vault/wiki/wiki-0003.md"], None
        )
        self.assertEqual((linked, unknown, paths, retired), (0, 1, ["/vault/wiki/wiki-0003.md"], []))
        self.assertEqual(self.sql, [])

    def test_said_by_owner_writes_said_edges(self):
        args = {
            "title": "오너 발언",
            "body": "본문",
            "author": "owner",
            "claims": [
                {"subject": "door", "predicate": "speaks", "value": "yes", "said_by": "owner", "kind": "fact"}
            ],
        }
        self.write(args, self.deps(is_owner=True))
        edges = [p for (_s, p) in self.sql_with("INSERT INTO edge")]
        said = [(e["src"], e["dst"]) for e in edges if e["kind"] == "said"]
        self.assertEqual(
            said,
            [
                ("person:owner", f"doc:{self.p('wiki-00000000001.md')}"),
                ("person:owner", "claim:door:speaks"),
            ],
        )
        mirror = self.sql_with("UPDATE claim SET said_by")[0][1]
        self.assertEqual(mirror["said_by"], "owner")


def _read_note(vault_dir: str, note_id: str) -> str | None:
    path = os.path.join(vault_dir, "wiki", f"{note_id}.md")
    try:
        with open(path, encoding="utf-8") as handle:
            return handle.read()
    except FileNotFoundError:
        return None


DSN = os.environ.get("BORING_TEST_DATABASE_URL")


@unittest.skipIf(
    DSN is None, "BORING_TEST_DATABASE_URL unset — DB integration test skipped (disposable DB only)"
)
class PartialSealSqlTests(unittest.TestCase):
    """부분 닫기 SQL 을 실제 Postgres 에서 — 가짜 연결은 SQL 의 뜻을 못 본다."""

    def test_only_the_superseded_notes_restated_slots_close(self):
        import psycopg

        rows = [
            ("/vault/wiki/old.md", "배포", "절차"),
            ("/vault/wiki/old.md", "배포", "담당"),
            ("/vault/wiki/other.md", "배포", "절차"),
            ("/vault/wiki/new.md", "배포", "절차"),
        ]
        with psycopg.connect(DSN, autocommit=True) as conn, conn.cursor() as cur:
            cur.execute("DROP SCHEMA IF EXISTS omb_writer_test CASCADE;")
            cur.execute("CREATE SCHEMA omb_writer_test;")
            try:
                cur.execute("SET search_path TO omb_writer_test;")
                cur.execute(
                    "CREATE TABLE claim (source_path text, subject text, predicate text,"
                    " valid_from timestamptz NOT NULL DEFAULT now(), superseded_at timestamptz);"
                )
                cur.executemany(
                    "INSERT INTO claim (source_path, subject, predicate) VALUES (%s, %s, %s);", rows
                )
                cur.execute(
                    writer._PARTIAL_SEAL_SQL, {"new": "/vault/wiki/new.md", "old": "/vault/wiki/old.md"}
                )
                cur.execute(
                    "SELECT source_path, predicate FROM claim WHERE superseded_at IS NOT NULL ORDER BY 1, 2;"
                )
                self.assertEqual(cur.fetchall(), [("/vault/wiki/old.md", "절차")])
            finally:
                cur.execute("DROP SCHEMA omb_writer_test CASCADE;")


@unittest.skipIf(
    DSN is None, "BORING_TEST_DATABASE_URL unset — DB integration test skipped (disposable DB only)"
)
class RetiredListRealOrderTests(unittest.TestCase):
    """은퇴 목록 — 진짜 쓰기 순서(claim 쓰기 중 최신-이김 닫기 → _record_supersedes)를 실제 Postgres 에서."""

    OLD = "/vault/wiki/old.md"
    NEW = "/vault/wiki/new.md"

    def run_order(self, restated):
        """옛 노트 slot-a·slot-b 를 넣고, 새 노트가 restated 슬롯을 다시 말한 뒤 supersedes 를 돈다."""
        import psycopg

        with psycopg.connect(DSN, autocommit=True) as conn, conn.cursor() as cur:
            cur.execute("DROP SCHEMA IF EXISTS omb_writer_test CASCADE;")
            cur.execute("CREATE SCHEMA omb_writer_test;")
            try:
                cur.execute("SET search_path TO omb_writer_test;")
                cur.execute(
                    "CREATE TABLE claim (source_path text, subject text, predicate text,"
                    " valid_from timestamptz NOT NULL, superseded_at timestamptz);"
                    "CREATE TABLE document (source_path text, sha text, author text);"
                    "CREATE TABLE edge (src text, dst text, kind text, judge text,"
                    " UNIQUE (src, dst, kind));"
                )
                cur.execute(
                    "INSERT INTO document (source_path, sha, author) VALUES (%s, 's', 'agent'), (%s, 's', 'agent');",
                    (self.OLD, self.NEW),
                )
                cur.execute(
                    "INSERT INTO claim (source_path, subject, predicate, valid_from) VALUES"
                    " (%s, 'probe', 'slot-a', '2026-10-14 00:00+00'),"
                    " (%s, 'probe', 'slot-b', '2026-10-14 00:00+00');",
                    (self.OLD, self.OLD),
                )
                for predicate in restated:
                    cur.execute(
                        "INSERT INTO claim (source_path, subject, predicate, valid_from)"
                        " VALUES (%s, 'probe', %s, '2026-10-15 16:07:02.813001+00');",
                        (self.NEW, predicate),
                    )
                    # _upsert_claim 이 새 claim 을 쓴 직후 도는 닫기 — 부분 닫기보다 앞선다.
                    cur.execute(writer._FACT_SEAL_SQL, {"subject": "probe", "predicate": predicate})
                _linked, _unknown, _paths, retired = writer._record_supersedes(
                    cur, self.NEW, [self.OLD], None
                )
                cur.execute(
                    "SELECT predicate FROM claim WHERE source_path = %s AND superseded_at IS NULL"
                    " ORDER BY predicate;",
                    (self.OLD,),
                )
                still_open = [row[0] for row in cur.fetchall()]
                return retired, still_open
            finally:
                cur.execute("DROP SCHEMA omb_writer_test CASCADE;")

    def test_slot_closed_by_latest_wins_before_supersedes_is_listed(self):
        retired, still_open = self.run_order(["slot-a"])
        self.assertEqual(retired, [("probe", "slot-a")])
        self.assertEqual(still_open, ["slot-b"])

    def test_control_new_note_restates_nothing_lists_none(self):
        retired, still_open = self.run_order([])
        self.assertEqual(retired, [])
        self.assertEqual(still_open, ["slot-a", "slot-b"])


if __name__ == "__main__":
    unittest.main()
