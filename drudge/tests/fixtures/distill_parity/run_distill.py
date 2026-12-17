"""Runs the real worker's one try at a queued session (`ingest-worker._attempt`) and its budget gate.

A case is {"op": "attempt", "item": {QueueItem fields}} -> {"status", "reason"}, or {"op": "gate"} ->
{"reason"}: the reason `_drain_queue` would defer the whole tick for, or null. The model, the door and
the event sink are the fakes the environment names. A worker that cannot even be imported (its
modules read the environment at import) answers {"import_error": <exception name>}.

`run_distill.py <case.json>` runs one case in this process. `run_distill.py --serve` takes one request
per stdin line, {"env": {...}, "cwd": "...", "case": {...}}, and answers one JSON line each: the
environment is replaced and every module of this repository is imported afresh for each request, so
a request sees what a new process would (the third-party libraries, which keep no state about the
environment, are loaded once — that is what makes this faster than a process per scene).
"""

import contextlib
import importlib.util
import io
import json
import os
import sys
import traceback
from pathlib import Path

ROOT = Path(__file__).resolve().parents[4]
THIRD_PARTY = ("site-packages", ".venv", "lib/python", "/usr/lib", "/Library/")


def load_worker():
    spec = importlib.util.spec_from_file_location("ingest_worker", ROOT / "agents/hermes/ingest-worker.py")
    worker = importlib.util.module_from_spec(spec)
    sys.modules["ingest_worker"] = worker
    spec.loader.exec_module(worker)
    return worker


def run_case(case):
    try:
        worker = load_worker()
    except Exception as e:  # noqa: BLE001 - the scene compares the name
        return {"import_error": type(e).__name__}
    if case["op"] == "attempt":
        item = worker.distill_queue.QueueItem(**case["item"])
        drain = worker._attempt(item)
        return {"status": drain.status, "reason": drain.reason}
    try:
        return {"reason": worker._budget_defer_reason(worker._budget_state())}
    except Exception as e:  # noqa: BLE001 - the scene compares the name
        return {"crash": type(e).__name__}


def forget_repository_modules():
    """Drop every module that lives in this repository, so the next import reads the environment anew."""
    for name, module in list(sys.modules.items()):
        path = getattr(module, "__file__", None)
        if path and str(path).startswith(str(ROOT)) and not any(t in str(path) for t in THIRD_PARTY):
            del sys.modules[name]
    sys.modules.pop("ingest_worker", None)


def serve():
    for line in sys.stdin:
        request = json.loads(line)
        os.environ.clear()
        os.environ.update(request["env"])
        os.chdir(request["cwd"])
        forget_repository_modules()
        out = io.StringIO()
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                result = run_case(request["case"])
        except BaseException:  # noqa: BLE001 - reported to the test, which fails on it
            result = {"server_error": traceback.format_exc()}
        sys.stdout.write(json.dumps(result, ensure_ascii=False) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    if sys.argv[1:] == ["--serve"]:
        serve()
    else:
        print(json.dumps(run_case(json.load(open(sys.argv[1], encoding="utf-8"))), ensure_ascii=False))
