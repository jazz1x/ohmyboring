"""Regenerates split_settle_python.json: what the Python door settles around POST
/repairs/split-subjects (C-PORT-S3).

Run from the repo root:
  uv run --locked --extra memory --with-requirements requirements.txt --with "psycopg[binary]>=3.2" \
      python drudge/tests/fixtures/split_settle_python_golden.py \
      > drudge/tests/fixtures/split_settle_python.json
(the door's own runtime — fastapi, slack-sdk, psycopg — is not in the locked dev env)

The real door app (agents/door/door.py, engine mode — the default) runs in-process under the
Starlette test client. Its engine is a fake: the answers to POST /repairs/split-subjects and
/repairs/split-subjects/reread are scripted per case, using the counts the fixture rows give
(tests/fixtures/split_subjects_post_python.json). Its Slack is a fake client that holds a card
message and records `conversations_history` / `chat_update` calls. Recorded per case: the door's
status and body text (bytes as json.dumps wrote them), the Slack calls, and the body the door sent
to the engine's reread. A second block records the pure parts: the row check, and the row's blocks
for each reread outcome.
"""

import copy
import importlib
import json
import os
import sys
import threading
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[3]
sys.path[:0] = [str(ROOT), str(ROOT / "src")]
os.environ.setdefault("BORING_EVENT_SINK", "spool")
os.environ.setdefault("BORING_EVENT_LOG", "/private/tmp/split-settle-golden-events.ndjson")
os.environ.pop("DOOR_LINK_WRITER", None)
os.environ.pop("DOOR_REREAD_IMPL", None)

door = importlib.import_module("agents.door.door")
card_types = door.card_types
card_view = door.card_view

CHANNEL, CARD_TS = "C0SPLIT", "1700000000.000100"
ROW = {"channel": CHANNEL, "card_ts": CARD_TS, "idx": 0}


def status(idx, text="⏳ 진행 중…"):
    return {
        "type": "context",
        "block_id": f"card:{idx}:status",
        "elements": [{"type": "mrkdwn", "text": text}],
    }


def buttons(idx):
    return {
        "type": "actions",
        "block_id": f"row{idx}",
        "elements": [
            {
                "type": "button",
                "action_id": f"card:{idx}:do",
                "text": {"type": "plain_text", "text": "합치기"},
            },
            {
                "type": "button",
                "action_id": f"card:{idx}:skip",
                "text": {"type": "plain_text", "text": "건너뛰기"},
            },
        ],
    }


def head(idx):
    return {"type": "section", "text": {"type": "mrkdwn", "text": f"row {idx}"}}


def card(row_blocks):
    return [{"type": "header", "text": {"type": "plain_text", "text": "card"}}, *row_blocks]


CARDS = {
    "pending": card([head(0), status(0), head(1), buttons(1), head(2), status(2)]),
    "buttons": card([head(0), buttons(0), head(1), buttons(1), head(2), status(2)]),
    "gone": card([head(1), buttons(1), head(2), status(2)]),
}


class FakeSlack:
    def __init__(self, blocks, ts=CARD_TS):
        self.blocks, self.ts = blocks, ts
        self.history, self.update = None, None

    def conversations_history(self, **kw):
        self.history = kw
        if self.blocks is None:
            return {"messages": []}
        return {"messages": [{"ts": self.ts, "blocks": copy.deepcopy(self.blocks)}]}

    def chat_update(self, **kw):
        self.update = kw


def run_case(case):
    """One POST through the door; returns what it answered and what it did."""
    engine_calls = []
    reread_seen = threading.Event()
    settled = threading.Event()

    def fetch(url, body, headers, method):
        path = url.rsplit("/repairs", 1)[1]
        engine_calls.append((path, body))
        if path == "/split-subjects":
            script = case["engine"]
            if script == "timeout":
                raise OSError("timed out")
            return door._pass_through(script[0], script[1].encode(), "application/json")
        reread_seen.set()
        return door._pass_through(
            200,
            json.dumps(case.get("reread", {"outcome": "done", "remaining_variants": 1})).encode(),
            "application/json",
        )

    slack_state = case.get("card", "pending")
    slack = (
        None
        if slack_state == "no_token"
        else FakeSlack(None if slack_state == "missing_message" else CARDS[slack_state])
    )
    real_show = door._show_row

    def show(row, outcome, lang):
        real_show(row, outcome, lang)
        settled.set()

    from fastapi.testclient import TestClient

    with (
        mock.patch.object(door, "_fetch", side_effect=fetch),
        mock.patch.object(door, "_slack_client", return_value=slack),
        mock.patch.object(door, "_show_row", side_effect=show),
        mock.patch.object(door.boring_config, "note_lang", return_value=case.get("lang", "ko")),
    ):
        client = TestClient(door.app)
        response = client.post(
            "/repairs/split-subjects", content=case["body"], headers=case.get("headers", {})
        )
        wants_row = '"row"' in case["body"] and case.get("settles", False)
        if wants_row:
            assert settled.wait(10), f"{case['name']}: the row was never settled"
        elif case.get("rereads", False):
            assert reread_seen.wait(10), f"{case['name']}: no reread"
    reread = [json.loads(b) for p, b in engine_calls if p == "/split-subjects/reread"]
    return {
        "name": case["name"],
        "body_in": case["body"],
        "headers": case.get("headers", {}),
        "lang": case.get("lang", "ko"),
        "engine": case["engine"],
        "reread_outcome": case.get("reread", {"outcome": "done", "remaining_variants": 1}),
        "card": slack_state,
        "status": response.status_code,
        "body": response.content.decode(),
        "history": slack.history if slack else None,
        "update": slack.update if slack else None,
        "reread": reread[0] if reread else None,
        "engine_split_posts": sum(1 for p, _ in engine_calls if p == "/split-subjects"),
        "detail_free": case.get("detail_free", False),
    }


