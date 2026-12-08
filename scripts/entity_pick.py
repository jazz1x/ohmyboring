#!/usr/bin/env python3
"""C-ENTITY2-RS harness: for notes, ask drudge's MCP `entity` (propose) for candidates, let a local
model pick 0-4, write picks JSONL for `drudge entity-apply`.

Reads only: the drudge MCP endpoint and the note files. Writes only the files named by --out and
--judge-input. The model pick lives here (agent side); drudge ranks and applies.

  entity_pick.py --base-url http://HOST:PORT --vault-root DIR --sample 50 --seed 20261210 \
      --out picks.jsonl --judge-input judge.jsonl
  entity_pick.py --base-url ... --paths list.txt --out picks.jsonl

--judge-input writes a blind file (one row per note x candidate, seed-shuffled, no picked flag) and
`<file>.key.json` mapping row id -> picked.
"""

import argparse
import json
import os
import random
import re
import sys
import urllib.request
from pathlib import Path

sys.path.insert(0, os.path.join(os.path.dirname(os.path.realpath(__file__)), "..", "agents", "shared"))
from vault_note import split_frontmatter  # noqa: E402

MAX_PICKS = 4
EXCERPT_CHARS = 1500
DEFAULT_MODEL = "gemma4:12b"
DEFAULT_LLM = "http://localhost:11434/v1"
TIMEOUT_S = 120


def read_concepts(text):
    """Concept slugs from a note's frontmatter (block or flow list), or None without frontmatter."""
    split = split_frontmatter(text)
    if split is None:
        return None
    front = split[0].splitlines()
    for i, line in enumerate(front):
        if not line.startswith("concepts:"):
            continue
        rest = line[len("concepts:") :].strip()
        if rest.startswith("["):
            return [s.strip().strip("'\"") for s in rest.strip("[]").split(",") if s.strip()]
        out = []
        for nxt in front[i + 1 :]:
            if not nxt.lstrip().startswith("-"):
                break
            out.append(nxt.lstrip()[1:].strip().strip("'\""))
        return out
    return []


def body_of(text):
    split = split_frontmatter(text)
    return split[1] if split else text


def title_of(text):
    split = split_frontmatter(text)
    m = re.search(r"^title:\s*(.+)$", split[0] if split else "", re.M)
    return m.group(1).strip().strip("'\"") if m else ""


def isolated_notes(vault_root):
    """Wiki notes none of whose concepts appears on another note (a note with no concepts counts)."""
    notes = {
        p: read_concepts(p.read_text(encoding="utf-8")) for p in sorted((vault_root / "wiki").glob("*.md"))
    }
    uses = {}
    for concepts in notes.values():
        for c in set(concepts or []):
            uses[c] = uses.get(c, 0) + 1
    return [p for p, cs in notes.items() if cs is not None and all(uses[c] == 1 for c in cs)]


def sample(paths, n, seed):
    order = list(paths)
    random.Random(seed).shuffle(order)
    return order[:n]


