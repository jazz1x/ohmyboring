#!/usr/bin/env python3
"""Tests for uptake-verdict.py's machine-readable mode.

Run: python3 scripts/test_uptake_verdict.py

`--json` exists so every consumer reads the verdict's own numbers instead of recomputing them.
That only holds if the channel stays clean and the three outcomes stay distinguishable.
"""

import importlib.util
import io
import json
import os
import unittest
from contextlib import redirect_stderr, redirect_stdout
from datetime import UTC, date, timedelta
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
os.environ["BORING_EVENT_SINK"] = "spool"
_spec = importlib.util.spec_from_file_location("uptake_verdict", HERE / "uptake-verdict.py")
uv = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(uv)


def _day_before(day):
    return (date.fromisoformat(day) - timedelta(days=1)).isoformat()


def _day_after(day):
    return (date.fromisoformat(day) + timedelta(days=1)).isoformat()


#: A day inside the registered window and after the repair boundary, so the fixtures land in the
#: half the verdict reads. Derived, not written down: every reset moved it and every test broke.
IN_WINDOW = f"{_day_after(uv.verdict_core.WINDOW_SINCE)}T00:00:00+00:00"


def _event(session, used, total, when=IN_WINDOW):
    return {
        "event": "injection_uptake",
        "observed_at": when,
        "session_id": session,
        "attributes": {
            "agent": "claude-code",
            "used_prompts": used,
            "total_prompts": total,
            "used_control_prompts": 0,
            "used_hits": 0,
            "total_hits": total,
            "used_controls": 0,
            "total_controls": total,
        },
    }


class PerNoteDetailLeavesTheVerdictAlone(unittest.TestCase):
    """The per-note list rides the same event the verdict reads; the verdict must not move."""

    def test_sums_and_verdict_output_are_the_same_with_and_without_the_list(self):
        import tempfile

        import uptake_core

        snippet = "the pool died because deadpool recycled a closed socket " * 3
        hits = [{"source_path": f"/vault/wiki/wiki-{n:04d}.md", "snippet": snippet} for n in (7, 8)]
        with tempfile.TemporaryDirectory() as tmp:
            env = {
                "BORING_EVENT_LOG": os.path.join(tmp, "events.ndjson"),
                "BORING_EVENT_SINK": "spool",
                "BORING_INJECTION_LEDGER": os.path.join(tmp, "ledger.jsonl"),
            }
            with mock.patch.dict(os.environ, env):
                record = uptake_core.injection_record("s-verdict", "why", hits, 3)
                uptake_core.append_record(record)
                text = "[assistant] per wiki-0007.\n"
                expected = uptake_core.session_uptake([record], text)
                uv.distill_core.log_uptake_event(
                    "s-verdict", "repo", text, "claude-code", distill_skipped=False
                )
                with open(env["BORING_EVENT_LOG"], encoding="utf-8") as handle:
                    logged = [json.loads(line) for line in handle if line.strip()]
        event = next(e for e in logged if e["event"] == "injection_uptake")
        self.assertEqual((event["used_hits"], event["total_hits"]), (expected.used_hits, expected.total_hits))
        self.assertEqual(len(event["notes"]), 2, "the list is on the event the verdict reads")

        def row(attributes):
            return {
                "event": "injection_uptake",
                "observed_at": IN_WINDOW,
                "session_id": "s-verdict",
                "attributes": attributes,
            }

        plain = {k: v for k, v in event.items() if k not in ("ts", "component", "event", "status", "otel")}
        without = {k: v for k, v in plain.items() if k not in ("notes", "notes_handed")}
        outputs = []
        for attributes in (plain, without):
            out = io.StringIO()
            with mock.patch.object(uv, "fetch_events_paged", return_value=[row(attributes)]):
                with redirect_stdout(out), redirect_stderr(io.StringIO()):
                    uv.main(["--json"])
            outputs.append(out.getvalue())
        self.assertEqual(outputs[0], outputs[1])