ENGINE_202 = (
    202,
    '{"subject":"foo-bar","deleted_rows":3,"reread_notes":2,"remaining_variants":null,"owner_held":["n/a.md"],"sync":"started"}',
)
ENGINE_202_OWNER = (
    202,
    '{"subject":"foo-bar","deleted_rows":5,"reread_notes":3,"remaining_variants":null,"owner_held":[],"sync":"started"}',
)
ENGINE_404 = (404, '{"error":"no split-subject group for that subject"}')
ENGINE_502 = (502, '{"error":"store unreachable","detail":"connection refused"}')
OWNER = {"x-boring-owner-token": "tok"}


def req(subject, row=ROW):
    body = {"subject": subject}
    if row is not False:
        body["row"] = row
    return json.dumps(body)


CASES = [
    dict(name="ok_pending", body=req("foo-bar"), engine=ENGINE_202, settles=True, rereads=True),
    dict(name="ok_buttons", body=req("foo-bar"), engine=ENGINE_202, card="buttons", settles=True),
    dict(name="ok_en", body=req("foo-bar"), engine=ENGINE_202, lang="en", settles=True),
    dict(name="ok_owner", body=req("foo-bar"), headers=OWNER, engine=ENGINE_202_OWNER, settles=True),
    dict(name="ok_idx_string", body=req("foo-bar", {**ROW, "idx": "2"}), engine=ENGINE_202, settles=True),
    dict(name="ok_no_row", body=req("foo-bar", False), engine=ENGINE_202, rereads=True),
    dict(
        name="ok_null_row",
        body=json.dumps({"subject": "foo-bar", "row": None}),
        engine=ENGINE_202,
        rereads=True,
    ),
    dict(name="ok_row_gone", body=req("foo-bar"), engine=ENGINE_202, card="gone", settles=True),
    dict(
        name="ok_message_missing",
        body=req("foo-bar"),
        engine=ENGINE_202,
        card="missing_message",
        settles=True,
    ),
    dict(name="ok_no_token", body=req("foo-bar"), engine=ENGINE_202, card="no_token", settles=True),
    dict(
        name="reread_failed",
        body=req("foo-bar"),
        engine=ENGINE_202,
        settles=True,
        reread={"outcome": "failed", "error": {"error": "ingest failed"}},
    ),
    dict(name="not_found", body=req("nope"), engine=ENGINE_404),
    dict(name="not_text_subject", body=req(5), engine=ENGINE_404),
    dict(name="unanswered_502", body=req("foo-bar"), engine=ENGINE_502, settles=True, rereads=True),
    dict(name="unanswered_502_no_row", body=req("foo-bar", False), engine=ENGINE_502, rereads=True),
    dict(name="unanswered_timeout", body=req("foo-bar"), engine="timeout", settles=True, rereads=True),
    dict(name="unanswered_timeout_en", body=req("foo-bar"), engine="timeout", lang="en", settles=True),
    dict(name="bad_json", body="x", engine=ENGINE_202),
    dict(name="bad_array", body="[]", engine=ENGINE_202),
    dict(name="bad_empty", body="{}", engine=ENGINE_202),
    dict(name="bad_subject_empty", body='{"subject":""}', engine=ENGINE_202),
    dict(name="bad_subject_null", body='{"subject":null}', engine=ENGINE_202),
    dict(
        name="bad_row_missing_fields",
        body=req("foo-bar", {"channel": "C1"}),
        engine=ENGINE_202,
        detail_free=True,
    ),
    dict(name="bad_row_string", body=req("foo-bar", "x"), engine=ENGINE_202, detail_free=True),
    dict(
        name="bad_row_idx_float",
        body=req("foo-bar", {**ROW, "idx": 2.5}),
        engine=ENGINE_202,
        detail_free=True,
    ),
    dict(
        name="bad_row_channel_int",
        body=req("foo-bar", {**ROW, "channel": 1}),
        engine=ENGINE_202,
        detail_free=True,
    ),
]

