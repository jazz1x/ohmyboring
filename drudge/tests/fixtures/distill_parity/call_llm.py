"""Runs the real `adapters/llm.py` call_llm over a list of prompts and prints what it gave back.

argv[1] is a JSON list of prompts. Output is one JSON line: each answer, the run's usage, or the
name of the exception that escaped (Python's way of saying a reply had a shape it cannot read).
"""

import json
import sys

from ohmyboring.adapters import llm

prompts = json.load(open(sys.argv[1], encoding="utf-8"))
answers = []
crash = None
try:
    for prompt in prompts:
        answers.append(llm.call_llm(prompt))
except Exception as e:  # noqa: BLE001 - the scene compares the name
    crash = type(e).__name__
print(json.dumps({"answers": answers, "usage": llm.run_usage_fields(), "crash": crash}))
