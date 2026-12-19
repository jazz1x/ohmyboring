import importlib.util
import io
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from datetime import UTC, datetime, timedelta, timezone
from pathlib import Path
from unittest import mock

# Load the module under test (ingest-worker.py) under a Python-valid name.
_ingest_worker_path = os.path.join(os.path.dirname(os.path.realpath(__file__)), "ingest-worker.py")
spec = importlib.util.spec_from_file_location("ingest_worker", _ingest_worker_path)
ingest_worker = importlib.util.module_from_spec(spec)
sys.modules["ingest_worker"] = ingest_worker
spec.loader.exec_module(ingest_worker)
Ok, Err = ingest_worker.Ok, ingest_worker.Err


class IngestWorkerTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        ingest_worker.MARK_DIR = self.tmp.name
        ingest_worker.markers.set_mark_dir(self.tmp.name)

        self._orig_event_log = os.environ.get("BORING_EVENT_LOG")
        self._orig_event_sink = os.environ.get("BORING_EVENT_SINK")
        self._orig_boring_config = os.environ.get("BORING_CONFIG")
        os.environ["BORING_EVENT_LOG"] = str(Path(self.tmp.name) / "events.ndjson")
        os.environ["BORING_EVENT_SINK"] = "spool"
        # Pin the real config (root boring.json — a symlink to the live one) so classify()
        # is deterministic regardless of the machine's ~/oh-my-boring.
        repo_root = Path(__file__).resolve().parent.parent.parent
        os.environ["BORING_CONFIG"] = str(repo_root / "boring.json")
        self.addCleanup(self._restore_env)
        # No engine in tests: an empty day, so the budget gate lets the drain through.
        engine_events = mock.patch.object(ingest_worker.event_log, "recent_engine_events", return_value=[])
        engine_events.start()
        self.addCleanup(engine_events.stop)

        # Default scan root lives under a .claude path so the agent axis maps to claude-code.
        self.sessions_root = str(Path(self.tmp.name) / ".claude" / "projects")

    def _restore_env(self):
        for key, orig in (
            ("BORING_EVENT_LOG", self._orig_event_log),
            ("BORING_EVENT_SINK", self._orig_event_sink),
            ("BORING_CONFIG", self._orig_boring_config),
        ):
            if orig is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = orig

    # ── scan/OFFER path ─────────────────────────────────────────────────────

    def _write_session(self, sid, source_dir=None, text=None, sub="proj"):
        """Write one claude-json session file and return its path."""
        root = Path(source_dir or self.sessions_root)
        d = root / sub
        d.mkdir(parents=True, exist_ok=True)
        body = text if text is not None else "y" * 600
        payload = {"cwd": self.tmp.name, "message": {"role": "user", "content": body}}
        p = d / f"{sid}.jsonl"
        p.write_text(json.dumps(payload) + "\n", encoding="utf-8")
        return str(p)

    def _run_main(self, source_dirs=None):
        """Run a full tick with the scan pointed at source_dirs, engine + LLM faked.

        Returns (stdout, distill_run mock). The real queue/markers/event log run against the
        temp MARK_DIR — nothing touches the live queue.
        """
        out = io.StringIO()
        dirs = source_dirs or [self.sessions_root]
        with (
            mock.patch.object(ingest_worker, "_source_dirs", return_value=dirs),
            mock.patch.object(ingest_worker, "MIN_KB", 0),
            mock.patch.object(ingest_worker, "STABLE_AGE_S", 0),
            mock.patch.object(ingest_worker, "_reachable", return_value=Ok(None)),
            mock.patch.object(ingest_worker.distill_run, "distill_and_remember", return_value=True) as run,
            mock.patch.object(ingest_worker.sys, "stdout", out),
        ):
            ingest_worker.main([])
        return out.getvalue(), run

    def _events(self):
        lines = Path(os.environ["BORING_EVENT_LOG"]).read_text(encoding="utf-8").splitlines()
        return [json.loads(line) for line in lines]

    def _offer_events(self, sid):
        return [e for e in self._events() if e["event"] == "ingest_offer" and e.get("session_id") == sid]

    def test_scan_enqueues_eligible_session_and_drains_same_tick(self):
        self._write_session("s1")
        stdout, run = self._run_main()
        # stdout stays empty — the cron injects it into the agent prompt; an offer
        # must never print a memory-ingest instruction again.
        self.assertEqual(stdout, "")
        # the engine ran the session this same tick and the queue is settled
        self.assertTrue(ingest_worker.markers.is_done("s1"))
        self.assertFalse(ingest_worker.distill_queue.is_queued("s1"))
        run.assert_called_once()
        text, origin, repo, sid, _since = run.call_args.args
        self.assertEqual((sid, origin, repo), ("s1", "personal", ""))
        self.assertIn("y" * 600, text)  # the transcript is what the engine receives
        # the offer is recorded as queued with the same fields the old pending offer carried
        queued = self._offer_events("s1")
        self.assertEqual(len(queued), 1)
        self.assertEqual(queued[0]["status"], "queued")
        self.assertEqual(queued[0]["agent"], "claude-code")
        self.assertEqual(queued[0]["origin"], "personal")
        self.assertEqual(queued[0]["repo"], "")
        self.assertGreaterEqual(queued[0]["source_chars"], 500)
        self.assertEqual(queued[0]["workflow_node"], "transcript_prepared")
        # the processing result rides the existing ingest_queue event
        drained = [e for e in self._events() if e["event"] == "ingest_queue" and e.get("session_id") == "s1"]
        self.assertEqual(drained[-1]["status"], "ok")

    def test_the_engine_receives_the_timestamp_of_the_slices_last_transcript_line(self):
        root = Path(self.sessions_root) / "proj"
        root.mkdir(parents=True, exist_ok=True)
        rows = [
            {
                "cwd": self.tmp.name,
                "timestamp": "2026-11-01T10:00:00.000Z",
                "message": {"role": "user", "content": "q" * 300},
            },
            {
                "cwd": self.tmp.name,
                "timestamp": "2026-11-01T10:05:30.000Z",
                "message": {"role": "assistant", "content": "a" * 300},
            },
        ]
        (root / "s-until.jsonl").write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")
        _stdout, run = self._run_main()
        last = datetime(2026, 11, 1, 10, 5, 30, tzinfo=UTC).timestamp()
        self.assertEqual(run.call_args.kwargs["session_until"], last)

    def test_the_offer_event_says_where_the_slice_end_came_from(self):
        self._write_session("s-no-ts")  # its only row carries no timestamp
        root = Path(self.sessions_root) / "proj"
        row = {
            "cwd": self.tmp.name,
            "timestamp": "2026-11-01T10:00:00Z",
            "message": {"role": "user", "content": "q" * 600},
        }
        (root / "s-ts.jsonl").write_text(json.dumps(row) + "\n", encoding="utf-8")
        self._run_main()
        self.assertEqual(self._offer_events("s-ts")[0]["slice_end"], "transcript")
        self.assertEqual(self._offer_events("s-no-ts")[0]["slice_end"], "missing")

    def test_the_worker_takes_origin_and_repo_from_the_host_table(self):
        self._write_session("s-host")
        ingest_worker.repo_table.write(self.tmp.name, "company", "ds-governance")
        _stdout, run = self._run_main()
        _text, origin, repo, _sid, _since = run.call_args.args
        self.assertEqual((origin, repo), ("company", "ds-governance"))
        offer = self._offer_events("s-host")[0]
        self.assertEqual(
            (offer["origin"], offer["repo"], offer["repo_source"]), ("company", "ds-governance", "host")
        )

    def test_a_cwd_under_a_table_folder_takes_that_folders_repo_as_host(self):
        self._write_session("s-sub")
        ingest_worker.repo_table.write(os.path.dirname(self.tmp.name), "personal", "ohmyboring")
        _stdout, run = self._run_main()
        _text, origin, repo, _sid, _since = run.call_args.args
        self.assertEqual((origin, repo), ("personal", "ohmyboring"))
        self.assertEqual(self._offer_events("s-sub")[0]["repo_source"], "host")

    def test_a_cwd_missing_from_the_table_falls_back_to_the_container_and_says_so(self):
        self._write_session("s-cont")
        _stdout, run = self._run_main()
        _text, origin, repo, _sid, _since = run.call_args.args
        self.assertEqual((origin, repo), ("personal", ""))
        self.assertEqual(self._offer_events("s-cont")[0]["repo_source"], "container")

    def test_already_done_session_is_not_reoffered(self):
        self._write_session("s-done")
        ingest_worker.markers.mark_done("s-done")
        stdout, run = self._run_main()
        self.assertEqual(stdout, "")
        run.assert_not_called()
        self.assertFalse(ingest_worker.distill_queue.is_queued("s-done"))
        self.assertEqual(self._offer_events("s-done"), [])

    def test_already_queued_session_is_not_reoffered(self):
        self._write_session("s-q")
        dq = ingest_worker.distill_queue
        dq.enqueue(dq.QueueItem("s-q", "claude-code", "personal", "repo", "preset-text"))
        # Age the pending marker past PENDING_TTL — enqueue() rewrote it fresh, and a fresh
        # pending alone would make _eligible reject. Only a correct is_queued() check blocks
        # the re-offer, so deleting that check must turn this test red.
        pending = Path(self.tmp.name) / "s-q.pending"
        stale = time.time() - ingest_worker.PENDING_TTL - 1
        os.utime(pending, (stale, stale))
        stdout, run = self._run_main()
        # the drain ran the pre-queued item; the scan did not overwrite it
        run.assert_called_once()
        self.assertEqual(run.call_args.args, ("preset-text", "personal", "repo", "s-q", None))
        self.assertEqual(self._offer_events("s-q"), [])

    def test_scan_tops_up_queue_to_one_ticks_worth(self):
        # The queue already holds 2 of this tick's budget of 3 → the scan may add exactly 1.
        # Without the cap the scan would enqueue all three candidates, and the drain (3 per
        # tick) would leave the rest waiting past PENDING_TTL.
        for i in range(2):
            self._queue(f"pre-{i}")
        for sid in ("cap-a", "cap-b", "cap-c"):
            self._write_session(sid)
        with mock.patch.object(ingest_worker, "QUEUE_PER_TICK", 3):
            stdout, run = self._run_main()
        queued = [e for e in self._events() if e["event"] == "ingest_offer" and e.get("status") == "queued"]
        self.assertEqual([e["session_id"] for e in queued], ["cap-a"])  # oldest first
        self.assertEqual(run.call_count, 3)  # 2 pre-queued + 1 offered, all drained this tick
        for sid in ("cap-b", "cap-c"):
            self.assertFalse(ingest_worker.markers.is_done(sid))
            self.assertFalse(ingest_worker.distill_queue.is_queued(sid))
            self.assertEqual(self._offer_events(sid), [])

    def test_dead_session_gets_no_offer(self):
        # A dead session older in the window beside a live one, QUEUE_PER_TICK=2 so both would
        # fit this tick. Without the is_dead check in _eligible the offer loop walks into the
        # dead session: enqueue() refuses it, but the loop still logs a false "queued" for it.
        # Only the dead side is asserted here; the live side is pinned by its own test so the
        # two mutants (drop is_dead vs. _eligible always False) land on different tests.
        dead_path = self._write_session("s-dead")
        live_path = self._write_session("s-live")
        older = time.time() - 200
        newer = time.time() - 100
        os.utime(dead_path, (older, older))
        os.utime(live_path, (newer, newer))
        dead_marker = Path(self.tmp.name) / "s-dead.dead"
        dead_marker.write_text("0")
        with mock.patch.object(ingest_worker, "QUEUE_PER_TICK", 2):
            self._run_main()
        # the dead session got no offer of any status, no queue entry, and its marker is untouched
        self.assertEqual(self._offer_events("s-dead"), [])
        self.assertFalse(ingest_worker.distill_queue.is_queued("s-dead"))
        self.assertTrue(ingest_worker.markers.is_dead("s-dead"))
        self.assertEqual(dead_marker.read_text(encoding="utf-8"), "0")

    def test_live_session_beside_a_dead_one_is_offered_and_drained(self):
        # Same setup as test_dead_session_gets_no_offer — QUEUE_PER_TICK=2 leaves room for the
        # dead session to eat a slot, so the live one behind it must still be offered and
        # drained this tick. Only the live side is asserted here.
        dead_path = self._write_session("s-dead")
        live_path = self._write_session("s-live")
        older = time.time() - 200
        newer = time.time() - 100
        os.utime(dead_path, (older, older))
        os.utime(live_path, (newer, newer))
        (Path(self.tmp.name) / "s-dead.dead").write_text("0")
        with mock.patch.object(ingest_worker, "QUEUE_PER_TICK", 2):
            _stdout, run = self._run_main()
        self.assertEqual(len(self._offer_events("s-live")), 1)
        self.assertEqual(self._offer_events("s-live")[0]["status"], "queued")
        run.assert_called_once()
        self.assertEqual(run.call_args.args[3], "s-live")
        self.assertTrue(ingest_worker.markers.is_done("s-live"))
        self.assertFalse(ingest_worker.distill_queue.is_queued("s-live"))

    def test_offer_ok_reports_real_numbers_when_queue_is_full(self):
        # The queue is full this tick (3 of 3) and one session is eligible — nothing gets
        # offered, but the tick-summary event must still carry the real numbers.
        for i in range(3):
            self._queue(f"full-{i}")
        self._write_session("s-waiting")
        with mock.patch.object(ingest_worker, "QUEUE_PER_TICK", 3):
            stdout, run = self._run_main()
        self.assertEqual(stdout, "")
        ok = [e for e in self._events() if e["event"] == "ingest_offer" and e["status"] == "ok"]
        self.assertEqual(len(ok), 1)
        self.assertEqual(ok[0]["offered"], 0)
        self.assertEqual(ok[0]["eligible"], 1)
        self.assertEqual(ok[0]["room"], 0)
        # the full queue still drained; the waiting session waits for a later tick
        self.assertEqual(run.call_count, 3)
        self.assertFalse(ingest_worker.markers.is_done("s-waiting"))
        self.assertFalse(ingest_worker.distill_queue.is_queued("s-waiting"))
        self.assertEqual(self._offer_events("s-waiting"), [])

    def test_tick_order_is_offer_then_drain(self):
        self._write_session("s-ord")
        stdout, run = self._run_main()
        self.assertFalse(ingest_worker.distill_queue.is_queued("s-ord"))  # drained same tick
        events = self._events()
        offer_idx = next(
            i for i, e in enumerate(events) if e["event"] == "ingest_offer" and e.get("session_id") == "s-ord"
        )
        drain_idx = next(
            i for i, e in enumerate(events) if e["event"] == "ingest_queue" and e.get("session_id") == "s-ord"
        )
        self.assertLess(offer_idx, drain_idx)
        run.assert_called_once()

    def test_too_short_session_is_marked_done_and_not_enqueued(self):
        self._write_session("s-short", text="hi")
        stdout, run = self._run_main()
        self.assertEqual(stdout, "")
        self.assertTrue(ingest_worker.markers.is_done("s-short"))
        self.assertFalse(ingest_worker.distill_queue.is_queued("s-short"))
        run.assert_not_called()
        skipped = self._offer_events("s-short")
        self.assertEqual(skipped[-1]["status"], "skipped")
        self.assertEqual(skipped[-1]["reason"], "too_short")

    def test_scan_maps_agent_name_from_source_dir(self):
        codex_root = str(Path(self.tmp.name) / ".codex" / "sessions")
        self._write_session("s-codex", source_dir=codex_root)
        stdout, run = self._run_main(source_dirs=[codex_root])
        self.assertEqual(stdout, "")
        run.assert_called_once()
        self.assertEqual(run.call_args.args[3], "s-codex")
        self.assertEqual(self._offer_events("s-codex")[-1]["agent"], "codex")
        drained = [
            e for e in self._events() if e["event"] == "ingest_queue" and e.get("session_id") == "s-codex"
        ]
        self.assertEqual(drained[-1]["agent"], "codex")

    def test_scan_queues_a_long_transcript_whole(self):
        self._write_session("s-big", text="z" * 50_000)
        _stdout, run = self._run_main()
        self.assertIn("z" * 50_000, run.call_args.args[0])
        self.assertEqual(run.call_args.kwargs["chunk_chars"], 12000)

    # ── eligibility ─────────────────────────────────────────────────────────

    def test_fresh_retry_marker_is_not_reoffered(self):
        retry = Path(self.tmp.name) / "s-retry.retry"
        retry.write_text("0")
        session = Path(self.tmp.name) / "s-retry.jsonl"
        session.write_text("{}\n")

        self.assertFalse(ingest_worker._eligible(str(session)))

    def test_stale_retry_marker_is_reoffered(self):
        retry = Path(self.tmp.name) / "s-retry.retry"
        retry.write_text("0")
        stale = time.time() - ingest_worker.RETRY_TTL - 1
        os.utime(retry, (stale, stale))
        session = Path(self.tmp.name) / "s-retry.jsonl"
        session.write_text("{}\n")
        stable = time.time() - ingest_worker.STABLE_AGE_S - 1
        os.utime(session, (stable, stable))

        self.assertTrue(ingest_worker._eligible(str(session)))

    def test_unknown_worker_projection_raises(self):
        with self.assertRaises(ValueError):
            ingest_worker._log_worker_event("unknown", "ok")

    # ── drain path ──────────────────────────────────────────────────────────

    def _done_exists(self, sid):
        return (Path(self.tmp.name) / f"{sid}.ts").exists()

    def _retry_exists(self, sid):
        return (Path(self.tmp.name) / f"{sid}.retry").exists()

    def _last_event(self):
        event_path = Path(os.environ["BORING_EVENT_LOG"])
        return json.loads(event_path.read_text(encoding="utf-8").splitlines()[-1])

    def _queue(self, sid):
        distill_queue = ingest_worker.distill_queue
        distill_queue.enqueue(distill_queue.QueueItem(sid, "claude-code", "personal", "repo", "text"))

    def _drain_with(self, result=None, reachable=None):
        reachable = reachable or Ok(None)
        with (
            mock.patch.object(ingest_worker, "_reachable", return_value=reachable),
            mock.patch.object(ingest_worker.distill_run, "distill_and_remember", return_value=result) as run,
        ):
            ingest_worker._drain_queue()
        return run

    def test_a_raising_item_costs_one_try_and_does_not_stop_the_next(self):
        self._queue("q-a-boom")
        self._queue("q-b-good")

        def graph(text, origin, repo, sid, since, **_kwargs):
            if sid == "q-a-boom":
                raise TypeError("expected string or bytes-like object, got 'int'")
            return True

        with (
            mock.patch.object(ingest_worker, "_reachable", return_value=Ok(None)),
            mock.patch.object(ingest_worker.distill_run, "distill_and_remember", side_effect=graph),
        ):
            ingest_worker._drain_queue()

        self.assertEqual(ingest_worker.markers.retry_count("q-a-boom"), 1)
        self.assertTrue(self._done_exists("q-b-good"))
        failed = [e for e in self._events() if e.get("session_id") == "q-a-boom"][-1]
        self.assertEqual(failed["status"], "failed")
        self.assertIn("TypeError", failed["reason"])

    def test_a_session_that_keeps_failing_is_dead_on_the_fifth_try_and_is_not_requeued(self):
        for _ in range(7):
            self._queue("q-loop")
            self._drain_with(False)
        self.assertTrue(ingest_worker.markers.is_dead("q-loop"))
        self.assertFalse(ingest_worker.distill_queue.is_queued("q-loop"))
        runs = [e for e in self._events() if e.get("session_id") == "q-loop" and e["event"] == "ingest_queue"]
        self.assertEqual([e["status"] for e in runs], ["failed"] * 4 + ["dead"])

    def test_an_already_done_session_is_not_distilled_again(self):
        self._queue("q-done")
        ingest_worker.markers.mark_done("q-done")
        run = self._drain_with(True)
        run.assert_not_called()
        self.assertFalse(ingest_worker.distill_queue.is_queued("q-done"))
        self.assertEqual(self._last_event()["status"], "skipped")
        self.assertEqual(self._last_event()["reason"], "already_done")

    def test_an_unreachable_backend_defers_without_spending_a_try(self):
        self._queue("q-down")
        ingest_worker.markers.mark_retry("q-down", reason="earlier")
        run = self._drain_with(True, reachable=Err("llm down"))
        run.assert_not_called()
        self.assertEqual(ingest_worker.markers.retry_count("q-down"), 1)
        self.assertTrue(ingest_worker.distill_queue.is_queued("q-down"))
        self.assertEqual(self._last_event()["status"], "deferred")
        self.assertIn("llm down", self._last_event()["reason"])

    def test_a_day_over_the_distill_budget_defers_the_drain_and_leaves_items_queued(self):
        self._queue("q-over-budget")
        now = datetime.now(UTC).isoformat()
        # 2.5M input x $0.10 + 1M output x $0.50 per 1M = $0.75 per row; two rows = $1.50 > $1.00.
        row = {"ts": now, "llm_input_tokens": 2_500_000, "llm_output_tokens": 1_000_000}
        with mock.patch.object(
            ingest_worker.event_log, "recent_engine_events", return_value=[row, row]
        ) as read:
            run = self._drain_with(True)
        self.assertIn(read.call_args.kwargs["since_hours"], range(1, 25))
        run.assert_not_called()
        self.assertTrue(ingest_worker.distill_queue.is_queued("q-over-budget"))
        self.assertEqual(self._last_event()["status"], "deferred")
        self.assertIn("daily budget: $1.50 >= $1.00", self._last_event()["reason"])

    def test_budget_read_reaches_back_to_todays_window_midnight_not_utc_midnight(self):
        kst = timezone(timedelta(hours=9))
        cases = [
            (datetime(2026, 11, 12, 0, 30, tzinfo=kst), 1),
            (datetime(2026, 11, 12, 23, 59, tzinfo=kst), 24),
            # 2026-11-11T23:00Z: the UTC date is a day behind the KST date.
            (datetime(2026, 11, 12, 8, 0, tzinfo=kst), 8),
        ]
        for now, hours in cases:
            with self.subTest(now=now.isoformat()):
                self.assertEqual(ingest_worker._hours_since_window_midnight(now), hours)

    def test_a_clamped_engine_event_read_defers_the_drain_even_when_its_cost_is_small(self):
        self._queue("q-clamped")
        now = datetime.now(UTC).isoformat()
        # 1000 rows x ~$0.000002 is far under $1.00, but a full page may hide older rows of the day.
        rows = [{"ts": now, "llm_input_tokens": 10, "llm_output_tokens": 1}] * 1000
        with mock.patch.object(ingest_worker.event_log, "recent_engine_events", return_value=rows):
            run = self._drain_with(True)
        run.assert_not_called()
        self.assertTrue(ingest_worker.distill_queue.is_queued("q-clamped"))
        self.assertEqual(self._last_event()["status"], "deferred")
        self.assertIn("clamped at 1000", self._last_event()["reason"])

    def test_a_downed_door_defers_the_tick_without_spending_a_try(self):
        # E3a-1 — remember 는 문을 지나니, 문이 답이 없으면 시도를 태우지 않고 그대로 미룬다.
        self._queue("q-door-down")
        ingest_worker.markers.mark_retry("q-door-down", reason="earlier")
        with (
            mock.patch.object(ingest_worker, "check_drudge_writable", return_value=Ok(None)),
            mock.patch.object(
                ingest_worker, "_door_reachable", return_value=Err("door 127.0.0.1:7710 unreachable: refused")
            ),
            mock.patch.object(ingest_worker.distill_run, "distill_and_remember") as run,
        ):
            ingest_worker._drain_queue()
        run.assert_not_called()
        self.assertEqual(ingest_worker.markers.retry_count("q-door-down"), 1)
        self.assertTrue(ingest_worker.distill_queue.is_queued("q-door-down"))
        self.assertEqual(self._last_event()["status"], "deferred")
        self.assertIn("door", self._last_event()["reason"])

    def test_drain_only_prints_nothing_to_stdout(self):
        self._queue("q-now")
        out = io.StringIO()
        with (
            mock.patch.object(ingest_worker, "_reachable", return_value=Ok(None)),
            mock.patch.object(ingest_worker.distill_run, "distill_and_remember", return_value=True),
            mock.patch.object(ingest_worker.sys, "stdout", out),
        ):
            ingest_worker.main(["--drain-only"])
        self.assertEqual(out.getvalue(), "")
        self.assertTrue(self._done_exists("q-now"))

    def test_queue_success_marks_done_and_removes_file(self):
        self._queue("q-ok")
        run = self._drain_with(True)
        run.assert_called_once()
        self.assertEqual(run.call_args.args, ("text", "personal", "repo", "q-ok", None))
        self.assertTrue(self._done_exists("q-ok"))
        self.assertFalse(ingest_worker.distill_queue.is_queued("q-ok"))
        self.assertEqual(self._last_event()["status"], "ok")
        self.assertEqual(self._last_event()["event"], "ingest_queue")

    def test_queue_failure_marks_retry_and_keeps_file(self):
        self._queue("q-fail")
        self._drain_with(False)
        self.assertTrue(self._retry_exists("q-fail"))
        self.assertTrue(ingest_worker.distill_queue.is_queued("q-fail"))
        self.assertEqual(self._last_event()["status"], "failed")

    def test_queue_dead_removes_file(self):
        self._queue("q-dead")
        with mock.patch.dict(os.environ, {"MARKER_RETRY_MAX_ATTEMPTS": "1"}):
            self._drain_with(False)
        self.assertTrue(ingest_worker.markers.is_dead("q-dead"))
        self.assertFalse(ingest_worker.distill_queue.is_queued("q-dead"))
        self.assertEqual(self._last_event()["status"], "dead")


