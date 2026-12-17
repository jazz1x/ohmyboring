"""Runs the Python worker's offer scan once: argv = repo root, HOME, then the env as KEY=VALUE.

The drain is switched off (it is compared on its own); everything the scan does is the script's
own code. Events go to the spool file under HOME; stdout must stay empty.
"""

import importlib.util
import sys

root, home, *pairs = sys.argv[1:]
import os  # noqa: E402

for pair in pairs:
    key, _, value = pair.partition("=")
    os.environ[key] = value
sys.path.insert(0, f"{root}/agents/shared")
sys.path.insert(0, f"{root}/src")
spec = importlib.util.spec_from_file_location("ingest_worker", f"{root}/agents/hermes/ingest-worker.py")
worker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(worker)
worker._drain_queue = lambda: None
worker.main([])
