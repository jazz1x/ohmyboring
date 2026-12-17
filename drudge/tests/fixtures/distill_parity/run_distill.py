"""Runs the real worker's one try at a queued session (`ingest-worker._attempt`) and its budget gate.

argv[1] is one JSON case: {"op": "attempt", "item": {QueueItem fields}} prints {"status", "reason"},
{"op": "gate"} prints {"reason"} — the reason `_drain_queue` would defer the whole tick for, or null.
The model, the door and the event sink are the fakes the environment names.
"""

import importlib.util
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[4]

spec = importlib.util.spec_from_file_location("ingest_worker", ROOT / "agents/hermes/ingest-worker.py")
worker = importlib.util.module_from_spec(spec)
sys.modules["ingest_worker"] = worker
spec.loader.exec_module(worker)

case = json.load(open(sys.argv[1], encoding="utf-8"))
if case["op"] == "attempt":
    item = worker.distill_queue.QueueItem(**case["item"])
    drain = worker._attempt(item)
    print(json.dumps({"status": drain.status, "reason": drain.reason}, ensure_ascii=False))
else:
    try:
        reason = worker._budget_defer_reason(worker._budget_state())
        print(json.dumps({"reason": reason}, ensure_ascii=False))
    except Exception as e:  # noqa: BLE001 - the scene compares the name
        print(json.dumps({"crash": type(e).__name__}))
