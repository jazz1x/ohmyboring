"""개념이 하나도 겹치지 않는 고립 노트에 개념을 제안한다 (C-ENTITY2).

엔진이 후보 10개를 내고(확립 개념 중 노트 평균 임베딩과 개념 중심점의 코사인 상위), 로컬 모델이
0~4개를 고른다. 2026-12-08 50건 실측: 고른 것 중 "이 노트가 다루는 주제" 판정 110/117 = 94.0%,
안 고른 후보 35.6%. 이 모듈은 제안 JSONL 만 쓴다 — 노트와 DB 는 apply 를 따로 불러야 바뀐다.

순위 계산은 pgvector 안에서 한다(avg(vector)·<=>) — 8.5k 노트 x 7k 개념 x 1024 차원을 파이썬으로
돌리지 않는다. 임시 표(entity_established, entity_concept)는 연결이 닫히면 사라진다.
"""

from __future__ import annotations

import hashlib
import json
import random
import re
import urllib.request
from collections.abc import Callable, Iterable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from ohmyboring.adapters.llm import extract_json
from ohmyboring.result import Either, Err, Ok

CONCEPT_PREFIX = "concept:"
DEFAULT_MODEL = "gemma4:12b"
DEFAULT_BASE_URL = "http://localhost:11434/v1"
CANDIDATES = 10
MAX_PICKS = 4
EXCERPT_CHARS = 1500
LLM_TIMEOUT_S = 180
PROVENANCE_KEY = "concepts_proposed"
PROVENANCE_BY_KEY = "concepts_proposed_by"
PROVENANCE_BY = "entity-propose"
#: 노트에 `concepts:` 칸이 아예 없어서 apply 가 만들었다 — 되돌릴 때 칸째 지운다.
PROVENANCE_BY_NEW_KEY = "entity-propose:new-key"


@dataclass(frozen=True)
class Failure:
    """한 노트의 실패 — 줄에 error 로 실리고 실행은 이어진다."""

    kind: str
    detail: str


# ── SQL ──────────────────────────────────────────────────────────────────────

#: 개념에 걸린 문서가 둘 이상인 개념 = 확립 개념.
_ESTABLISHED_SQL = (
    "CREATE TEMP TABLE entity_established AS"
    " SELECT dst FROM edge WHERE dst LIKE %(prefix)s AND src LIKE 'doc:%%'"
    " GROUP BY dst HAVING count(DISTINCT src) >= 2"
)
#: 개념 중심점 = 그 개념에 걸린 문서들의 평균 임베딩(문서 평균 = 청크 임베딩 평균)의 평균.
_CONCEPT_SQL = (
    "CREATE TEMP TABLE entity_concept AS"
    " SELECT e.dst AS node, avg(dm.v) AS centroid"
    " FROM (SELECT DISTINCT src, dst FROM edge WHERE dst IN (SELECT dst FROM entity_established)"
    "       AND src LIKE 'doc:%%') e"
    " JOIN (SELECT 'doc:' || source_path AS src, avg(embedding) AS v FROM chunk"
    "       WHERE embedding IS NOT NULL GROUP BY source_path) dm ON dm.src = e.src"
    " GROUP BY e.dst"
)
_ISOLATED_SQL = (
    "SELECT d.source_path FROM document d"
    " WHERE NOT EXISTS (SELECT 1 FROM edge e JOIN entity_established s ON s.dst = e.dst"
    "                   WHERE e.src = 'doc:' || d.source_path)"
    " ORDER BY d.source_path"
)
_RANK_SQL = (
    "SELECT c.node, 1 - (c.centroid <=> q.v) AS cosine"
    " FROM entity_concept c, (SELECT avg(embedding) AS v FROM chunk WHERE source_path = %(path)s) q"
    " WHERE q.v IS NOT NULL"
    " ORDER BY c.centroid <=> q.v, c.node LIMIT %(k)s"
)
_EXCERPT_SQL = (
    "SELECT d.title, (SELECT string_agg(content, E'\\n' ORDER BY chunk_idx) FROM chunk"
    "                 WHERE source_path = d.source_path)"
    " FROM document d WHERE d.source_path = %(path)s"
)


