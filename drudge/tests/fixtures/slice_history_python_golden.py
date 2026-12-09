"""Regenerates slice_history_python.json: the old Python door's answers (C-PORT-S1).

Run from the repo root:  uv run --locked --extra memory python drudge/tests/fixtures/slice_history_python_golden.py

The fixture rows are fed to the Python module's own `parse_args` and `payload_of`
(src/ohmyboring/registers/slice_history.py) in the order its SQL returns them. The SQL's two
filters (predicate = run + subject prefix + the note exists and is not an excluded origin) are
applied here by hand, because the Python version needs a database for them; the Rust test seeds
the rows the filters must drop (a hidden origin, a claim without a note, another predicate,
another prefix) and so checks the filter itself against this golden.
"""

import json
import sys
from datetime import UTC, datetime
from pathlib import Path
from unittest.mock import MagicMock

# The door image installs psycopg; the locked dev env does not. `parse_args` and `payload_of` never
# touch it (only `answer`/`all_runs` do, and this script does not call them), so a stub is enough.
for _name in (
    "psycopg",
    "psycopg.rows",
    "psycopg.sql",
    "psycopg.types",
    "psycopg.types.json",
    "psycopg_pool",
):
    sys.modules.setdefault(_name, MagicMock())

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "src"))

from ohmyboring.registers import slice_history as sh  # noqa: E402
from ohmyboring.result import Err, Ok  # noqa: E402

T0 = 1_700_000_000_000_000  # epoch microseconds

# subject, predicate, value, valid_from_us, superseded, source_path, document origin (None = no note)
ROWS = [
    ("slice/c-1", "run", "end=1/4 ledger=2", T0, True, "/vault/wiki/s-a.md", "personal"),
    ("slice/c-1", "run", "end=unmeasured ledger=3", T0 + 1_500_000, False, "/vault/wiki/s-b.md", "personal"),
    ("slice/c-1", "run", "end=4/4 closed", T0 + 9_000_123, False, "/vault/wiki/s-c.md", "personal"),
    ("slice/c-1", "status", "end=9/9", T0, False, "/vault/wiki/s-a.md", "personal"),
    ("slice/lonely", "run", "end=garbage", T0 + 5_000_000, False, "/vault/wiki/s-d.md", "personal"),
    ("slice/hidden", "run", "end=1/2", T0, False, "/vault/wiki/s-e.md", "company"),
    ("slice/hidden", "run", "end=2/2 closed", T0 + 1_000_000, False, "/vault/wiki/s-e.md", "company"),
    ("slice/tie", "run", "end=0/3 ledger=7", T0, False, "/vault/wiki/s-z.md", "personal"),
    # one microsecond later but an earlier path: valid_from must order before source_path (the
    # claim key (subject, predicate, valid_from) rules out an exact tie).
    ("slice/tie", "run", "end=1/3 ledger=8", T0 + 1, False, "/vault/wiki/s-y.md", "personal"),
    ("slice/nodoc", "run", "end=1/1", T0, False, "/vault/wiki/gone.md", None),
    ("notslice/x", "run", "end=1/1", T0, False, "/vault/wiki/s-f.md", "personal"),
]
EXCLUDE = ["company"]
CASES = [
    {"key": "slice/c-1", "ledger_from": 1, "ledger_to": 5},
    {"key": "slice/c-1"},
    {"key": "  slice/tie  ", "ledger_from": 7, "ledger_to": 9},
    {"key": "slice/zzz", "ledger_from": 2, "ledger_to": 3},
    {"key": "slice/hidden"},
    {"key": "slice/lonely", "ledger_from": 4, "ledger_to": 4},
    {"key": "slice/nodoc"},
    {},
    {"key": "slice/c-1", "ledger_from": 3},
    {"key": "slice/c-1", "ledger_from": 5, "ledger_to": 2},
    {"key": "slice/c-1", "ledger_from": 1, "ledger_to": 10_001},
]


def when(us: int) -> datetime:
    return datetime.fromtimestamp(us // 1_000_000, UTC).replace(microsecond=us % 1_000_000)


def visible(rows: list[tuple]) -> list[tuple]:
    kept = [
        r
        for r in rows
        if r[1] == sh.RUN_PREDICATE
        and r[0].startswith(sh.KEY_PREFIX)
        and r[6] is not None
        and r[6] not in EXCLUDE
    ]
    return sorted(kept, key=lambda r: (r[0], r[3], r[5]))


def answer(args: dict, rows: list[tuple]) -> dict:
    match sh.parse_args(args):
        case Err(rejected):
            return {"args": args, "reject": rejected.message}
        case Ok(parsed):
            runs = [sh.run_of((r[0], r[2], when(r[3]), r[4], r[5])) for r in visible(rows)]
            payload = sh.payload_of(parsed, runs)
            # the bytes the door puts in content[0].text (agents/door/door.py `_mcp_result`)
            text = json.dumps(payload, ensure_ascii=False, separators=(",", ":"))
            return {"args": args, "expect": payload, "text": text}


golden = {
    "rows": [
        {
            "subject": r[0],
            "predicate": r[1],
            "value": r[2],
            "valid_from_us": r[3],
            "superseded": r[4],
            "source_path": r[5],
            "origin": r[6],
        }
        for r in ROWS
    ],
    "exclude_origins": EXCLUDE,
    "cases": [answer(c, ROWS) for c in CASES],
    "empty_store_cases": [answer(c, []) for c in CASES[:2]],
}
out = Path(__file__).with_name("slice_history_python.json")
out.write_text(json.dumps(golden, ensure_ascii=False, indent=1, sort_keys=True) + "\n")
print(f"wrote {out} ({len(golden['cases'])} cases, {len(golden['empty_store_cases'])} empty-store cases)")