ROW_PROBES = [
    {"channel": "C", "card_ts": "1.2", "idx": 0},
    {"channel": "C", "card_ts": "1.2", "idx": "2"},
    {"channel": "C", "card_ts": "1.2", "idx": 2.0},
    {"channel": "C", "card_ts": "1.2", "idx": 2.5},
    {"channel": "C", "card_ts": "1.2", "idx": True},
    {"channel": "C", "card_ts": "1.2", "idx": None},
    {"channel": "C", "card_ts": "1.2", "idx": " 3 "},
    {"channel": "C", "card_ts": "1.2", "idx": "+3"},
    {"channel": "C", "card_ts": "1.2", "idx": "3.0"},
    {"channel": "C", "card_ts": "1.2", "idx": "1_0"},
    {"channel": "C", "card_ts": "1.2", "idx": "1__0"},
    {"channel": "C", "card_ts": "1.2", "idx": "٣"},
    {"channel": "C", "card_ts": "1.2", "idx": "1e2"},
    {"channel": "C", "card_ts": "1.2", "idx": -1},
    {"channel": 1, "card_ts": "1.2", "idx": 0},
    {"channel": "C", "card_ts": 1.2, "idx": 0},
    {"channel": "C", "card_ts": "1.2", "idx": 0, "extra": 1},
    {"channel": "C"},
    "x",
    [1],
    5,
    {},
]

ERRORS = [
    "ingest failed",
    {"error": "ingest failed"},
    {"error": 'it\'s "quoted" \\ back\nline'},
    {"error": "it's fine"},
    "recount: connection closed",
    ["a", 1, None, True, 2.5],
    "x" * 150
    + " tail words that run past the two hundred char cut so the word boundary rule shows & <b>escapes</b> "
    + "y" * 60,
    "z" * 260,
]


def outcome_blocks(merge, answer, lang, state, idx=0):
    merged = door._Merged(
        merge["subject"], merge["deleted_rows"], merge["reread_notes"], merge["owner_held"], None
    )
    outcome = door._engine_outcome(merged, answer, lang)
    marked = card_view.mark_progress(copy.deepcopy(CARDS[state]), idx, outcome, lang=lang)
    return {"rejected": marked.reason} if isinstance(marked, card_types.Rejected) else marked


def unanswered_blocks(reason, lang, state):
    outcome = card_view.merge_unanswered_outcome(reason, lang=lang)
    return card_view.mark_progress(copy.deepcopy(CARDS[state]), 0, outcome, lang=lang)


def outcome_cases():
    out = []
    merge = {"subject": "foo-bar", "deleted_rows": 3, "reread_notes": 2, "owner_held": ["n/a.md", "n/b.md"]}
    for lang in ("ko", "en"):
        for state in ("pending", "buttons", "gone"):
            for answer in (
                {"outcome": "done", "remaining_variants": 1},
                {"outcome": "pending"},
                *({"outcome": "failed", "error": e} for e in ERRORS),
            ):
                out.append(
                    {
                        "merge": merge,
                        "answer": answer,
                        "lang": lang,
                        "card": state,
                        "blocks": outcome_blocks(merge, answer, lang, state),
                    }
                )
        for state in ("pending", "buttons"):
            for reason in ("engine answered 502", "engine unreachable: timed out"):
                out.append(
                    {
                        "unanswered": reason,
                        "lang": lang,
                        "card": state,
                        "blocks": unanswered_blocks(reason, lang, state),
                    }
                )
    quiet = {**merge, "owner_held": []}
    out.append(
        {
            "merge": quiet,
            "answer": {"outcome": "done", "remaining_variants": 0},
            "lang": "ko",
            "card": "pending",
            "blocks": outcome_blocks(quiet, {"outcome": "done", "remaining_variants": 0}, "ko", "pending"),
        }
    )
    return out


def row_probes():
    out = []
    for probe in ROW_PROBES:
        try:
            row = card_types.RowRef.model_validate(probe)
            out.append({"row": probe, "ok": {"channel": row.channel, "card_ts": row.card_ts, "idx": row.idx}})
        except Exception:  # noqa: BLE001 — pydantic's ValidationError
            out.append({"row": probe, "ok": None})
    return out


def main():
    golden = {
        "cards": CARDS,
        "route": [run_case(c) for c in CASES],
        "outcomes": outcome_cases(),
        "rows": row_probes(),
    }
    json.dump(golden, sys.stdout, ensure_ascii=False, indent=1)
    sys.stdout.write("\n")


if __name__ == "__main__":
    main()
