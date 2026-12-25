#!/usr/bin/env python3
"""Network-free tests for local workflow event sinks.

Run: python3 src/ohmyboring/adapters/test_events.py
"""

import io
import json
import os
import sys
import tempfile
import unittest
from datetime import UTC, datetime, timedelta
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from ohmyboring.adapters import events as event_log  # noqa: E402


class EventLogTests(unittest.TestCase):
    def setUp(self):
        self.old_event_log = os.environ.get("BORING_EVENT_LOG")
        self.old_event_sink = os.environ.get("BORING_EVENT_SINK")
        self.old_event_sink_url = os.environ.get("BORING_EVENT_SINK_URL")
        self.old_event_db_mirror = os.environ.get("BORING_EVENT_DB_MIRROR")
        self.old_event_spool = os.environ.get("BORING_EVENT_SPOOL")
        self.tmp = tempfile.TemporaryDirectory()
        os.environ["BORING_EVENT_LOG"] = os.path.join(self.tmp.name, "events.ndjson")
        os.environ.pop("BORING_EVENT_SINK", None)
        os.environ.pop("BORING_EVENT_SINK_URL", None)
        os.environ["BORING_EVENT_DB_MIRROR"] = "0"
        os.environ.pop("BORING_EVENT_SPOOL", None)

    def tearDown(self):
        if self.old_event_log is None:
            os.environ.pop("BORING_EVENT_LOG", None)
        else:
            os.environ["BORING_EVENT_LOG"] = self.old_event_log
        if self.old_event_sink is None:
            os.environ.pop("BORING_EVENT_SINK", None)
        else:
            os.environ["BORING_EVENT_SINK"] = self.old_event_sink
        if self.old_event_sink_url is None:
            os.environ.pop("BORING_EVENT_SINK_URL", None)
        else:
            os.environ["BORING_EVENT_SINK_URL"] = self.old_event_sink_url
        if self.old_event_db_mirror is None:
            os.environ.pop("BORING_EVENT_DB_MIRROR", None)
        else:
            os.environ["BORING_EVENT_DB_MIRROR"] = self.old_event_db_mirror
        if self.old_event_spool is None:
            os.environ.pop("BORING_EVENT_SPOOL", None)
        else:
            os.environ["BORING_EVENT_SPOOL"] = self.old_event_spool
        self.tmp.cleanup()

    def test_append_event_writes_one_ndjson_line(self):
        event_log.append_event(
            "distill-session",
            "distill_resolution",
            "ok",
            session_id="s1",
            verifier_status="pass",
        )

        with open(os.environ["BORING_EVENT_LOG"], encoding="utf-8") as f:
            event = json.loads(f.readline())

        self.assertEqual(event["component"], "distill-session")
        self.assertEqual(event["event"], "distill_resolution")
        self.assertEqual(event["status"], "ok")
        self.assertEqual(event["session_id"], "s1")
        self.assertEqual(event["run_id"], "s1")
        self.assertIn("ts", event)
        self.assertEqual(event["otel"]["event_name"], "distill_resolution")
        self.assertEqual(event["otel"]["severity_text"], "INFO")
        self.assertEqual(event["otel"]["severity_number"], 9)
        self.assertEqual(event["otel"]["resource"]["attributes"]["service.name"], "distill-session")
        self.assertEqual(event["otel"]["attributes"]["session_id"], "s1")
        self.assertRegex(event["otel"]["trace_id"], r"^[0-9a-f]{32}$")
        self.assertRegex(event["otel"]["span_id"], r"^[0-9a-f]{16}$")

    def test_record_cli_coerces_fields_and_tail_filters(self):
        with mock.patch.object(
            event_log.sys,
            "argv",
            [
                "event_log.py",
                "--record",
                "guard",
                "guard",
                "ok",
                "--field",
                "duration_s=12",
                "--field",
                "strict=true",
            ],
        ):
            self.assertEqual(event_log.main(), 0)

        stdout = io.StringIO()
        with (
            mock.patch.object(
                event_log.sys, "argv", ["event_log.py", "--tail", "--component", "guard", "--json"]
            ),
            mock.patch.object(event_log.sys, "stdout", stdout),
        ):
            self.assertEqual(event_log.main(), 0)

        lines = stdout.getvalue().strip().splitlines()
        self.assertEqual(len(lines), 1)
        event = json.loads(lines[0])
        self.assertEqual(event["component"], "guard")
        self.assertEqual(event["duration_s"], 12)
        self.assertEqual(event["strict"], True)

    def test_try_append_event_returns_false_on_write_failure(self):
        with mock.patch.object(event_log, "append_event", side_effect=OSError("denied")):
            self.assertFalse(event_log.try_append_event("guard", "guard", "failed"))

    def test_append_event_stores_in_engine_by_default_without_spool(self):
        os.environ.pop("BORING_EVENT_DB_MIRROR", None)
        seen = {}

        class FakeResponse:
            def __enter__(self):
                return self

            def __exit__(self, exc_type, exc, tb):
                return False

            def read(self):
                return b'{"entries":[]}'

        def fake_urlopen(req, timeout):
            seen["url"] = req.full_url
            seen["timeout"] = timeout
            seen["body"] = json.loads(req.data.decode("utf-8"))
            return FakeResponse()

        with (
            mock.patch.object(event_log.urllib.request, "urlopen", fake_urlopen),
            mock.patch.object(event_log, "_ISOLATED_LOG", ""),  # urlopen is faked; this test is the sink path
            mock.patch.dict(os.environ, {"BORING_DOOR_URL": "http://door.test:7710"}),
        ):
            event_log.append_event("guard", "structural_guard", "failed", run_id="r1")

        # E4-α — the sink wears the door like every other consumer; the door relays to the
        # engine byte-for-byte. 엔진 주소로 되돌리는 변이는 이 줄에서 빨갛게 끝난다.
        self.assertEqual(seen["url"], "http://door.test:7710/events")
        self.assertEqual(seen["body"]["event"], "structural_guard")
        self.assertEqual(seen["body"]["otel"]["severity_text"], "ERROR")
        self.assertFalse(os.path.exists(os.environ["BORING_EVENT_LOG"]))

    def test_append_event_spools_when_engine_store_fails(self):
        os.environ.pop("BORING_EVENT_DB_MIRROR", None)

        with mock.patch.object(
            event_log.urllib.request, "urlopen", side_effect=event_log.urllib.error.URLError("down")
        ):
            event_log.append_event("guard", "structural_guard", "failed", run_id="r1")

        with open(os.environ["BORING_EVENT_LOG"], encoding="utf-8") as f:
            event = json.loads(f.readline())
        self.assertEqual(event["run_id"], "r1")
        self.assertEqual(event["event"], "structural_guard")

    def test_append_event_can_use_spool_only_sink(self):
        os.environ["BORING_EVENT_SINK"] = "spool"

        with mock.patch.object(event_log.urllib.request, "urlopen", side_effect=AssertionError("network")):
            event_log.append_event("guard", "structural_guard", "ok", run_id="r1")

    def test_recent_events_prefers_engine_over_spool(self):
        os.environ.pop("BORING_EVENT_DB_MIRROR", None)
        with open(os.environ["BORING_EVENT_LOG"], "w", encoding="utf-8") as f:
            f.write(json.dumps({"component": "guard", "event": "spooled", "status": "ok"}))
            f.write("\n")

        class FakeResponse:
            def __enter__(self):
                return self

            def __exit__(self, exc_type, exc, tb):
                return False

            def read(self):
                return json.dumps(
                    {
                        "entries": [
                            {
                                "observed_at": "2026-07-01T00:00:00+00:00",
                                "component": "guard",
                                "event": "from_db",
                                "status": "failed",
                                "attributes": {"session_id": "db-session"},
                            }
                        ]
                    }
                ).encode("utf-8")

        with mock.patch.object(event_log.urllib.request, "urlopen", return_value=FakeResponse()):
            events = event_log.recent_events()

        self.assertEqual(len(events), 1)
        self.assertEqual(events[0]["event"], "from_db")
        self.assertEqual(events[0]["session_id"], "db-session")

    def test_recent_resolution_failures_reads_engine(self):
        os.environ.pop("BORING_EVENT_DB_MIRROR", None)

        class FakeResponse:
            def __enter__(self):
                return self

            def __exit__(self, exc_type, exc, tb):
                return False

            def read(self):
                return json.dumps(
                    {
                        "entries": [
                            {
                                "observed_at": datetime.now(UTC).isoformat(),
                                "component": "distill-session",
                                "event": "distill_resolution",
                                "status": "failed",
                                "attributes": {
                                    "session_id": "db-bad",
                                    "verifier_status": "failed",
                                    "missing_fields": ["section:evidence"],
                                },
                            }
                        ]
                    }
                ).encode("utf-8")

        with mock.patch.object(event_log.urllib.request, "urlopen", return_value=FakeResponse()):
            failures = event_log.recent_resolution_failures()

        self.assertEqual(len(failures), 1)
        self.assertEqual(failures[0]["session_id"], "db-bad")

    def test_recent_resolution_failures_filters_resolution_failures(self):
        event_log.append_event("distill-session", "distill_resolution", "ok", session_id="pass")
        event_log.append_event("guard", "guard", "failed", session_id="other")
        event_log.append_event(
            "distill-session",
            "distill_resolution",
            "failed",
            session_id="bad",
            verifier_status="failed",
            missing_fields=["section:evidence"],
        )

        failures = event_log.recent_resolution_failures()

        self.assertEqual(len(failures), 1)
        self.assertEqual(failures[0]["session_id"], "bad")

    def test_recent_resolution_failures_ignores_resolved_session(self):
        event_log.append_event(
            "distill-session",
            "distill_resolution",
            "failed",
            session_id="resolved",
            resolution="evidence",
            verifier_status="failed",
            missing_fields=["claim-kind:decision"],
        )
        event_log.append_event(
            "distill-session",
            "distill_resolution",
            "ok",
            session_id="resolved",
            resolution="evidence",
            verifier_status="pass",
            remember_status="duplicate",
        )
        event_log.append_event(
            "distill-session",
            "distill_resolution",
            "failed",
            session_id="bad",
            resolution="evidence",
            verifier_status="failed",
        )

        failures = event_log.recent_resolution_failures()

        self.assertEqual(len(failures), 1)
        self.assertEqual(failures[0]["session_id"], "bad")

    def _verdict_then(self, *rows):
        event_log.append_event(
            "distill-session",
            "distill_resolution",
            "failed",
            session_id="s",
            resolution="evidence",
            verifier_status="failed",
        )
        for fields in rows:
            event_log.append_event("distill-session", "distill_resolution", "ok", session_id="s", **fields)
        return event_log.recent_resolution_failures()

    def test_unfinished_row_after_a_failure_leaves_it_red(self):
        for reason in ("draft_unusable", "note_unusable", "budget_stopped", "run_crashed"):
            with self.subTest(reason=reason):
                self.setUp()
                failures = self._verdict_then(
                    {"resolution": "evidence", "verifier_status": "skipped", "reason": reason}
                )
                self.assertEqual(len(failures), 1)

    def test_real_success_after_a_failure_and_an_unfinished_row_goes_green(self):
        failures = self._verdict_then(
            {"resolution": "evidence", "verifier_status": "skipped", "reason": "draft_unusable"},
            {"resolution": "evidence", "verifier_status": "pass", "remember_status": "remembered"},
        )
        self.assertEqual(failures, [])

    def test_only_unfinished_rows_stay_green(self):
        event_log.append_event(
            "distill-session",
            "distill_resolution",
            "ok",
            session_id="s",
            resolution="evidence",
            verifier_status="skipped",
            reason="budget_stopped",
        )
        self.assertEqual(event_log.recent_resolution_failures(), [])

    def test_recent_resolution_failures_keeps_latest_failure_after_success(self):
        event_log.append_event(
            "distill-session",
            "distill_resolution",
            "ok",
            session_id="regressed",
            resolution="evidence",
            verifier_status="pass",
        )
        event_log.append_event(
            "distill-session",
            "distill_resolution",
            "failed",
            session_id="regressed",
            resolution="evidence",
            verifier_status="failed",
        )

        failures = event_log.recent_resolution_failures()

        self.assertEqual(len(failures), 1)
        self.assertEqual(failures[0]["session_id"], "regressed")

    def test_recent_resolution_failures_ignores_malformed_lines(self):
        with open(os.environ["BORING_EVENT_LOG"], "w", encoding="utf-8") as f:
            f.write("{bad json\n")
        event_log.append_event(
            "distill-session",
            "distill_resolution",
            "failed",
            session_id="bad",
            verifier_status="failed",
        )

        failures = event_log.recent_resolution_failures()

        self.assertEqual(len(failures), 1)
        self.assertEqual(failures[0]["session_id"], "bad")

    def test_recent_resolution_failures_ignores_stale_failures(self):
        old = datetime.now(UTC) - timedelta(hours=48)
        stale = {
            "ts": old.isoformat(),
            "component": "distill-session",
            "event": "distill_resolution",
            "status": "failed",
            "session_id": "old",
            "verifier_status": "failed",
        }
        with open(os.environ["BORING_EVENT_LOG"], "w", encoding="utf-8") as f:
            f.write(json.dumps(stale))
            f.write("\n")

        failures = event_log.recent_resolution_failures(hours=24)

        self.assertEqual(failures, [])


