#!/usr/bin/env python3
"""Show what `drudge curate` would have attached to each new note.

Reads the `entity-curator` rows of the engine's `/events` route. Read-only. Prints and exits.
"""

import argparse
import sys
from pathlib import Path, PurePosixPath

sys.path.insert(0, str(Path(__file__).resolve().parent))

import engine_read  # noqa: E402

COMPONENT = "entity-curator"


def rows(base_url, since_hours):
    found = []
    for name in ("proposed", "failed", "skipped"):
        found += [
            r for r in engine_read.events_all(base_url, name, since_hours) if r.get("component") == COMPONENT
        ]
    return sorted(found, key=lambda r: r["id"])


def readable(row):
    a = row.get("attributes")
    if not isinstance(a, dict) or not isinstance(a.get("source_path"), str):
        return False
    if row.get("event") == "proposed":
        would, same = a.get("would_attach"), a.get("same")
        return (
            isinstance(would, list)
            and all(isinstance(s, str) for s in would)
            and isinstance(same, list)
            and all(isinstance(p, dict) and "new" in p and "existing" in p for p in same)
        )
    if row.get("event") == "failed":
        return isinstance(a.get("error"), str)
    return row.get("event") == "skipped"


def line(row):
    a = row["attributes"]
    name = PurePosixPath(a["source_path"]).stem
    if row["event"] == "failed":
        return f"{name}  실패: {' '.join(a['error'].split())}"
    if row["event"] == "skipped":
        return f"{name}  건너뜀: 엔진이 모르는 노트"
    attach = ", ".join(a["would_attach"]) or "없음"
    same = ", ".join(f"{p['new']}={p['existing']}" for p in a["same"]) or "없음"
    return f"{name}  붙였을 엔티티: {attach}  같은 뜻: {same}"


def render(found):
    if not found:
        return "아직 기록 없음"
    good = [r for r in found if readable(r)]
    latest = {r["attributes"]["source_path"]: r for r in good}
    proposed = [r["attributes"] for r in latest.values() if r["event"] == "proposed"]
    attached = [a for a in proposed if a["would_attach"]]
    failed = sum(1 for r in latest.values() if r["event"] == "failed")
    skipped = sum(1 for r in latest.values() if r["event"] == "skipped")
    lines = [
        f"본 노트 {len(proposed)}장 중 붙였을 노트 {len(attached)}장"
        f"(붙임 {sum(len(a['would_attach']) for a in attached)}개), "
        f"같은 뜻 짝 {sum(len(a['same']) for a in proposed)}개, 실패 {failed}, 건너뜀 {skipped}"
    ]
    if len(good) != len(found):
        lines.append(f"읽지 못한 줄 {len(found) - len(good)}개")
    lines.append("")
    lines += [line(r) for r in latest.values()]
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
    print(render(found))
    return 0


if __name__ == "__main__":
    sys.exit(main())