def mcp_propose(base_url, source_path):
    """Candidates [{slug, score, ...}] from `entity` propose; raises on a protocol or tool error."""
    payload = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "entity", "arguments": {"source_path": source_path}},
    }
    req = urllib.request.Request(
        base_url.rstrip("/") + "/mcp",
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json", "Accept": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=TIMEOUT_S) as r:
        data = json.loads(r.read().decode())
    if "error" in data:
        raise RuntimeError(f"mcp error: {data['error']}")
    result = data["result"]
    if result.get("isError"):
        raise RuntimeError(f"entity tool error: {result}")
    return result["structuredContent"]["candidates"]


def build_prompt(title, excerpt, slugs):
    return (
        "Below is a note excerpt and candidate concept slugs (lowercase, separators removed). "
        "Pick ONLY the concepts this note is substantially about (a topic it actually discusses). "
        f"Pick 0 to {MAX_PICKS}; precision matters more than coverage. Use only slugs from the list, "
        'copied exactly. Answer with JSON only: {"picks": [...]}\n\nNOTE:\n'
        f"title: {title}\n\nbody (first {EXCERPT_CHARS} chars):\n{excerpt.strip()}"
        "\n\nCANDIDATES: " + ", ".join(slugs)
    )


def ask_model(llm_url, model, prompt):
    payload = {
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "reasoning_effort": "none",
        "temperature": 0,
    }
    req = urllib.request.Request(
        llm_url.rstrip("/") + "/chat/completions",
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=TIMEOUT_S) as r:
        return json.loads(r.read().decode())["choices"][0]["message"]["content"]


def parse_picks(reply, slugs):
    """Slugs from the model's JSON answer that are in the candidate list (deduped, max 4)."""
    m = re.search(r"\{.*\}", reply, re.S)
    if not m:
        raise ValueError(f"no JSON in reply: {reply[:120]!r}")
    raw = json.loads(m.group(0)).get("picks")
    if not isinstance(raw, list):
        raise ValueError("picks is not a list")
    kept = []
    for s in raw:
        if isinstance(s, str) and s in slugs and s not in kept:
            kept.append(s)
    return kept[:MAX_PICKS]


def pick_one(file, source_path, propose, ask):
    text = Path(file).read_text(encoding="utf-8")
    cands = propose(source_path)
    slugs = [c["slug"] for c in cands]
    line = {"source_path": source_path, "file": str(file), "candidates": slugs, "picked": []}
    if not slugs:
        return line
    # fixed per-note order so the prompt does not lean on the ranking
    order = list(slugs)
    random.Random(source_path).shuffle(order)
    prompt = build_prompt(title_of(text), body_of(text)[:EXCERPT_CHARS], order)
    line["picked"] = parse_picks(ask(prompt), set(slugs))
    return line


def judge_rows(lines, texts, seed):
    """Blind rows (one per note x candidate, shuffled) and the key id -> picked."""
    rows, key = [], {}
    for n, line in enumerate(lines):
        for slug in line["candidates"]:
            rid = f"r{len(rows):05d}"
            rows.append(
                {
                    "id": rid,
                    "source_path": line["source_path"],
                    "title": texts[n][0],
                    "excerpt": texts[n][1],
                    "concept": slug,
                }
            )
            key[rid] = slug in line["picked"]
    random.Random(seed).shuffle(rows)
    return rows, key


def main(argv=None, propose=None, ask=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--base-url", required=True, help="drudge serve base URL (MCP at /mcp)")
    ap.add_argument("--llm-url", default=DEFAULT_LLM)
    ap.add_argument("--model", default=DEFAULT_MODEL)
    ap.add_argument("--vault-root", help="folder holding wiki/ (for --sample, and to read note bodies)")
    ap.add_argument(
        "--source-prefix",
        default="/vault/",
        help="the store's source_path = this prefix + path relative to --vault-root",
    )
    ap.add_argument("--paths", help="file of source_paths, one per line (instead of --sample)")
    ap.add_argument("--sample", type=int)
    ap.add_argument("--seed", type=int, default=20261210)
    ap.add_argument("--out", required=True)
    ap.add_argument("--judge-input")
    args = ap.parse_args(argv)
    if bool(args.paths) == bool(args.sample):
        ap.error("pass exactly one of --paths or --sample")
    if not args.vault_root:
        ap.error("--vault-root is needed to read note bodies")
    root = Path(args.vault_root).expanduser()
    propose = propose or (lambda sp: mcp_propose(args.base_url, sp))
    ask = ask or (lambda prompt: ask_model(args.llm_url, args.model, prompt))

    def to_file(sp):
        return root / sp.removeprefix(args.source_prefix)

    if args.paths:
        todo = [(to_file(sp), sp) for sp in Path(args.paths).read_text().split()]
    else:
        iso = isolated_notes(root)
        print(f"[entity_pick] isolated notes: {len(iso)}", file=sys.stderr)
        todo = [
            (p, args.source_prefix + str(p.relative_to(root))) for p in sample(iso, args.sample, args.seed)
        ]

    lines, texts, failed = [], [], 0
    with open(args.out, "w", encoding="utf-8") as out:
        for file, sp in todo:
            try:
                line = pick_one(file, sp, propose, ask)
            except Exception as e:  # noqa: BLE001 - one bad note must not stop the run
                failed += 1
                print(f"[entity_pick] {sp}: {type(e).__name__}: {e}", file=sys.stderr)
                continue
            out.write(json.dumps(line, ensure_ascii=False) + "\n")
            text = Path(file).read_text(encoding="utf-8")
            lines.append(line)
            texts.append((title_of(text), body_of(text)[:EXCERPT_CHARS]))
    if args.judge_input:
        rows, key = judge_rows(lines, texts, args.seed)
        Path(args.judge_input).write_text("".join(json.dumps(r, ensure_ascii=False) + "\n" for r in rows))
        Path(args.judge_input + ".key.json").write_text(json.dumps(key))
    picked = sum(len(line["picked"]) for line in lines)
    print(
        json.dumps(
            {
                "notes": len(lines),
                "failed": failed,
                "picked_total": picked,
                "with_picks": sum(1 for line in lines if line["picked"]),
            }
        )
    )
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