class JsonMode(unittest.TestCase):
    def _run(self, rows, argv=("--json",)):
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(uv, "fetch_events_paged", return_value=rows):
            with redirect_stdout(out), redirect_stderr(err):
                code = uv.main(list(argv))
        return code, out.getvalue(), err.getvalue()

    def test_stdout_carries_only_the_payload(self):
        """Advisory prose on stdout is how a machine-readable mode stops being one.

        The unreported-sessions line prints on every run that has aged-out sessions, and it went
        to stdout before this — so the first `--json` consumer would have parsed a Korean sentence.
        """
        rows = [
            _event("a", 0, 10),
            {
                "event": "injection_unreported",
                "observed_at": "2026-09-13T00:00:00+00:00",
                "attributes": {"aged_sessions": 2, "aged_rows": 9},
            },
        ]
        code, out, err = self._run(rows)
        self.assertEqual(code, 0)
        payload = json.loads(out)  # must parse with nothing stripped
        self.assertEqual(payload["unreported"], {"sessions": 2, "prompts": 9})
        self.assertIn("측정 안 된 주입", err, "the human line must still be printed, on stderr")

    def test_the_paged_read_asks_for_injection_unreported_too(self):
        """C-VERDICT-UNREPORTED1: the fixture above hands rows in, so it never noticed that the read
        itself never asked for `injection_unreported` — the unmeasured-injection count was 0 on a
        live window. Here the rows come from the fake engine's per-name answers, as they do live.
        """
        unreported = {
            "event": "injection_unreported",
            "observed_at": IN_WINDOW,
            "attributes": {"aged_sessions": 2, "aged_rows": 9},
        }
        by_name = {"injection_uptake": [_event("a", 0, 10)], "injection_unreported": [unreported]}
        asked = []

        def events_all(_base, name, _since_hours):
            asked.append(name)
            return by_name.get(name, [])

        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(uv.engine_read, "events_all", side_effect=events_all):
            with redirect_stdout(out), redirect_stderr(err):
                code = uv.main(["--json"])
        self.assertEqual(code, 0)
        self.assertIn("injection_unreported", asked)
        self.assertEqual(json.loads(out.getvalue())["unreported"], {"sessions": 2, "prompts": 9})

    def test_an_unreachable_engine_is_not_an_empty_one(self):
        """Exit 2 and `reachable: false`, never a zero count.

        A caller that cannot tell these apart reads absence as a measurement — the failure this
        repo has now found in itself three times in one day.
        """
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(uv, "fetch_events_paged", return_value=None):
            with redirect_stdout(out), redirect_stderr(err):
                code = uv.main(["--json"])
        self.assertEqual(code, 2)
        self.assertEqual(json.loads(out.getvalue()), {"reachable": False})

    def test_the_floors_come_from_the_contract_not_from_here(self):
        """The sample floors are pre-registered in verdict_core; this script may not restate them."""
        code, out, _ = self._run([_event("a", 0, 10)])
        payload = json.loads(out)
        self.assertEqual(payload["floors"]["sessions"], uv.verdict_core.MIN_SESSIONS)
        self.assertEqual(payload["floors"]["prompts"], uv.verdict_core.MIN_INJECTED_PROMPTS)

    def test_pre_and_post_repair_stay_separate(self):
        """§8 D9: the window opens after the last repair, so a pre-repair row never reaches it."""
        rows = [
            _event("old", 5, 50, when=f"{_day_before(uv.verdict_core.WINDOW_SINCE)}T00:00:00+00:00"),
            _event("new", 0, 10, when=IN_WINDOW),
        ]
        _, out, _ = self._run(rows)
        payload = json.loads(out)
        self.assertEqual(payload["pre_repair"], {})
        self.assertEqual(payload["post_repair"]["claude-code"]["sessions"], 1)
        self.assertEqual(payload["post_repair"]["claude-code"]["used_prompts"], 0)


