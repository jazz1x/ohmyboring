"""python3 -m agents.door.entity_propose <propose|apply|revert> — 고립 노트 개념 제안 진입점 (C-ENTITY2).

propose: 고립 노트마다 후보 10개를 뽑고 모델이 0~4개를 고른 줄을 JSONL 에 덧붙인다(DB 읽기만).
         이미 줄이 있는 source_path 는 건너뛴다. --limit/--seed 로 표본을 만든다.
apply:   제안 줄의 picks 를 노트 frontmatter `concepts:` 에 더하고 출처 칸(concepts_proposed)을 남긴다.
revert:  출처 칸이 적은 것만 되돌린다. DB 의 /vault/ 경로는 --vault-root 아래로 옮겨 읽는다.
compact_once 와 같은 자리의 배치 진입점이다 — 문 이미지 안이든 호스트든 --dsn 으로 부른다.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
from pathlib import Path

import psycopg

from ohmyboring.entities import propose
from ohmyboring.result import Err, Ok

DEFAULT_OUT = Path("~/Documents/ohmyboring/entity-proposals.jsonl").expanduser()


def _vault_file(source_path: str, root: Path) -> Path:
    return root / source_path.removeprefix("/vault/")


def _proposals(path: Path) -> list[dict]:
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


def _propose(args: argparse.Namespace) -> int:
    if not args.dsn:
        print("[entity] DOOR_PG_DSN 이 비어 있다 — --dsn 을 준다.", file=sys.stderr)
        return 2
    out = Path(args.out).expanduser()
    with psycopg.connect(args.dsn, autocommit=True) as conn, conn.cursor() as cur:
        n = propose.build_concept_tables(cur)
        isolated = propose.isolated_paths(cur)
        todo = propose.select_paths(isolated, propose.already_done(out), args.limit, args.seed)
        print(
            json.dumps({"established_concepts": n, "isolated": len(isolated), "todo": len(todo)}),
            file=sys.stderr,
            flush=True,
        )
        deps = propose.Deps(
            rank=lambda p: propose.rank_candidates(cur, p),
            excerpt=lambda p: propose.note_excerpt(cur, p),
            ask=lambda prompt: propose.ask_model(prompt, args.model, args.base_url),
            model=args.model,
        )
        started = time.monotonic()
        count = 0

        def progress(_line: dict) -> None:
            nonlocal count
            count += 1
            if count % 50 == 0:
                print(
                    f"[entity] {count}/{len(todo)} {time.monotonic() - started:.0f}s",
                    file=sys.stderr,
                    flush=True,
                )

        stats = propose.run_proposals(todo, deps, out, progress)
    stats["seconds"] = round(time.monotonic() - started, 1)
    stats["isolated_total"] = len(isolated)
    print(json.dumps(stats))
    return 0


def _apply_or_revert(args: argparse.Namespace) -> int:
    root = Path(args.vault_root).expanduser()
    changed = failed = 0
    for line in _proposals(Path(args.proposals).expanduser()):
        if line.get("error") or not line.get("picks"):
            continue
        file = _vault_file(line["source_path"], root)
        result = (
            propose.apply_file(file, line["picks"]) if args.command == "apply" else propose.revert_file(file)
        )
        match result:
            case Ok(did):
                changed += int(did)
            case Err(failure):
                failed += 1
                print(f"[entity] {file}: {failure.kind} {failure.detail}", file=sys.stderr)
    print(json.dumps({"command": args.command, "changed": changed, "failed": failed}))
    return 1 if failed else 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="agents.door.entity_propose")
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("propose", help="고립 노트에 개념 제안(DB 읽기, JSONL 쓰기)")
    p.add_argument("--dsn", default=os.environ.get("DOOR_PG_DSN", ""))
    p.add_argument("--out", default=str(DEFAULT_OUT))
    p.add_argument("--limit", type=int, default=None)
    p.add_argument("--seed", type=int, default=None, help="있으면 이 씨앗으로 섞은 순서로 limit 만큼")
    p.add_argument("--model", default=propose.DEFAULT_MODEL)
    p.add_argument("--base-url", default=propose.DEFAULT_BASE_URL)
    for name, helptext in (("apply", "제안을 노트 frontmatter 에 반영"), ("revert", "반영을 되돌림")):
        q = sub.add_parser(name, help=helptext)
        q.add_argument("proposals")
        q.add_argument(
            "--vault-root", required=True, help="/vault/ 에 해당하는 폴더 (실제 볼트가 아닌 사본을 권한다)"
        )
    args = parser.parse_args(argv)
    return _propose(args) if args.command == "propose" else _apply_or_revert(args)


if __name__ == "__main__":
    sys.exit(main())