class ChunkedDistillTests(unittest.TestCase):
    """A long queued session goes through the worker to the real graph; only the model and remember are fake."""

    LIMIT = 12000
    MIDDLE = "가운데에만 있는 결정: 보랏빛 코뿔소는 7번 포트를 쓴다"
    NOTE = {
        "title": "조각 증류 시험 노트",
        "body": "\n".join(
            f"## {head}\nPR #12 를 make 로 3개 확인했다."
            for head in ("배경", "현재 상태", "목표", "결정", "근거", "결과", "다음")
        ),
        "claims": [
            {"subject": "s", "predicate": f"p{n}", "value": "PR #12 를 make 로 확인했다", "kind": kind}
            for n, kind in enumerate(("decision", "fact", "risk", "next"))
        ],
    }

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        env = mock.patch.dict(
            os.environ,
            {
                "BORING_EVENT_LOG": str(Path(self.tmp.name) / "events.ndjson"),
                "BORING_EVENT_SINK": "spool",
                "BORING_DISTILL_DAILY_USD": "100",
            },
        )
        env.start()
        self.addCleanup(env.stop)
        ingest_worker.markers.set_mark_dir(self.tmp.name)
        self.day_events = []
        engine_events = mock.patch.object(
            ingest_worker.event_log, "recent_engine_events", side_effect=lambda *a, **k: self.day_events
        )
        engine_events.start()
        self.addCleanup(engine_events.stop)

    def _long_text(self):
        before = [f"[user] 앞 턴 {n} PR #12 " + "a" * 900 for n in range(80)]
        after = [f"[assistant] 뒤 턴 {n} make " + "b" * 900 for n in range(80)]
        return "\n".join([*before, f"[assistant] {self.MIDDLE}", *after])

    def _drain(self, text):
        prompts, bodies = [], []

        def fake_llm(prompt):
            prompts.append(prompt)
            ingest_worker.llm._run_usage["llm_calls"] += 1
            ingest_worker.llm._run_usage["llm_input_tokens"] += 1_000_000  # $0.10 a call
            return json.loads(json.dumps(self.NOTE))

        def fake_remember(_title, body, *_args, **_kwargs):
            bodies.append(body)
            return mock.Mock(ok=True, status="remembered")

        item = ingest_worker.distill_queue.QueueItem("s-long", "claude-code", "personal", "repo", text)
        ingest_worker.distill_queue.enqueue(item)
        with (
            mock.patch.object(ingest_worker.llm, "call_llm", fake_llm),
            mock.patch("ohmyboring.adapters.engine.call_remember", fake_remember),
        ):
            result = ingest_worker._drain_one(item)
        return result, prompts, bodies

    @staticmethod
    def _transcript_of(prompt):
        return prompt.split("=== SESSION TRANSCRIPT ===\n", 1)[1]

    def test_a_sentence_only_in_the_middle_reaches_a_chunk_prompt(self):
        text = self._long_text()
        result, prompts, bodies = self._drain(text)
        sent = [self._transcript_of(p) for p in prompts]
        self.assertTrue(any(self.MIDDLE in part for part in sent), "middle sentence in no prompt")
        self.assertTrue(all(len(part) <= self.LIMIT for part in sent))
        self.assertEqual("".join(sent), text)
        self.assertEqual(result.status, "ok")
        self.assertNotIn("만 증류함", bodies[0])

    def test_a_short_record_is_one_call_with_the_unchanged_prompt(self):
        text = "[user] PR #12 를 make 로 확인해줘\n" + "[assistant] " + "c" * 11000
        _result, prompts, bodies = self._drain(text)
        self.assertEqual(len(prompts), 1)
        self.assertEqual(self._transcript_of(prompts[0]), text)
        self.assertNotIn("[조각", bodies[0])

    def test_spent_budget_stops_the_remaining_chunks_and_the_note_says_so(self):
        with mock.patch.dict(os.environ, {"BORING_DISTILL_DAILY_USD": "0.25"}):
            result, prompts, bodies = self._drain(self._long_text())
        self.assertEqual(len(prompts), 3)
        total = len(ingest_worker.distill_chunks.split(self._long_text(), self.LIMIT))
        self.assertEqual(
            bodies[0].splitlines()[0], f"조각 3/{total} 만 증류함 — daily budget: $0.30 >= $0.25"
        )
        self.assertEqual(result.status, "ok")

    def test_budget_gone_before_the_first_chunk_defers_without_spending_a_try(self):
        self.day_events = [
            {"ts": datetime.now(UTC).isoformat(), "llm_input_tokens": 2_000_000_000, "llm_output_tokens": 0}
        ]
        result, prompts, bodies = self._drain(self._long_text())
        self.assertEqual((prompts, bodies), ([], []))
        self.assertEqual(result.status, "deferred")
        self.assertTrue(ingest_worker.distill_queue.is_queued("s-long"))
        self.assertFalse(ingest_worker.markers.is_retry("s-long", ttl=3600))

    def test_chunk_cap_is_named_in_the_note(self):
        with mock.patch.dict(os.environ, {"BORING_DISTILL_MAX_CHUNKS": "4"}):
            _result, prompts, bodies = self._drain(self._long_text())
        total = len(ingest_worker.distill_chunks.split(self._long_text(), self.LIMIT))
        self.assertEqual(len(prompts), 4)
        self.assertEqual(bodies[0].splitlines()[0], f"조각 4/{total} 만 증류함 — 조각 수 상한 4")


