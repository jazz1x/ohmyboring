"""Test-only: drives the real boring-card plugin for tests/card_press_parity.rs, never imported anywhere else.

  driver.py dump            print the cards the scenes press (blocks, card_row entries) as JSON
  driver.py press <file>    run the plugin's _handler / _view_handler on the event file the Rust
                            side's hook would have written (its flat payload is turned back into the
                            raw Slack body the plugin reads)

The model seat is scripted by PRESS_PARITY_MODEL: `reply:<text>` answers, `error:<text>` raises,
unset is a hermes without ctx.llm. The prompt it was asked goes to PRESS_PARITY_PROMPT_OUT.
"""

import asyncio
import importlib.util
import json
import os
import sys
import types
from pathlib import Path

REPO = Path(os.environ["BORING_CARD_ROOT"])
for sub in ("agents/slack", "agents/shared", "src"):
    sys.path.insert(0, str(REPO / sub))

import card_types  # noqa: E402
import card_view  # noqa: E402

CARD_TS = "1790000000.000100"

_REPAIR = card_types.Repair(
    subject="foodspring-front",
    variants=["foodspring front", "foodspring-front"],
    rows=3218,
    notes=212,
)
_PROPOSALS = [
    card_types.Proposal(
        subject="주어 하나",
        note="/vault/wiki/wiki-0576.md",
        register="stalled",
        bottleneck="첫째 병목 열자 이상 문장입니다",
        advice="첫째 조언 열자 이상 문장입니다",
        evidence=[
            card_types.Evidence(note="/vault/wiki/wiki-0576.md", quote="근거 인용문 열자 이상", line=1)
        ],
    ),
    card_types.Proposal(
        subject="주어 둘",
        note="/vault/wiki/wiki-0900.md",
        register="risks",
        bottleneck="둘째 병목 열자 이상 문장입니다",
        advice="둘째 조언 열자 이상 문장입니다",
        evidence=[
            card_types.Evidence(note="/vault/wiki/wiki-0900.md", quote="근거 인용문 열자 이상", line=2)
        ],
    ),
]
_REVIEWS = [
    card_types.ProposedVerdict(
        session_id="sess-agent-1", note="/vault/wiki/wiki-0700.md", kind="used", at="t-1"
    ),
]
_MORE_PROPOSALS = [
    *_PROPOSALS,
    _PROPOSALS[0].model_copy(update={"subject": "주어 셋", "note": "/vault/wiki/wiki-0950.md"}),
]
_MORE_REVIEWS = [
    card_types.ProposedVerdict(
        session_id=f"sess-agent-{i}", note=f"/vault/wiki/wiki-07{i:02d}.md", kind="used", at=f"t-{i}"
    )
    for i in range(3)
]
_MORE_SAMPLES = [
    card_types.ProposedVerdict(
        session_id=f"sx{i}", note=f"/vault/wiki/wiki-08{i:02d}.md", kind="used", at=f"u-{i}"
    )
    for i in range(2)
]


def _entries(rows):
    return [
        {"id": 100 + i, "observed_at": "2026-09-21T00:00:00+00:00", "attributes": row.fields(CARD_TS)}
        for i, row in enumerate(rows)
    ]