def build_concept_tables(cur: Any) -> int:
    """임시 표 두 개를 만들고 확립 개념 수를 돌려준다. 실표는 읽기만 한다."""
    cur.execute("DROP TABLE IF EXISTS entity_concept")
    cur.execute("DROP TABLE IF EXISTS entity_established")
    cur.execute(_ESTABLISHED_SQL, {"prefix": CONCEPT_PREFIX + "%"})
    cur.execute(_CONCEPT_SQL)
    cur.execute("SELECT count(*) FROM entity_concept")
    return int(cur.fetchone()[0])


def isolated_paths(cur: Any) -> list[str]:
    """확립 개념에 간선이 하나도 없는 문서의 source_path. build_concept_tables 뒤에 부른다."""
    cur.execute(_ISOLATED_SQL)
    return [row[0] for row in cur.fetchall()]


def rank_candidates(cur: Any, path: str, k: int = CANDIDATES) -> Either[list[tuple[str, float]], Failure]:
    """노트 평균 임베딩과 가까운 확립 개념 k 개 (슬러그, 코사인) — 가까운 순. 고립 노트는 어떤 확립
    개념의 중심점에도 안 들어 있어(정의상) 자기 자신을 뺄 필요가 없다."""
    cur.execute(_RANK_SQL, {"path": path, "k": k})
    rows = [(str(node).removeprefix(CONCEPT_PREFIX), float(cos)) for node, cos in cur.fetchall()]
    if not rows:
        return Err(Failure("no_embedding", f"no chunk embedding or no established concept for {path}"))
    return Ok(rows)


def note_excerpt(cur: Any, path: str) -> Either[tuple[str, str], Failure]:
    """(제목, 앞 1,500자) — 프런트매터는 빼고 청크를 이어 붙인 본문."""
    cur.execute(_EXCERPT_SQL, {"path": path})
    row = cur.fetchone()
    if row is None or row[1] is None:
        return Err(Failure("no_body", f"no chunks for {path}"))
    return Ok((row[0] or "", strip_frontmatter(row[1])[:EXCERPT_CHARS]))


def strip_frontmatter(text: str) -> str:
    body = text.strip()
    if body.startswith("---"):
        end = body.find("\n---", 3)
        if end > 0:
            body = body[end + 4 :].strip()
    return body


# ── 고르는 쪽 ────────────────────────────────────────────────────────────────


def shuffled(candidates: Sequence[str], path: str) -> list[str]:
    """순위가 프롬프트 첫머리 편향이 되지 않게 섞되, 같은 노트는 늘 같은 순서."""
    seed = int.from_bytes(hashlib.sha256(path.encode()).digest()[:8], "big")
    out = list(candidates)
    random.Random(seed).shuffle(out)
    return out


def build_prompt(title: str, excerpt: str, candidates: Sequence[str]) -> str:
    return (
        "Below is a note excerpt and 10 candidate concept slugs (lowercase, separators removed). "
        "Pick ONLY the concepts this note is substantially about (a topic it actually discusses). Pick 0 to 4; "
        "precision matters more than coverage. Use only slugs from the list, copied exactly. "
        'Answer with JSON only: {"picks": [...]}\n\nNOTE:\n'
        f"제목: {title}\n\n본문(앞 1,500자):\n{excerpt.strip()}"
        "\n\nCANDIDATES: " + ", ".join(candidates)
    )


def parse_picks(reply: str, candidates: Sequence[str]) -> Either[list[str], Failure]:
    """모델 답 → 후보 목록 안의 슬러그만(중복 제거, 최대 4). 후보 밖 문자열은 버린다."""
    parsed = extract_json(reply)
    if not isinstance(parsed, dict):
        return Err(Failure("no_json", reply[:200]))
    raw = parsed.get("picks")
    if not isinstance(raw, list):
        return Err(Failure("bad_picks", f"picks is {type(raw).__name__}"))
    allowed = set(candidates)
    kept: list[str] = []
    for slug in raw:
        if isinstance(slug, str) and slug in allowed and slug not in kept:
            kept.append(slug)
    return Ok(kept[:MAX_PICKS])


def ask_model(prompt: str, model: str, base_url: str) -> Either[str, Failure]:
    payload = json.dumps(
        {
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
            "reasoning_effort": "none",
            "temperature": 0,
        }
    ).encode("utf-8")
    req = urllib.request.Request(
        f"{base_url.rstrip('/')}/chat/completions",
        data=payload,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=LLM_TIMEOUT_S) as r:
            data = json.loads(r.read().decode("utf-8"))
    except Exception as e:  # noqa: BLE001 — 어떤 통신 실패든 노트 하나의 값으로 접는다
        return Err(Failure("llm_unreachable", f"{type(e).__name__}: {e}"))
    try:
        return Ok(data["choices"][0]["message"]["content"])
    except (KeyError, IndexError, TypeError):
        return Err(Failure("bad_response_shape", str(data)[:200]))