class Midpoint(unittest.TestCase):
    """PRD §2's one-time progress gate, exercised THROUGH THE CLI.

    An earlier version of these called `uv._midpoint()` directly and passed while the command
    returned something else entirely: `main()` hit its "no sample" early return first, so
    MIDPOINT_UNREADABLE was unreachable and the out-of-window silence was broken — before 09-08 an
    empty bucket exited 1 and doctor would have warned daily about a gate that is not due. The
    function was right and the wiring was wrong, which is the only place this gate can be wrong.
    """

    def _cli(self, rows, today, argv=("--midpoint",), url_ok=True):
        err = io.StringIO()
        fetch = (lambda *a, **k: rows) if url_ok else (lambda *a, **k: None)
        with mock.patch.object(uv, "fetch_events_paged", fetch):
            with mock.patch.dict(os.environ, {"BORING_TODAY": today}):
                with redirect_stdout(io.StringIO()), redirect_stderr(err):
                    code = uv.main(list(argv))
        return code, err.getvalue()

    def _events(self, per_session):
        return [_event(f"s{i}", 0, 10) for i in range(per_session)]

    def test_it_is_silent_outside_its_own_window(self):
        """Before the midpoint it is not due; after the close it is spent — and an empty sample
        must not turn either into noise."""
        thin = self._events(1)
        early, late = _day_before(uv.verdict_core.MIDPOINT), _day_after(uv.verdict_core.WINDOW_UNTIL)
        self.assertEqual(self._cli(thin, early)[0], uv.MIDPOINT_NOT_DUE)
        self.assertEqual(self._cli(thin, late)[0], uv.MIDPOINT_NOT_DUE)
        self.assertEqual(self._cli([], early)[0], uv.MIDPOINT_NOT_DUE)
        self.assertEqual(self._cli(thin, uv.verdict_core.MIDPOINT)[0], uv.MIDPOINT_SHORT)

    def test_nothing_to_read_is_not_a_shortfall(self):
        """No events at all is a failure of observation, not of sample — and it must survive the
        trip through `main()`, which is where it did not."""
        code, out = self._cli([], uv.verdict_core.MIDPOINT)
        self.assertEqual(code, uv.MIDPOINT_UNREADABLE, out)
        self.assertIn("관측 불가", out)

    def test_an_unreachable_engine_never_reads_as_a_shortfall(self):
        code, _ = self._cli([], uv.verdict_core.MIDPOINT, url_ok=False)
        self.assertEqual(code, 2)

    def test_the_floor_is_per_adapter(self):
        """Summing adapters would clear a gate neither of them clears."""
        rows = [_event("a", 0, 10) for _ in range(8)]
        rows += [
            dict(_event("k", 0, 10), attributes={**_event("k", 0, 10)["attributes"], "agent": "codex"})
            for _ in range(3)
        ]
        code, out = self._cli(rows, uv.verdict_core.MIDPOINT)
        self.assertEqual(code, uv.MIDPOINT_SHORT, out)
        self.assertIn("claude-code", out)
        self.assertIn("codex", out)

    def test_json_and_midpoint_refuse_each_other(self):
        """One answers with a payload, the other with an exit code; dropping either is silent."""
        code, out = self._cli(self._events(1), uv.verdict_core.MIDPOINT, argv=("--json", "--midpoint"))
        self.assertEqual(code, 2)
        self.assertIn("함께 못 쓴다", out)

    def test_not_due_and_met_are_different_exit_codes(self):
        """A shell told them apart by reading Korean prose, so a rephrase could swap them.

        Both mean "no action", which is exactly why they were collapsed — and why collapsing them
        made the message text load-bearing.
        """
        met = [_event(f"s{i}", 0, 10) for i in range(uv.verdict_core.MIDPOINT_MIN_SCORED)]
        self.assertEqual(self._cli(met, uv.verdict_core.MIDPOINT)[0], uv.MIDPOINT_OK)
        self.assertEqual(self._cli(met, "2026-09-13")[0], uv.MIDPOINT_NOT_DUE)
        self.assertNotEqual(uv.MIDPOINT_OK, uv.MIDPOINT_NOT_DUE)

    def test_the_gate_cannot_be_narrowed_to_one_adapter(self):
        """`--agent` would hide another adapter's shortfall — the sum the per-adapter rule forbids,
        arriving through a flag instead of arithmetic."""
        code, out = self._cli(
            self._events(1), uv.verdict_core.MIDPOINT, argv=("--midpoint", "--agent", "claude-code")
        )
        self.assertEqual(code, 2)
        self.assertIn("좁힐 수 없다", out)

    def test_the_window_runs_on_the_owners_calendar_not_utc(self):
        """The briefing fires at 08:00 KST, which is 23:00 UTC the day before.

        Measured against a UTC date, the 09-08 briefing says nothing and the 09-09 one carries the
        warning — handing back a day of a window that is short enough to be watched daily.
        """
        from datetime import datetime, timedelta

        V = uv.verdict_core
        self.assertEqual(V.WINDOW_TZ.utcoffset(None), timedelta(hours=9))
        midpoint = date.fromisoformat(V.MIDPOINT)
        run = datetime(midpoint.year, midpoint.month, midpoint.day, 8, 0, tzinfo=V.WINDOW_TZ)
        self.assertEqual(run.astimezone(UTC).date().isoformat(), _day_before(V.MIDPOINT))
        self.assertEqual(run.date().isoformat(), V.MIDPOINT, "the gate must be due on that run")

    def test_the_unset_path_reads_the_window_zone_not_utc(self):
        """`BORING_TODAY` is a back door, and every other test walks through it.

        That left `datetime.now(WINDOW_TZ)` — the wiring this whole change is about — untouched by
        the suite: swapping it for `timezone.utc` passed everything. The same shape as the defect
        the architect found last round, where the function was right and only the wiring was
        wrong, so it is asserted here without the override.
        """
        from datetime import datetime

        V = uv.verdict_core
        # 23:30 UTC is already the next day in the window's zone. If `window_today` reads UTC it
        # answers with yesterday, which is exactly the day the 08:00 KST briefing would lose.
        late = datetime(2026, 9, 18, 23, 30, tzinfo=UTC)

        class _Frozen(datetime):
            @classmethod
            def now(cls, tzinfo=None):
                return late.astimezone(tzinfo) if tzinfo else late

        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("BORING_TODAY", None)
            with mock.patch.object(V, "datetime", _Frozen):
                self.assertEqual(V.window_today(), _day_after(late.date().isoformat()))
                self.assertEqual(late.date().isoformat(), "2026-09-18", "UTC would say yesterday")

    def test_a_malformed_override_falls_back_loudly(self):
        """A back door that turns the measurement off by accident is worse than no back door.

        Measured before this guard: `2026-9-8` — the zero-padding people actually type — plus
        `internal` and `20260908` each compare below MIDPOINT under the lexical comparison, so the
        gate went quiet with no error anywhere. Falls back to the real clock rather than raising,
        because this runs inside the morning briefing: a wrong variable should cost a warning, not
        the day's report.
        """
        V = uv.verdict_core
        V.window_today.__wrapped__ if hasattr(V.window_today, "__wrapped__") else None
        for bad in ("2026-9-8", "internal", "20260908", "2026-09-08T00:00:00"):
            err = io.StringIO()
            with mock.patch.dict(os.environ, {"BORING_TODAY": bad}):
                with redirect_stderr(err):
                    got = V.window_today()
            self.assertNotEqual(got, bad, f"{bad!r} must not be taken as a date")
            self.assertIn("YYYY-MM-DD", err.getvalue(), bad)

        with mock.patch.dict(os.environ, {"BORING_TODAY": uv.verdict_core.MIDPOINT}):
            self.assertEqual(V.window_today(), uv.verdict_core.MIDPOINT, "a well-formed override still works")

    def test_the_dates_are_not_spelled_here(self):
        """The gate reads `verdict_core`, which the PRD-transcription test covers."""
        source = (HERE / "uptake-verdict.py").read_text(encoding="utf-8")
        self.assertNotIn(uv.verdict_core.MIDPOINT, source, "the midpoint date is owned by verdict_core")
        self.assertNotIn(uv.verdict_core.WINDOW_UNTIL, source, "the window close is owned by verdict_core")


