"""The door's own duplicate gate, over a vault kept in a JSON file.

`worker_real` runs the worker against a fake door; a door that always says "remembered" cannot
tell a note that is kept from one that is thrown away as a duplicate of the session's first part.
This is the real rule: `ohmyboring.remember.dedup.check_duplicate` and `dedup_gate`, with the
session window refusal of `serve/mcp.rs::parse_session_window`.

usage: door_gate.py <repo root> <vault.json>   (the `remember` arguments as JSON on stdin)
prints: the JSON-RPC reply the door would send.
"""

import json
import sys

root, vault_path = sys.argv[1], sys.argv[2]
sys.path.insert(0, root + "/src")

from ohmyboring.remember.dedup import (  # noqa: E402
    ExistingNote,
    VaultView,
    check_duplicate,
    dedup_gate,
)
from ohmyboring.remember.parse import parse_remember_note  # noqa: E402
from ohmyboring.result import Ok  # noqa: E402

try:
    with open(vault_path, encoding="utf-8") as f:
        kept = json.load(f)
except FileNotFoundError:
    kept = []


def existing(d):
    return ExistingNote(
        d["path"],
        title=d["title"],
        tags=tuple(d["tags"]),
        tools=tuple(d["tools"]),
        concepts=tuple(d["concepts"]),
        claims=tuple(tuple(c) for c in d["claims"]),
        sources=tuple(d["sources"]),
        omb_session_id=d["omb_session_id"],
        body=d["body"],
        omb_session_since=d["omb_session_since"],
    )


def reply(text=None, error=None):
    if error:
        return {"jsonrpc": "2.0", "id": 1, "error": error}
    return {"jsonrpc": "2.0", "id": 1, "result": {"content": [{"type": "text", "text": text}]}}


args = json.loads(sys.stdin.read())["params"]["arguments"]
since, until = args.get("omb_session_since"), args.get("omb_session_until")
log = {"since": since, "until": until, "title": args.get("title")}
if since and until and int(until) < int(since):
    log["outcome"] = "refused"
    out = reply(
        error={
            "code": -32602,
            "data": {"outcome": "refused"},
            "message": f"omb_session_until {until} is before omb_session_since {since}",
        }
    )
else:
    parsed = parse_remember_note(args)
    assert isinstance(parsed, Ok), parsed
    note = parsed.value
    view = VaultView(
        list_notes=lambda: [],
        read_note=lambda *x: None,
        split_frontmatter=lambda t: None,
        vault_dir="",
        parsed_entries=tuple((d["path"], existing(d)) for d in kept),
    )
    found = check_duplicate(note=note, vault=view, nearest_document=None)
    outcome, hit = dedup_gate(False, note, found.value)
    log["outcome"] = outcome
    log["branch"] = hit.branch if hit else None
    if outcome == "skipped":
        out = reply(f"skipped — duplicate of {hit.source_path}")
    else:
        fm = note.front
        kept.append(
            {
                "path": f"/vault/wiki/wiki-{100 + len(kept)}.md",
                "title": fm.title,
                "tags": list(fm.tags),
                "tools": list(fm.tools),
                "concepts": list(fm.concepts),
                "claims": [[c.subject, c.predicate, c.value] for c in fm.claims],
                "sources": list(fm.sources),
                "omb_session_id": fm.omb_session_id,
                "body": note.body,
                "omb_session_since": fm.omb_session_since,
            }
        )
        out = reply("remembered")
with open(vault_path, "w", encoding="utf-8") as f:
    json.dump(kept, f, ensure_ascii=False)
print(json.dumps({"reply": out, "log": log}, ensure_ascii=False))