# ── 한 노트, 그리고 실행 ─────────────────────────────────────────────────────


@dataclass(frozen=True)
class Deps:
    rank: Callable[[str], Either[list[tuple[str, float]], Failure]]
    excerpt: Callable[[str], Either[tuple[str, str], Failure]]
    ask: Callable[[str], Either[str, Failure]]
    model: str


def propose_one(path: str, deps: Deps) -> dict[str, Any]:
    """제안 줄 하나. 실패는 error 칸에 담기고 예외로 새지 않는다."""
    line: dict[str, Any] = {"source_path": path, "candidates": [], "picks": None, "model": deps.model}
    ranked = deps.rank(path)
    if isinstance(ranked, Err):
        return _failed(line, ranked.error)
    slugs = [s for s, _ in ranked.value]
    line["candidates"] = slugs
    line["scores"] = [round(c, 4) for _, c in ranked.value]
    body = deps.excerpt(path)
    if isinstance(body, Err):
        return _failed(line, body.error)
    title, excerpt = body.value
    reply = deps.ask(build_prompt(title, excerpt, shuffled(slugs, path)))
    if isinstance(reply, Err):
        return _failed(line, reply.error)
    picks = parse_picks(reply.value, slugs)
    if isinstance(picks, Err):
        return _failed(line, picks.error)
    line["picks"] = picks.value
    return line


def _failed(line: dict[str, Any], failure: Failure) -> dict[str, Any]:
    return {**line, "error": {"kind": failure.kind, "detail": failure.detail}}


def already_done(out: Path) -> set[str]:
    """출력 파일에 이미 줄이 있는 source_path (오류 줄 포함 — 이어 돌릴 때 건너뛴다)."""
    if not out.exists():
        return set()
    done: set[str] = set()
    for raw in out.read_text(encoding="utf-8").splitlines():
        try:
            done.add(json.loads(raw)["source_path"])
        except (json.JSONDecodeError, KeyError, TypeError):
            continue
    return done


def select_paths(isolated: Sequence[str], done: set[str], limit: int | None, seed: int | None) -> list[str]:
    """seed 가 있으면 그 씨앗으로 섞은 순서, 없으면 경로 순서. 이미 한 것을 빼고 limit 만큼."""
    order = list(isolated)
    if seed is not None:
        random.Random(seed).shuffle(order)
    todo = [p for p in order if p not in done]
    return todo if limit is None else todo[:limit]


def run_proposals(
    paths: Iterable[str],
    deps: Deps,
    out: Path,
    on_line: Callable[[dict[str, Any]], None] = lambda _line: None,
) -> dict[str, int]:
    """줄마다 바로 덧붙여 쓴다(중간에 죽어도 이어 돈다). 센 값: processed·with_picks·picks·errors."""
    stats = {"processed": 0, "with_picks": 0, "picks": 0, "errors": 0}
    out.parent.mkdir(parents=True, exist_ok=True)
    with out.open("a", encoding="utf-8") as f:
        for path in paths:
            line = propose_one(path, deps)
            f.write(json.dumps(line, ensure_ascii=False) + "\n")
            f.flush()
            stats["processed"] += 1
            if "error" in line:
                stats["errors"] += 1
            elif line["picks"]:
                stats["with_picks"] += 1
                stats["picks"] += len(line["picks"])
            on_line(line)
    return stats


# ── 노트에 반영 / 되돌리기 (이 슬라이스에서는 진짜 볼트에 돌리지 않는다) ──────


def _split(text: str) -> tuple[list[str], list[str]] | None:
    lines = text.split("\n")
    if not lines or lines[0] != "---":
        return None
    for i in range(1, len(lines)):
        if lines[i] == "---":
            return lines[1:i], lines[i:]
    return None


def _block_span(front: list[str], key: str) -> tuple[int, int] | None:
    """`key:` 줄의 [시작, 끝) — 끝은 다음 최상위 키 또는 프런트매터 끝."""
    for i, line in enumerate(front):
        if re.fullmatch(rf"{re.escape(key)}:.*", line):
            j = i + 1
            while j < len(front) and (front[j].startswith("-") or front[j].startswith(" ")):
                j += 1
            return i, j
    return None