class WindowScoping(unittest.TestCase):
    """The window is the population; asking for all of history puts the server's cap between
    the two, and the coverage denominator arrives already truncated."""

    def test_hours_since_covers_the_window_and_never_undercuts_it(self):
        from datetime import datetime

        tz = uv.verdict_core.WINDOW_TZ
        now = datetime(2026, 9, 12, 16, 30, tzinfo=tz)
        hours = uv.hours_since("2026-09-12", now=now)
        self.assertGreaterEqual(hours, 17, "must cover every hour since the window opened")
        self.assertLessEqual(hours, 19, "and not ask for days more than it needs")
        same = uv.hours_since("2026-09-12", now=datetime(2026, 9, 12, 0, 0, tzinfo=tz))
        self.assertGreaterEqual(same, 1, "a window that just opened still asks for a whole hour")
        self.assertIsNone(uv.hours_since("not-a-date"), "an unparsable date scopes nothing")

    def test_main_scopes_its_own_fetch_to_the_window(self):
        """The wiring, not the function. `fetch_events` taking a scope proves nothing if `main`
        calls it without one — that shape has shipped here before (a helper built and its caller
        left unchanged), and the cost is the coverage denominator arriving truncated again."""
        seen = {}

        def _fetch(url, since_hours=None):
            seen["since_hours"] = since_hours
            return []

        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(uv, "fetch_events_paged", _fetch):
            with redirect_stdout(out), redirect_stderr(err):
                uv.main([])
        self.assertIsNotNone(seen["since_hours"], "main must scope the fetch to the window")
        self.assertGreaterEqual(seen["since_hours"], 1)

    def test_the_request_carries_the_window_scope(self):
        seen = {}

        class _Resp:
            def __enter__(self):
                return self

            def __exit__(self, *a):
                return False

            def read(self):
                return json.dumps({"entries": [], "maybe_truncated": False}).encode()

        def _urlopen(url, timeout=0):
            seen.setdefault("urls", []).append(url)
            return _Resp()

        with mock.patch.object(uv.urllib.request, "urlopen", _urlopen):
            uv.fetch_events("http://engine", 5000, since_hours=42)
        self.assertTrue(seen["urls"], "the fetch must have asked for something")
        for url in seen["urls"]:
            self.assertIn("since_hours=42", url)


