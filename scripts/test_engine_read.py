#!/usr/bin/env python3
"""Tests for engine_read.py and the three scripts that read through it (C-PORT-NODB1).

Run: python3 scripts/test_engine_read.py   (no pytest dependency)
"""

import importlib.util
import json
import sys
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import engine_read  # noqa: E402


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class FakeEngine:
    """Answers /events newest-first in pages of `page`, honouring `before_id`, and records URLs."""

    def __init__(self, ids, page=2, **routes):
        self.ids, self.page, self.urls, self.routes = sorted(ids, reverse=True), page, [], routes

    def __call__(self, req, timeout=0):
        url = req if isinstance(req, str) else req.full_url
        self.urls.append(url)
        if len(self.urls) > 50:
            # a walk that never ends must fail the test, not hang it
            raise AssertionError("the walk asked for more than 50 pages")
        path, _, qs = url.partition("?")
        query = dict(p.split("=") for p in qs.split("&") if p)
        left = [i for i in self.ids if "before_id" not in query or i < int(query["before_id"])]
        entries = [{"id": i, "observed_at": "2026-12-10T00:00:00+00:00"} for i in left[: self.page]]
        body = self.routes.get(
            path.rsplit("/", 1)[1], {"entries": entries, "maybe_truncated": len(entries) >= self.page}
        )

        class Resp:
            def __enter__(self):
                return self

            def __exit__(self, *a):
                return False

            def read(self):
                return json.dumps(body).encode()

        return Resp()


class EventsAll(unittest.TestCase):
    def test_pages_back_until_the_window_is_whole(self):
        fake = FakeEngine([1, 2, 3, 4, 5], page=2)
        with mock.patch.object(engine_read.urllib.request, "urlopen", fake):
            rows = engine_read.events_all("http://e", "injection_uptake", 48)
        self.assertEqual([r["id"] for r in rows], [5, 4, 3, 2, 1], "every row, none twice")
        self.assertTrue(all("since_hours=48" in u and "event=injection_uptake" in u for u in fake.urls))
        self.assertIn("before_id=4", fake.urls[1], "the cursor is the last id of the page before")

    def test_the_first_page_is_cut_in_cursor_order_too(self):
        fake = FakeEngine([1, 2, 3], page=10)
        with mock.patch.object(engine_read.urllib.request, "urlopen", fake):
            engine_read.events_all("http://e", "x")
        self.assertIn(f"before_id={engine_read.CURSOR_TOP}", fake.urls[0])

    def test_a_cursor_that_does_not_move_is_an_error_not_a_loop(self):
        stuck = {"entries": [{"id": 7}], "maybe_truncated": True}
        fake = FakeEngine([], events=stuck)
        with mock.patch.object(engine_read.urllib.request, "urlopen", fake):
            with self.assertRaises(engine_read.EngineError):
                engine_read.events_all("http://e", "x")
        self.assertEqual(len(fake.urls), 2, "stops at the second identical page")

    def test_an_answer_without_a_list_of_entries_is_an_error_not_an_empty_window(self):
        for body in (
            {"maybe_truncated": False},
            {"entries": None, "maybe_truncated": False},
            {"entries": {"id": 1}, "maybe_truncated": False},
            {"entries": [], "maybe_truncated": None},
            {"entries": []},
            [],
        ):
            with (
                self.subTest(body=body),
                mock.patch.object(engine_read.urllib.request, "urlopen", FakeEngine([], events=body)),
            ):
                with self.assertRaises(engine_read.EngineError):
                    engine_read.events_all("http://e", "x")

    def test_an_unreachable_engine_raises_instead_of_reading_as_no_rows(self):
        def boom(*a, **k):
            raise OSError("down")

        with mock.patch.object(engine_read.urllib.request, "urlopen", boom):
            with self.assertRaises(engine_read.EngineError):
                engine_read.events_all("http://e", "x")


class Callers(unittest.TestCase):
    def test_secretary_daily_asks_the_engine_for_the_utc_bounds(self):
        sd = load("secretary_daily", "secretary_daily.py")
        fake = FakeEngine([], **{"closed-claims": {"total": 3, "next_decision": 2}})
        with mock.patch.object(engine_read.urllib.request, "urlopen", fake):
            got = sd.closed_claims("2026-12-09T15:00:00", "2026-12-10T15:00:00")
        self.assertEqual(got, (3, 2))
        self.assertIn("lo=2026-12-09T15%3A00%3A00Z", fake.urls[0])
        self.assertIn("hi=2026-12-10T15%3A00%3A00Z", fake.urls[0])

    def test_uptake_verdict_paged_source_walks_every_event_name(self):
        uv = load("uptake_verdict", "uptake-verdict.py")
        fake = FakeEngine([1, 2, 3], page=2)
        with mock.patch.object(engine_read.urllib.request, "urlopen", fake):
            rows = uv.fetch_events_paged("http://e", 24)
        self.assertIn("injection_unreported", uv.VERDICT_EVENT_NAMES)
        self.assertEqual(len(rows), 3 * len(uv.VERDICT_EVENT_NAMES), "3 rows for each event name")
        for name in uv.VERDICT_EVENT_NAMES:
            self.assertTrue(any(f"event={name}" in u for u in fake.urls))

    def test_uptake_by_note_cuts_the_window_on_observed_at(self):
        ubn = load("uptake_by_note", "uptake-by-note.py")
        attrs = {"repo": "r", "used_hits": 1, "total_hits": 3}
        inside = {
            "id": 2,
            "observed_at": "2026-12-10T01:00:00+00:00",
            "attributes": {"session_id": "s1", **attrs},
        }
        outside = {
            "id": 1,
            "observed_at": "2026-12-09T01:00:00+00:00",
            "attributes": {"session_id": "s9", **attrs},
        }
        # the window is [since, until): a row at `since` is in, a row at `until` is out
        at_since = {**inside, "id": 3, "observed_at": "2026-12-10T00:00:00+00:00"}
        at_until = {
            "id": 4,
            "observed_at": "2026-12-11T00:00:00+00:00",
            "attributes": {"session_id": "s8", **attrs},
        }
        since, until = ubn.parse_z("2026-12-10T00:00Z"), ubn.parse_z("2026-12-11T00:00Z")
        with mock.patch.object(
            ubn.engine_read, "events_all", return_value=[at_until, at_since, inside, outside]
        ):
            sessions, n = ubn.load_events(since, until)
        self.assertEqual((sessions, n), ({"s1": ("r", 2, 6)}, 2))


if __name__ == "__main__":
    unittest.main()