class ReachableTests(unittest.TestCase):
    """E3a-1 — _reachable 안의 문 검사: 문 다운은 엔진·LLM 과 같은 Err 모양으로 접힌다."""

    def _listening_port(self):
        sock = socket.socket()
        sock.bind(("127.0.0.1", 0))
        sock.listen(1)
        self.addCleanup(sock.close)
        return sock.getsockname()[1]

    def _free_port(self):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            return s.getsockname()[1]

    def test_door_reachable_ok_when_the_socket_accepts(self):
        port = self._listening_port()
        with mock.patch.dict(os.environ, {"BORING_DOOR_URL": f"http://127.0.0.1:{port}"}):
            self.assertEqual(ingest_worker._door_reachable(), Ok(None))

    def test_door_reachable_err_names_the_door_like_engine_and_llm_do(self):
        port = self._free_port()
        with mock.patch.dict(os.environ, {"BORING_DOOR_URL": f"http://127.0.0.1:{port}"}):
            match ingest_worker._door_reachable():
                case Err(reason):
                    self.assertTrue(reason.startswith("door 127.0.0.1:"), reason)
                    self.assertIn("unreachable", reason)
                case other:
                    self.fail(f"expected Err, got {other!r}")

    def test_engine_down_never_asks_the_door(self):
        with (
            mock.patch.object(ingest_worker, "check_drudge_writable", return_value=Err("engine down")),
            mock.patch.object(ingest_worker, "_door_reachable") as door,
            mock.patch.object(ingest_worker, "_llm_reachable") as llm,
        ):
            result = ingest_worker._reachable()
        self.assertEqual(result, Err("engine down"))
        door.assert_not_called()
        llm.assert_not_called()

    def test_door_down_stops_before_the_llm(self):
        with (
            mock.patch.object(ingest_worker, "check_drudge_writable", return_value=Ok(None)),
            mock.patch.object(
                ingest_worker, "_door_reachable", return_value=Err("door 127.0.0.1:7710 unreachable: refused")
            ),
            mock.patch.object(ingest_worker, "_llm_reachable") as llm,
        ):
            result = ingest_worker._reachable()
        self.assertEqual(result, Err("door 127.0.0.1:7710 unreachable: refused"))
        llm.assert_not_called()

    def test_all_three_up_is_ok(self):
        with (
            mock.patch.object(ingest_worker, "check_drudge_writable", return_value=Ok(None)),
            mock.patch.object(ingest_worker, "_door_reachable", return_value=Ok(None)),
            mock.patch.object(ingest_worker, "_llm_reachable", return_value=Ok(None)),
        ):
            self.assertEqual(ingest_worker._reachable(), Ok(None))


class ImportWithoutPsycopgTest(unittest.TestCase):
    def test_worker_imports_when_psycopg_is_unavailable(self):
        code = (
            "import sys, importlib.util; sys.modules['psycopg'] = None; "
            f"s = importlib.util.spec_from_file_location('iw', {_ingest_worker_path!r}); "
            "m = importlib.util.module_from_spec(s); sys.modules['iw'] = m; s.loader.exec_module(m)"
        )
        done = subprocess.run(
            [sys.executable, "-c", code], env=os.environ.copy(), capture_output=True, text=True
        )
        self.assertEqual(done.returncode, 0, done.stderr)


if __name__ == "__main__":
    unittest.main()