class SessionEndDenominator(unittest.TestCase):
    """`distill_resolution` counts distillation runs (PRD §3), so a session distilled mid-flight
    sits in the coverage denominator before it could be scored. `session_end` fires once, at the
    end. But it only exists for sessions that ended after it shipped, so its absence in an older
    window must not read as "no session ended"."""

    def _end(self, session, when=IN_WINDOW, **attrs):
        return {
            "event": "session_end",
            "observed_at": when,
            "session_id": session,
            "attributes": {"agent": "claude-code", **attrs},
        }

    def _distill(self, session, when=IN_WINDOW, reason=None):
        return {
            "event": "distill_resolution",
            "observed_at": when,
            "session_id": session,
            "attributes": {"reason": reason} if reason else {},
        }

    def test_session_end_wins_over_distillation_runs(self):
        rows = [
            self._distill("a"),
            self._distill("a"),
            self._distill("b"),
            self._end("a"),
            _event("a", 1, 10),
        ]
        total, scored, _automated, source = uv.session_counts(
            rows, uv.verdict_core.WINDOW_SINCE, uv.verdict_core.WINDOW_UNTIL
        )
        self.assertEqual(source, "session_end")
        self.assertEqual(total, 1, "b was distilled mid-flight and has not ended")
        self.assertEqual(scored, 1)

    def test_no_session_end_in_the_window_falls_back_rather_than_reporting_zero(self):
        rows = [self._distill("a"), self._distill("b"), _event("a", 1, 10)]
        total, _scored, _automated, source = uv.session_counts(
            rows, uv.verdict_core.WINDOW_SINCE, uv.verdict_core.WINDOW_UNTIL
        )
        self.assertEqual(source, "distill_resolution")
        self.assertEqual(total, 2, "an older window must not read as zero sessions")

    def test_an_ended_session_with_no_uptake_row_is_the_clause_firing(self):
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(uv, "fetch_events_paged", lambda *a, **k: [self._end("a")]):
            with redirect_stdout(out), redirect_stderr(err):
                code = uv.main([])
        self.assertEqual(code, 1)
        # Without --json the human line is the output, so it goes to stdout.
        self.assertIn("계측 조사", out.getvalue() + err.getvalue())

    def test_no_ended_session_is_an_empty_sample_not_a_fault(self):
        out, err = io.StringIO(), io.StringIO()
        rows = [self._end("a", when="2026-08-01T00:00:00+00:00")]  # outside the window
        with mock.patch.object(uv, "fetch_events_paged", lambda *a, **k: rows):
            with redirect_stdout(out), redirect_stderr(err):
                uv.main([])
        self.assertNotIn("계측 조사", out.getvalue() + err.getvalue())


