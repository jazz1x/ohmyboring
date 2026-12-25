"""Runs the Python worker once: argv = repo root, HOME, then the env as KEY=VALUE.

Every line of the script runs as written except what needs a network or a model. Without
PROBE_DRAIN the drain is switched off and only the offer scan is compared. With it, the model,
the day's budget and the sockets are replaced by what the scene says, in the words the Rust test
knobs use: PROBE_DRAIN = "sid=ok;sid=failed:why;sid=deferred:why", PROBE_BUDGET = "within" or a
reason, PROBE_REACHABLE = "yes" or a reason, PROBE_ARGV = extra argv ("--drain-only").
Events go to the spool file under HOME; stdout must stay empty.
"""

import importlib.util
import os
import sys

root, home, *pairs = sys.argv[1:]

for pair in pairs:
    key, _, value = pair.partition("=")
    os.environ[key] = value
sys.path.insert(0, f"{root}/agents/shared")
sys.path.insert(0, f"{root}/src")
spec = importlib.util.spec_from_file_location("ingest_worker", f"{root}/agents/hermes/ingest-worker.py")
worker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(worker)

script = os.environ.get("PROBE_DRAIN")
if script is None:
    worker._drain_queue = lambda: None
else:
    rules = dict(rule.split("=", 1) for rule in script.split(";") if "=" in rule)

    def attempt(item):
        said = rules.get(item.session_id, "ok")
        kind, _, why = said.partition(":")
        if kind == "failed":
            return worker.Drain("failed", why)
        if kind == "deferred":
            return worker.Drain("deferred", why)
        return worker.Drain("ok")

    budget = os.environ.get("PROBE_BUDGET", "within")
    reachable = os.environ.get("PROBE_REACHABLE", "yes")
    worker._attempt = attempt
    worker._budget_state = lambda unlogged=(): None
    worker._budget_defer_reason = lambda state: None if budget == "within" else budget
    if reachable != "real":  # "real": the script's own _reachable, against the sockets it is given
        worker._reachable = lambda: worker.Ok(None) if reachable == "yes" else worker.Err(reachable)

worker.main(os.environ.get("PROBE_ARGV", "").split())