class SpoolReplayTests(unittest.TestCase):
    """The spool is where a row lands when the engine is down; nothing brought it back.

    Measured 2026-09-21 after a Docker restart: `doctor` reported 2 verdict-kind rows trapped
    from a session inside the open window, and the only remedy was a person with curl.
    """

    def _spool(self, d, lines):
        path = os.path.join(d, "events.ndjson")
        with open(path, "w", encoding="utf-8") as f:
            f.write("".join(f"{ln}\n" for ln in lines))
        return path

    def test_replay_hands_rows_to_the_engine_and_keeps_only_the_refused(self):
        rows = [
            json.dumps({"ts": "t1", "component": "c", "event": "e1", "status": "ok"}),
            json.dumps({"ts": "t2", "component": "c", "event": "e2", "status": "ok"}),
            json.dumps({"ts": "t3", "component": "c", "event": "e3", "status": "ok"}),
        ]
        with tempfile.TemporaryDirectory() as d:
            path = self._spool(d, rows)
            refuse = {"e2"}
            with (
                mock.patch.object(
                    event_log, "_try_store_in_engine", side_effect=lambda p: p["event"] not in refuse
                ),
                mock.patch.dict(os.environ, {"BORING_EVENT_LOG": path}),
            ):
                counts = event_log.replay_spool()
            self.assertEqual(counts, {"replayed": 2, "kept": 1, "unparseable": 0})
            left = [json.loads(line) for line in open(path, encoding="utf-8") if line.strip()]
            self.assertEqual([r["event"] for r in left], ["e2"], "only the refused row stays")

    def test_a_row_that_does_not_parse_is_kept_and_counted_not_dropped(self):
        rows = [json.dumps({"ts": "t1", "component": "c", "event": "e1", "status": "ok"}), "{not json"]
        with tempfile.TemporaryDirectory() as d:
            path = self._spool(d, rows)
            with (
                mock.patch.object(event_log, "_try_store_in_engine", return_value=True),
                mock.patch.dict(os.environ, {"BORING_EVENT_LOG": path}),
            ):
                counts = event_log.replay_spool()
            self.assertEqual(counts, {"replayed": 1, "kept": 0, "unparseable": 1})
            self.assertEqual(open(path, encoding="utf-8").read().strip(), "{not json")

    def test_an_engine_that_is_still_down_leaves_the_spool_untouched(self):
        """The control: a replay that cannot reach the engine must change nothing, or a
        second outage would lose what the first one saved."""
        rows = [json.dumps({"ts": "t1", "component": "c", "event": "e1", "status": "ok"})]
        with tempfile.TemporaryDirectory() as d:
            path = self._spool(d, rows)
            before = open(path, encoding="utf-8").read()
            with (
                mock.patch.object(event_log, "_try_store_in_engine", return_value=False),
                mock.patch.dict(os.environ, {"BORING_EVENT_LOG": path}),
            ):
                counts = event_log.replay_spool()
            self.assertEqual(counts, {"replayed": 0, "kept": 1, "unparseable": 0})
            self.assertEqual(open(path, encoding="utf-8").read(), before)