class RepeatedSessionEnd(unittest.TestCase):
    """`session_end` is the denominator §2 reads: scored sessions over sessions this channel
    could have reached. A reopened session fires SessionEnd again, and each firing with
    records emits an `injection_uptake` row — count rows and one session reads as three,
    doubling the sample floor while the rate stays unchanged, which is the shape nothing
    on the page notices. Only the newest firing's counters may stand for the session."""

    def _payload(self, rows):
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(uv, "fetch_events_paged", return_value=rows):
            with redirect_stdout(out), redirect_stderr(err):
                code = uv.main(["--json"])
        self.assertEqual(code, 0, err.getvalue())
        return json.loads(out.getvalue())

    def test_a_session_that_ended_three_times_is_one_session(self):
        day = uv.verdict_core.WINDOW_SINCE
        rows = [
            _event("one-session", 0, 10, when=f"{day}T01:00:00+00:00"),
            _event("one-session", 0, 20, when=f"{day}T02:00:00+00:00"),
            _event("one-session", 0, 30, when=f"{day}T03:00:00+00:00"),
        ]
        claude = self._payload(rows)["post_repair"]["claude-code"]
        self.assertEqual(claude["sessions"], 1)
        self.assertEqual(claude["total_prompts"], 30)

    def test_two_sessions_that_ended_in_the_same_second_are_two_sessions(self):
        day = uv.verdict_core.WINDOW_SINCE
        same_second = f"{day}T04:00:00+00:00"
        rows = [
            _event("session-a", 0, 10, when=same_second),
            _event("session-b", 0, 20, when=same_second),
        ]
        claude = self._payload(rows)["post_repair"]["claude-code"]
        self.assertEqual(claude["sessions"], 2)
        self.assertEqual(claude["total_prompts"], 30)


