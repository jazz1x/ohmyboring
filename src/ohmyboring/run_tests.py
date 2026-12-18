"""Run every ``test_*`` function of a test file's ``__main__`` — no hand-kept list.

A name list typed under ``if __name__ == "__main__":`` stays green when a new test is added
and forgotten there. ``run_all(globals())`` finds the tests itself and refuses to pass when:

- it finds none (a rename or a broken import must not read as green);
- the file defines a ``test_*`` that was not found (defined after the call, or a second
  definition with the same name that silently replaced the first);
- a test takes an argument other than ``tmp_path``, or is ``async`` (it would not really run).

Call it as the last statement of the file, after every ``def test_*``.
"""

from __future__ import annotations

import ast
import inspect
import sys
import tempfile
from pathlib import Path


def _signature_problems(tests: list) -> list[str]:
    problems = []
    for k, v in tests:
        if inspect.iscoroutinefunction(v):
            problems.append(f"{k} is async and would not run")
        extra = [p for p in inspect.signature(v).parameters if p != "tmp_path"]
        if extra:
            problems.append(f"{k} takes {extra}; only tmp_path is supplied")
    return problems


def run_all(namespace: dict, label: str = "") -> int:
    path = namespace["__file__"]
    names = [
        n.name
        for n in ast.parse(Path(path).read_text(encoding="utf-8")).body
        if isinstance(n, ast.FunctionDef | ast.AsyncFunctionDef) and n.name.startswith("test_")
    ]
    problems = []
    dupes = sorted({x for x in names if names.count(x) > 1})
    if dupes:
        problems.append(f"defined more than once (the later one hides the earlier): {dupes}")
    tests = [
        (k, v)
        for k, v in namespace.items()
        if k.startswith("test_") and inspect.isfunction(v) and v.__module__ == namespace["__name__"]
    ]
    missing = sorted(set(names) - {k for k, _ in tests})
    if missing:
        problems.append(f"defined but not found (after the run_all call?): {missing}")
    problems += _signature_problems(tests)
    if not tests:
        problems.append("found no test_* function")
    if problems:
        for p in problems:
            print(f"FAIL - {Path(path).name}: {p}", file=sys.stderr)
        raise SystemExit(1)
    for _name, fn in tests:
        if "tmp_path" in inspect.signature(fn).parameters:
            with tempfile.TemporaryDirectory() as d:
                fn(tmp_path=Path(d))
        else:
            fn()
    print(f"ok - {label or Path(path).name}: {len(tests)} tests ran")
    return len(tests)
