#!/usr/bin/env python3
"""Tests for curate-report.py.

Run: python3 scripts/test_curate_report.py   (no pytest dependency)
"""

import importlib.util
import sys
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
spec = importlib.util.spec_from_file_location("curate_report", HERE / "curate-report.py")
curate_report = importlib.util.module_from_spec(spec)
spec.loader.exec_module(curate_report)


def row(number, event, note, component="entity-curator", **attributes):
    return {
        "id": number,
        "component": component,
        "event": event,
        "attributes": {"source_path": f"/v/wiki/{note}.md"} | attributes,
    }


class RenderTest(unittest.TestCase):
    def test_header_counts_notes_and_the_latest_row_of_a_note_wins(self):
        found = [
            row(1, "failed", "wiki-2", error="model down"),
            row(2, "proposed", "wiki-2", would_attach=["a", "b"], same=[{"new": "x", "existing": "y"}]),
            row(3, "proposed", "wiki-3", would_attach=[], same=[]),
            row(4, "failed", "wiki-4", error="bad\nreply"),
            row(5, "skipped", "wiki-5", error="no note"),
            row(6, "proposed", "wiki-6", would_attach="a", same=[]),
        ]
        self.assertEqual(
            curate_report.render(found).splitlines(),
            [
                "본 노트 2장 중 붙였을 노트 1장(붙임 2개), 같은 뜻 짝 1개, 실패 1, 건너뜀 1",
                "읽지 못한 줄 1개",
                "",
                "wiki-2  붙였을 엔티티: a, b  같은 뜻: x=y",
                "wiki-3  붙였을 엔티티: 없음  같은 뜻: 없음",
                "wiki-4  실패: bad reply",
                "wiki-5  건너뜀: 엔진이 모르는 노트",
            ],
        )

    def test_no_rows(self):
        self.assertEqual(curate_report.render([]), "아직 기록 없음")

    def test_only_this_component_is_read(self):
        other = row(1, "failed", "wiki-1", component="recall-ranking", error="e")
        mine = row(2, "failed", "wiki-2", error="e")

        def fake(_url, name, _since):
            return [other, mine] if name == "failed" else []

        with mock.patch.object(curate_report.engine_read, "events_all", side_effect=fake):
            self.assertEqual(curate_report.rows("http://unused", None), [mine])


if __name__ == "__main__":
    unittest.main()