def dump():
    plain = card_view.build_card(
        _PROPOSALS, repairs=[_REPAIR], repairs_total_groups=1, reviews=_REVIEWS, lang="ko"
    )
    more = card_view.build_card(
        _MORE_PROPOSALS,
        repairs=[
            _REPAIR,
            _REPAIR.model_copy(update={"subject": "other-subject", "variants": ["o s", "o-s"]}),
        ],
        repairs_total_groups=2,
        reviews=_MORE_REVIEWS,
        samples=_MORE_SAMPLES[:1],
        samples_hidden=_MORE_SAMPLES[1:],
        caps=card_view.RowCaps(repairs=1, advice=1, reviews=2),
        lang="ko",
    )
    page_ts = "1790000050.000200"

    def prop(i, long=0, pairs=None):
        note = f"/vault/wiki/wiki-07{i:02d}.md"
        p = card_types.Proposal(
            subject=f"주어 {i}",
            note=note,
            register="stalled",
            bottleneck="병목 문장이 열 자 이상이다 " + "가나다라 " * long,
            advice="조언 문장이 열 자 이상이다 " + "마바사 " * long,
            evidence=[card_types.Evidence(note=note, quote="근거 인용문 열자 이상", line=1)],
        )
        return p.model_copy(update={"pairs": pairs}) if pairs else p

    def rev(i):
        return card_types.ProposedVerdict(
            session_id=f"sess-agent-{i}", note=f"/vault/wiki/wiki-07{i:02d}.md", kind="used", at=f"t-{i}"
        )

    def rep(i, **k):
        return card_types.Repair(
            subject=f"name-{i}",
            variants=[f"name {i}", f"name-{i}", f"Name{i}"],
            rows=3000 + i,
            notes=20 + i,
            **k,
        )

    def page(card, lane, ts=page_ts):
        left = card_view.page_rows(
            lane, [(r.idx, r.detail) for r in card.rows if r.lane == lane and not r.shown]
        )
        p = card_view.fit_page(lane, left, lang="ko")
        return {
            "blocks": p.blocks,
            "shown": len(p.shown),
            "left": len(p.left),
            "rows": [
                {"id": 500 + i, "observed_at": "2026-09-21T00:00:00+00:00", "attributes": r.fields(ts)}
                for i, r in enumerate(p.rows)
            ],
        }

    pair = card_types.ValuePair(
        subject="s",
        predicate="state",
        value="새 값",
        prior=card_types.SealedValue(
            value="옛 값", note="/vault/wiki/wiki-0001.md", superseded_at="2026-10-28T01:00:00Z"
        ),
    )
    big = card_view.build_card(
        [prop(i, long=90) for i in range(9)],
        repairs=[
            rep(0, change_rows=1100, change_notes=7),
            *[rep(i, change_rows=1000 + i, change_notes=5 + i) for i in range(1, 16)],
        ],
        repairs_total_groups=16,
        reviews=[rev(i) for i in range(24)],
        caps=card_view.RowCaps(repairs=1, advice=1, reviews=1),
        lang="ko",
    )
    carousel = card_view.build_card(
        [prop(1, pairs=[pair]), prop(2, pairs=[pair]), prop(3)],
        lang="ko",
        caps=card_view.RowCaps(repairs=1, advice=1, reviews=1),
    )
    concept = card_view.build_card([], repairs=[rep(0, kind="concept")], repairs_total_groups=1, lang="ko")
    extra = {
        "big": {"blocks": big.blocks, "rows": _entries(big.rows)},
        "page_advice": page(big, "advice"),
        "page_review": page(big, "review"),
        "page_repair": page(big, "repair"),
        "carousel": {"blocks": carousel.blocks, "rows": _entries(carousel.rows)},
        "page_carousel": page(carousel, "advice"),
        "concept": {"blocks": concept.blocks, "rows": _entries(concept.rows)},
        "page_ts": page_ts,
    }
    print(
        json.dumps(
            {
                "extra": extra,
                "card_ts": CARD_TS,
                "plain": {"blocks": plain.blocks, "rows": _entries(plain.rows)},
                "more": {"blocks": more.blocks, "rows": _entries(more.rows)},
            }
        )
    )


class _Llm:
    def __init__(self, spec):
        self.kind, _, self.text = spec.partition(":")

    async def acomplete(self, messages, **kwargs):
        out = os.environ.get("PRESS_PARITY_PROMPT_OUT")
        if out:
            Path(out).write_text(messages[0]["content"], encoding="utf-8")
        if self.kind == "error":
            raise RuntimeError(self.text)
        return types.SimpleNamespace(text=self.text)


class _Ctx:
    def __init__(self, llm):
        self.handlers = []
        self.factories = []
        self.llm = llm

    def register_slack_action_handler(self, action_id, callback):
        self.handlers.append(callback)

    def register_platform_handler(self, platform, factory):
        self.factories.append(factory)


class _App:
    def __init__(self):
        self.views = {}

    def view(self, callback_id):
        def wire(fn):
            self.views[callback_id] = fn
            return fn

        return wire


def raw_body(event_type, p):
    if event_type == "block_action":
        action = {"action_id": p["action_id"]}
        if "value" in p:
            action["value"] = p["value"]
        body = {
            "type": "block_actions",
            "actions": [action],
            "user": {"id": p["user_id"]},
            "channel": {"id": p["channel_id"]},
            "message": {"ts": p["message_ts"], "blocks": p.get("message_blocks", [])},
        }
        if "trigger_id" in p:
            body["trigger_id"] = p["trigger_id"]
        return body
    return {
        "type": "view_submission",
        "user": {"id": p["user_id"]},
        "view": {
            "callback_id": p["callback_id"],
            "private_metadata": p["private_metadata"],
            "state": {
                "values": {
                    block: {
                        action: {"type": "plain_text_input", "value": value}
                        for action, value in inner.items()
                    }
                    for block, inner in p["values"].items()
                }
            },
        },
    }


async def press(path):
    doc = json.loads(Path(path).read_text(encoding="utf-8"))
    spec = importlib.util.spec_from_file_location(
        "boring_card_plugin", REPO / "agents/hermes/plugins/boring-card/__init__.py"
    )
    plugin = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(plugin)
    model = os.environ.get("PRESS_PARITY_MODEL")
    ctx = _Ctx(_Llm(model) if model else None)
    plugin.register(ctx)
    body = raw_body(doc["event_type"], doc["payload"])

    async def ack():
        return None

    if doc["event_type"] == "block_action":
        await ctx.handlers[0](ack, body, {})
    else:
        app = _App()
        ctx.factories[0](app, None)
        await app.views["card:comment"](ack, body)


if __name__ == "__main__":
    if sys.argv[1] == "dump":
        dump()
    else:
        asyncio.run(press(sys.argv[2]))
