"""Regenerates named_recall_python.json (golden answers plus the vault's files): the old Python door's answers (C-PORT-S2).

Run from the repo root:  uv run --locked --extra memory python drudge/tests/fixtures/named_recall_python_golden.py

The door appends a numbered-note block to the engine's `recall` answer. Here the engine answer is
the constant "(no experience recalled)" (what the Rust engine says with no store), the vault is the
directory this script writes next to the golden, and each prompt goes through the real Python
`mcp_recall.augment` with the door's own `_note_block_for` wiring (vault.read_note +
vault_note.split_frontmatter + named.note_block(body_chars=None)). An OSError from the vault is
caught the way door._augment_mcp_recall catches it: the engine answer, unchanged.

The vault files are written here (not by hand) because several need exact bytes: CRLF, a bare CR,
a BOM, a lone surrogate-free but unusual whitespace.
"""

import json
import shutil
import sys
import tempfile
from pathlib import Path
from unittest.mock import MagicMock

for _name in (
    "psycopg",
    "psycopg.rows",
    "psycopg.sql",
    "psycopg.types",
    "psycopg.types.json",
    "psycopg_pool",
):
    sys.modules.setdefault(_name, MagicMock())

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "src"))
sys.path.insert(0, str(ROOT))

from agents.shared import vault_note  # noqa: E402
from ohmyboring.adapters import vault as vault_notes  # noqa: E402
from ohmyboring.entrypoints.http import mcp_recall  # noqa: E402
from ohmyboring.recall import named as recall_named  # noqa: E402

HERE = Path(__file__).parent
VAULT = Path(tempfile.mkdtemp(prefix="named_vault_"))
ENGINE_TEXT = "(no experience recalled)"

NOTES: dict[str, bytes] = {
    "wiki-1111": "---\ntitle: 첫 노트\ndate: 2026-01-02\n---\n본문 첫 줄\n\n둘째   줄\t끝\n".encode(),
    "wiki-2222": b"---\ntitle: 'quoted: title'\ndate: \"2026-02-03\"\n---\nbody\n",
    "wiki-3333": "그냥 본문, 머리말 없음.\n두 번째 줄\n".encode(),
    "wiki-4444": b"\xef\xbb\xbf---  \r\ntitle: crlf note\r\ndate: 2026-04-04\r\n---\t\r\nline one\r\nline two\r\n",
    "wiki-5555": b"---\nproject: p\n---\n",
    "wiki-00000007777": b"---\ntitle: eleven digit name\n---\nbody 7777\n",
    "wiki-12345": b"---\ntitle: five digits\n---\nfive\n",
    "wiki-6666": b"---\rtitle: bare cr\r---\rcr body\rsecond\r",
    "wiki-8888": b"---\ntitle: never closed\nno closing fence\n",
    "wiki-0042": "---\nTitle: wrong case\ntitle:\ndate:   \ntitle: later title\n---\nx y　z\x1fw\n".encode(),
    "wiki-0043": b"---\ntitle: \"unbalanced'\ntags: [a, b]\n  title: indented wins\n---\n  ",
}
# a directory where a note should be: the read raises OSError (IsADirectoryError)
DIR_NOTE = "wiki-9999.md"

PROMPTS = [
    "no ids here at all",
    "wiki-1111",
    "what is wiki-1111 about?",
    "wiki-3334 does not exist",
    "wiki-1111 and wiki-2222 and wiki-3333",
    "wiki-2222, wiki-1111, wiki-2222 again",
    "wiki-1111 vs wiki-00000001111 same number twice",
    "(wiki-2222), then 'wiki-3333'; x_wiki-1111y",
    "WIKI-1111 Wiki-1111 wiki-111 wiki-12 are all not ids",
    "wiki-111111 is six digits and absent, wiki-1111 is present",
    "wiki-1111111 seven",
    "wiki-12345 five digit",
    "wiki-123456 six digit near a five digit note",
    "wiki-7777 asked by four digits, stored with eleven",
    "wiki-07777 asked with five digits",
    "wiki-00000007777 asked with eleven",
    "wiki-4444 has BOM and CRLF",
    "wiki-5555 no title no body",
    "wiki-6666 bare carriage returns",
    "wiki-8888 never closed",
    "wiki-0042 odd fields",
    "wiki-0042 wiki-42 wiki-000042",
    "wiki-0043 odd quotes",
    "wiki-1111 wiki-9999 one of them is a directory",
    "wiki-9999",
    "wiki-0000 zero",
    "wiki-00000 more zero and wiki-0000",
    "first line\nwiki-2222\nlast line wiki-3333",
    "wiki-1111wiki-2222",
    "wiki-1111-wiki-2222",
]


def write_vault() -> None:
    """The scratch vault the Python modules read. It is not committed (the pre-commit hook trims the
    trailing blanks and CRs the notes need): the golden carries the file contents and the Rust
    test writes the same vault into a temp dir."""
    if VAULT.exists():
        shutil.rmtree(VAULT)
    (VAULT / "wiki").mkdir(parents=True)
    for name, data in NOTES.items():
        (VAULT / "wiki" / f"{name}.md").write_bytes(data)
    (VAULT / "wiki" / DIR_NOTE).mkdir()
    (VAULT / "wiki" / DIR_NOTE / ".keep").write_text("")


def block_for(note_id: str) -> str:
    text = vault_notes.read_note(str(VAULT), note_id)
    return recall_named.note_block(note_id, text, vault_note.split_frontmatter, body_chars=None)


def door_answer(query: str) -> str:
    request = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "recall", "arguments": {"query": query}},
    }
    response = {
        "jsonrpc": "2.0",
        "id": 1,
        "result": {"content": [{"type": "text", "text": ENGINE_TEXT}], "isError": False},
    }
    try:
        out = mcp_recall.augment(request, response, block_for)
    except OSError:
        out = response
    return out["result"]["content"][0]["text"]


write_vault()
golden = {
    "engine_text": ENGINE_TEXT,
    # file name under wiki/ -> its exact content (every note is valid UTF-8)
    "vault_files": {f"{name}.md": data.decode("utf-8") for name, data in NOTES.items()},
    "vault_dirs": [DIR_NOTE],
    "cases": [{"query": q, "expect": door_answer(q)} for q in PROMPTS],
}
out = HERE / "named_recall_python.json"
out.write_text(json.dumps(golden, ensure_ascii=False, indent=1) + "\n")
shutil.rmtree(VAULT)
print(f"wrote {out} ({len(golden['cases'])} cases)")