class DoorUrlParityTests(unittest.TestCase):
    """events._door_url 은 ohmyboring.config.door_url 의 순수 이식이다 — 이 모듈은 doctor 가
    패키지 없이 직접 실행하니 임포트 대신 규칙을 옮겼고, 이 시험이 둘의 갈림을 막는다."""

    def _check(self, overrides):
        from ohmyboring import config

        base = {k: os.environ.get(k) for k in ("BORING_DOOR_URL", "BORING_IN_CONTAINER")}
        try:
            for key, value in base.items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value
            os.environ.update(overrides)
            self.assertEqual(event_log._door_url(), config.door_url())
        finally:
            for key, value in base.items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value

    def test_host_default_matches_config(self):
        self._check({})

    def test_env_override_matches_config(self):
        self._check({"BORING_DOOR_URL": "http://door.test:7710"})

    def test_container_default_matches_config(self):
        self._check({"BORING_IN_CONTAINER": "1"})


class EvalGateStateTests(unittest.TestCase):
    NOW = datetime(2026, 10, 19, 12, 0, tzinfo=UTC)

    def _gh(self, *, job_age_days=1, conclusion="success", workflow="success", code=0):
        done = (self.NOW - timedelta(days=job_age_days)).isoformat()
        jobs = {
            "jobs": [
                {"name": "rust-gate", "conclusion": "success", "completed_at": done},
                {"name": "eval-gate", "conclusion": conclusion, "completed_at": done},
            ]
        }
        runs = {"workflow_runs": [{"id": 7, "conclusion": workflow}]}

        def gh(args):
            if code != 0:
                return code, "gh: not logged in"
            return 0, json.dumps(jobs if "/jobs" in args[1] else runs)

        return gh

    def _state(self, gh):
        return event_log.eval_gate_state(gh, now=self.NOW, max_days=7)

    def test_success_eight_days_ago_is_stale(self):
        state = self._state(self._gh(job_age_days=8))
        self.assertEqual(state, event_log.GateStale(8))
        self.assertFalse(event_log.gate_line(state)[0])

    def test_success_one_day_ago_is_fresh(self):
        state = self._state(self._gh(job_age_days=1))
        self.assertEqual(state, event_log.GateFresh(1))
        self.assertTrue(event_log.gate_line(state)[0])

    def test_gh_unavailable_is_unmeasurable_and_red(self):
        state = self._state(self._gh(code=127))
        self.assertIsInstance(state, event_log.GateUnmeasurable)
        ok, line = event_log.gate_line(state)
        self.assertFalse(ok)
        self.assertIn("못 잼", line)

    def test_workflow_green_but_eval_gate_job_failed_is_red(self):
        state = self._state(self._gh(workflow="success", conclusion="failure"))
        self.assertEqual(state, event_log.GateFailed("failure", 1))
        self.assertFalse(event_log.gate_line(state)[0])

    def test_workflow_red_but_eval_gate_job_green_is_fresh(self):
        state = self._state(self._gh(workflow="failure", conclusion="success"))
        self.assertEqual(state, event_log.GateFresh(1))

    def _gh_runs(self, runs):
        """runs: newest first, [(run_id, eval-gate job conclusion, age in days)]."""
        by_id = {
            rid: {
                "jobs": [
                    {
                        "name": "eval-gate",
                        "conclusion": conclusion,
                        "completed_at": (self.NOW - timedelta(days=age)).isoformat(),
                    }
                ]
            }
            for rid, conclusion, age in runs
        }

        def gh(args):
            if "/jobs" not in args[1]:
                return 0, json.dumps({"workflow_runs": [{"id": rid} for rid, _, _ in runs]})
            rid = int(args[1].split("/runs/")[1].split("/")[0])
            return 0, json.dumps(by_id[rid])

        return gh

    def test_cancelled_latest_run_is_skipped_for_older_success(self):
        state = self._state(self._gh_runs([(2, "cancelled", 0), (1, "success", 1)]))
        self.assertEqual(state, event_log.GateFresh(1))

    def test_age_limit_applies_to_run_picked_after_skipping_cancelled(self):
        state = self._state(self._gh_runs([(2, "cancelled", 0), (1, "success", 8)]))
        self.assertEqual(state, event_log.GateStale(8))
        self.assertFalse(event_log.gate_line(state)[0])

    def test_latest_failure_is_still_red_after_skipping_cancelled(self):
        state = self._state(self._gh_runs([(3, "cancelled", 0), (2, "failure", 0), (1, "success", 1)]))
        self.assertEqual(state, event_log.GateFailed("failure", 0))

    def test_every_run_cancelled_is_unmeasurable(self):
        state = self._state(self._gh_runs([(2, "cancelled", 0), (1, "skipped", 1)]))
        self.assertIsInstance(state, event_log.GateUnmeasurable)
        self.assertFalse(event_log.gate_line(state)[0])

    def test_missing_job_is_unmeasurable(self):
        def gh(args):
            if "/jobs" in args[1]:
                return 0, json.dumps({"jobs": []})
            return 0, json.dumps({"workflow_runs": [{"id": 7}]})

        self.assertIsInstance(self._state(gh), event_log.GateUnmeasurable)


if __name__ == "__main__":
    unittest.main(verbosity=2)
