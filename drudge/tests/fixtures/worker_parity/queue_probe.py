"""Runs the Python side of one worker_parity.rs probe: argv = repo root, HOME, what, args...

Prints one JSON line on stdout (what the Python helper returned); its stderr is the helper's own.
"""

import json
import sys

root, home, what, *args = sys.argv[1:]
sys.path.insert(0, f"{root}/agents/shared")
sys.path.insert(0, f"{root}/src")
import distill_queue  # noqa: E402
import markers  # noqa: E402
import repo_table  # noqa: E402

markers.set_mark_dir(f"{home}/.cache/boring-distill")

if what == "drain":
    limit = None if args[0] == "-" else int(args[0])
    items = distill_queue.drain(limit)
    print(json.dumps([[i.session_id, i.enqueued_at, i.text, i.since, i.until] for i in items]))
elif what == "nearest":
    print(json.dumps([list(r) if (r := repo_table.read_nearest(cwd)) else None for cwd in args]))
else:
    sys.exit(f"unknown probe {what}")