def _items(front: list[str], span: tuple[int, int]) -> Either[list[str], Failure]:
    start, end = span
    head = front[start].split(":", 1)[1].strip()
    if head in ("", "[]", "null", "~"):
        items = [ln[1:].strip() for ln in front[start + 1 : end]]
        if any(not ln.startswith("- ") and ln != "-" for ln in front[start + 1 : end]):
            return Err(Failure("unsupported_frontmatter", f"{front[start]} has a non-list body"))
        return Ok([i.strip("'\"") for i in items])
    if head.startswith("[") and head.endswith("]"):
        return Ok([p.strip().strip("'\"") for p in head[1:-1].split(",") if p.strip()])
    return Err(Failure("unsupported_frontmatter", front[start]))


def _put_block(front: list[str], key: str, items: list[str], keep_empty: bool = False) -> list[str]:
    span = _block_span(front, key)
    if items:
        block = [f"{key}:", *[f"- {i}" for i in items]]
    else:
        block = [f"{key}: []"] if keep_empty else []
    if span is None:
        return front + block
    return front[: span[0]] + block + front[span[1] :]


def apply_picks(text: str, picks: Sequence[str]) -> Either[str, Failure]:
    """노트 텍스트의 `concepts:` 에 picks 를 더하고, 더한 것만 출처 칸에 적는다. 이미 있던 개념은
    건드리지 않고 출처에도 안 적는다. 이미 제안된 노트는 거절한다(되돌린 뒤 다시)."""
    parts = _split(text)
    if parts is None:
        return Err(Failure("no_frontmatter", "note has no frontmatter block"))
    front, rest = parts
    if _block_span(front, PROVENANCE_KEY) is not None:
        return Err(Failure("already_proposed", PROVENANCE_KEY))
    span = _block_span(front, "concepts")
    existing: list[str] = []
    if span is not None:
        match _items(front, span):
            case Err(failure):
                return Err(failure)
            case Ok(items):
                existing = items
    added = [p for p in dict.fromkeys(picks) if p not in existing]
    if not added:
        return Ok(text)
    front = _put_block(front, "concepts", existing + added)
    front = _put_block(front, PROVENANCE_KEY, added)
    by = PROVENANCE_BY if span is not None else PROVENANCE_BY_NEW_KEY
    front = [*front, f"{PROVENANCE_BY_KEY}: {by}"]
    return Ok("\n".join(["---", *front, *rest]))


def revert_picks(text: str) -> Either[str, Failure]:
    """apply_picks 가 더한 것만 빼고 출처 칸을 지운다. 출처 칸이 없으면 그대로 돌려준다."""
    parts = _split(text)
    if parts is None:
        return Err(Failure("no_frontmatter", "note has no frontmatter block"))
    front, rest = parts
    prov = _block_span(front, PROVENANCE_KEY)
    if prov is None:
        return Ok(text)
    match _items(front, prov):
        case Err(failure):
            return Err(failure)
        case Ok(added):
            pass
    front = _put_block(front, PROVENANCE_KEY, [])
    created = f"{PROVENANCE_BY_KEY}: {PROVENANCE_BY_NEW_KEY}" in front
    front = [ln for ln in front if not ln.startswith(f"{PROVENANCE_BY_KEY}:")]
    span = _block_span(front, "concepts")
    if span is not None:
        match _items(front, span):
            case Err(failure):
                return Err(failure)
            case Ok(items):
                kept = [i for i in items if i not in added]
                front = _put_block(front, "concepts", kept, keep_empty=not created)
    return Ok("\n".join(["---", *front, *rest]))


def apply_file(path: Path, picks: Sequence[str]) -> Either[bool, Failure]:
    """파일에 반영. 바뀌었으면 True."""
    text = path.read_text(encoding="utf-8")
    match apply_picks(text, picks):
        case Err(failure):
            return Err(failure)
        case Ok(new):
            if new != text:
                path.write_text(new, encoding="utf-8")
            return Ok(new != text)


def revert_file(path: Path) -> Either[bool, Failure]:
    text = path.read_text(encoding="utf-8")
    match revert_picks(text):
        case Err(failure):
            return Err(failure)
        case Ok(new):
            if new != text:
                path.write_text(new, encoding="utf-8")
            return Ok(new != text)
