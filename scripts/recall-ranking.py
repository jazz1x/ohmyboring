#!/usr/bin/env python3
"""Show what the current ranking and the candidate ranking picked for each past prompt.

Reads the `recall-ranking` rows of the engine's `/events` route. Read-only. Prints and exits.
"""

import argparse
import os
import statistics
import sys
from pathlib import Path, PurePosixPath

sys.path.insert(0, str(Path(__file__).resolve().parent))

import engine_read  # noqa: E402

COMPONENT = "recall-ranking"


def rows(base_url, since_hours):
    found = []
    for name in ("compared", "failed", "skipped"):
        found += [
            r for r in engine_read.events_all(base_url, name, since_hours) if r.get("component") == COMPONENT
        ]
    return sorted(found, key=lambda r: r["id"])


def readable(row):
    a = row.get("attributes")
    if not isinstance(a, dict) or "observed_at" not in row:
        return False
    if not all(isinstance(a.get(k), str) for k in ("mode", "served", "repo", "query")):
        return False
    if row.get("event") == "compared":
        lists = all(
            isinstance(a.get(k), list) and all(isinstance(p, str) for p in a[k]) for k in ("now", "candidate")
        )
        return lists and isinstance(a.get("candidate_ms"), int | float)
    if row.get("event") == "failed":
        return isinstance(a.get("error"), str)
    return row.get("event") == "skipped"


def render(found, handed):
    if not found:
        return "아직 기록 없음"
    good = [r for r in found if readable(r)]
    compared = [r["attributes"] for r in good if r["event"] == "compared"]
    different = sum(1 for a in compared if a["now"][:handed] != a["candidate"][:handed])
    median = f"{statistics.median(a['candidate_ms'] for a in compared):.0f}ms" if compared else "못 잼"
    failed = sum(1 for r in good if r["event"] == "failed")
    skipped = sum(1 for r in good if r["event"] == "skipped")
    lines = [
        f"{len(compared)}개 중 목록이 다른 것 {different}개, 후보 시간 중앙값 {median}",
        f"실패 {failed}건, 건너뜀 {skipped}건, 읽지 못한 줄 {len(found) - len(good)}개",
    ]
    for row in good:
        a = row["attributes"]
        lines.append("")
        lines.append(
            f"{row['observed_at']}  mode={a['mode']} served={a['served']} repo={a['repo']}  {' '.join(a['query'].split())}"
        )
        if row["event"] == "failed":
            lines.append(f"  실패: {a['error']}")
            continue
        if row["event"] == "skipped":
            lines.append("  건너뜀: 앞 후보 계산이 도는 중")
            continue
        now = [PurePosixPath(p).name for p in a["now"][:handed]]
        candidate = [PurePosixPath(p).name for p in a["candidate"][:handed]]
        width = max([len("지금 고른 것"), *map(len, now)])
        lines.append(f"  {'지금 고른 것'.ljust(width)}  새 방식")
        for i in range(max(len(now), len(candidate))):
            left = now[i] if i < len(now) else ""
            right = candidate[i] if i < len(candidate) else ""
            lines.append(f"  {left.ljust(width)}  {right}")
    return "\n".join(lines)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--url", default=engine_read.DEFAULT_URL, help="engine address (env BORING_URL)")
    ap.add_argument("--since-hours", type=int, help="only rows this recent")
    args = ap.parse_args(argv)
    try:
        found = rows(args.url, args.since_hours)
    except engine_read.EngineError as exc:
        print(exc, file=sys.stderr)
        return 1
    print(render(found, int(os.environ.get("RECALL_MAX_RESULTS") or "3")))
    return 0


if __name__ == "__main__":
    sys.exit(main())