class WindowLargerThanOnePage(unittest.TestCase):
    """C-VERDICT-REOPEN1: `/events` clamps `limit` to 1000 rows and the last window held more, so
    the number the script printed was a lower bound of its own sample. The default read has to walk
    the pages, and the verdict has to come out the same way it would have on a feed with no cap."""

    N = 2500

    def test_a_window_that_fits_one_page_reads_the_same_by_both_paths(self):
        """The change moves the read, not the count: where the cap never bit, the old read and the
        new one hand `collect` the same rows, so the printed verdict is byte-identical."""
        outputs = []
        for argv in ([], ["--source", "events"]):
            urlopen, _ = self._serve(self._rows(900))
            out = io.StringIO()
            with mock.patch.object(uv.urllib.request, "urlopen", urlopen):
                with mock.patch.object(uv.engine_read.urllib.request, "urlopen", urlopen):
                    with redirect_stdout(out), redirect_stderr(io.StringIO()):
                        uv.main(["--json", *argv])
            outputs.append(out.getvalue())
        self.assertEqual(outputs[0], outputs[1])

    def test_a_uniform_feed_keeps_its_rate_when_the_cap_comes_off(self):
        """Same ledger, before and after: 1000 of 2500 sessions seen, then 2500 of 2500. With one
        rate everywhere the rate cannot move — only the sample grows."""
        rows = [dict(r, attributes=dict(r["attributes"], used_prompts=2)) for r in self._rows(self.N)]
        rates = []
        for argv in (["--source", "events"], []):
            urlopen, _ = self._serve(rows)
            out = io.StringIO()
            with mock.patch.object(uv.urllib.request, "urlopen", urlopen):
                with mock.patch.object(uv.engine_read.urllib.request, "urlopen", urlopen):
                    with redirect_stdout(out), redirect_stderr(io.StringIO()):
                        uv.main(["--json", *argv])
            c = json.loads(out.getvalue())["post_repair"]["claude-code"]
            rates.append((c["sessions"], c["used_prompts"], c["total_prompts"]))
        self.assertEqual(rates, [(1000, 2000, 10000), (2500, 5000, 25000)])
        self.assertEqual(rates[0][1] / rates[0][2], rates[1][1] / rates[1][2])

    @staticmethod
    def _rows(n):
        # id grows with time; newest 1000 are control-heavy on purpose, so a read that stops at
        # the first page would not just be smaller, it would be a different sample.
        out = []
        for i in range(1, n + 1):
            used = 0 if i > n - 1000 else 2
            row = _event(f"s{i}", used, 10)
            row["id"] = i
            out.append(row)
        return out

    def _serve(self, rows):
        """A `urlopen` stand-in for the engine's `/events`: 1000-row clamp, newest first by id,
        `before_id` cursor, `maybe_truncated` from the clamp itself."""
        import urllib.parse as up

        seen = []

        class _Resp:
            def __init__(self, body):
                self.body = body

            def __enter__(self):
                return self

            def __exit__(self, *a):
                return False

            def read(self):
                return json.dumps(self.body).encode()

        def _urlopen(req, timeout=0):
            url = req if isinstance(req, str) else req.full_url
            seen.append(url)
            q = {k: v[0] for k, v in up.parse_qs(up.urlparse(url).query).items()}
            hits = [r for r in rows if r["event"] == q.get("event", r["event"])]
            if "before_id" in q:
                hits = [r for r in hits if r["id"] < int(q["before_id"])]
            hits.sort(key=lambda r: -r["id"])
            limit = min(int(q.get("limit", 1000)), 1000)
            page = hits[:limit]
            return _Resp({"entries": page, "maybe_truncated": len(hits) > limit, "limit_applied": limit})

        return _urlopen, seen

    def _verdict(self, argv):
        urlopen, seen = self._serve(self._rows(self.N))
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(uv.urllib.request, "urlopen", urlopen):
            with mock.patch.object(uv.engine_read.urllib.request, "urlopen", urlopen):
                with redirect_stdout(out), redirect_stderr(err):
                    code = uv.main(["--json", *argv])
        return code, json.loads(out.getvalue()), err.getvalue(), seen

    def test_the_default_read_counts_every_row_of_a_window_over_one_page(self):
        code, payload, err, seen = self._verdict([])
        claude = payload["post_repair"]["claude-code"]
        self.assertEqual(claude["sessions"], self.N, f"2500 of 2500 sessions expected, stderr: {err}")
        self.assertEqual(claude["used_prompts"], 2 * (self.N - 1000))
        self.assertNotIn("came back full", err)
        self.assertGreater(len([u for u in seen if "injection_uptake" in u]), 2, "it must have walked pages")

    def test_the_one_page_read_is_the_old_lower_bound_and_says_so(self):
        _, payload, err, _ = self._verdict(["--source", "events"])
        self.assertEqual(payload["post_repair"]["claude-code"]["sessions"], 1000)
        self.assertIn("came back full", err)

    def test_the_default_source_is_the_paged_one(self):
        with mock.patch.object(uv, "fetch_events_paged", return_value=[]) as paged:
            with mock.patch.object(uv, "fetch_events", return_value=[]) as one:
                with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                    uv.main([])
        self.assertTrue(paged.called)
        self.assertFalse(one.called)


if __name__ == "__main__":
    unittest.main(verbosity=2)
