"""엔티티 조회 — 그래프의 concept:·tool: 노드를 이름으로 찾고(find), 글에서 짚어 낸다(extract) (C-ENTITY1).

슬러그 규칙은 drudge/src/ingest.rs slugify 와 같다: 소문자, [a-z0-9] 만 남김, c++→cpp·c#→csharp·.net→dotnet.
읽기 전용 — doc→tool `uses`·doc→concept `about` 간선만 센다. 간선 src 는 `doc:<source_path>` 꼴이다.
날짜는 document.updated_at(파일 mtime)이다 — 노트 frontmatter 의 date 는 DB 에 없다.
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from datetime import datetime
from typing import Any

import psycopg

from ohmyboring.registers.pg import Rejected, _attempt, _exec, rfc3339
from ohmyboring.result import Either, Err, Ok
from ohmyboring.search.pg import PgError

DEFAULT_LIMIT = 10
MAX_LIMIT = 50
CANDIDATE_LIMIT = 5
CO_OCCURRING_LIMIT = 8
MIN_NOTES_TO_EXTRACT = 2
MAX_WINDOW_TOKENS = 4
MIN_SLUG_CHARS = 2
MIN_TAGGED_SHARE = 0.1
BODY_SAMPLE = 8
MIN_SAMPLE_HITS = 3
CANDIDATE_POOL = 200
STEM_SUFFIXES = ("ing", "ed", "es", "s")

TOOL = {
    "name": "entity",
    "description": (
        "Graph entity lookup (read-only, deterministic, no LLM). Pass exactly one of `name` or `text`. "
        "name: slugify(name) (ingest.rs rule: lowercase, [a-z0-9] only, c++->cpp, c#->csharp, "
        ".net->dotnet) -> exact concept:/tool: node with note_count, latest notes and top co-occurring "
        "entities; on a miss, up to 5 `candidates` by closeness. text: entities whose slug matches a 1-4 "
        "token window of the text, only those linked to >=2 notes, ranked by note_count, each with the "
        "matched surface text. limit default 10, clamped 1..50, echoed as limit_applied."
    ),
    "inputSchema": {
        "type": "object",
        "properties": {
            "name": {"type": "string", "description": "Entity name to find, e.g. 'hand-off'."},
            "text": {"type": "string", "description": "Text to extract known entities from."},
            "limit": {"type": "integer", "description": "Max items (default 10, clamped 1..50)."},
        },
    },
}

_ALIASES = (("c++", "cpp"), ("c#", "csharp"), (".net", "dotnet"))
_TOKEN_RE = re.compile(r"\.net\b|[a-z0-9]+(?:\+\+|#)?", re.IGNORECASE)
_LINKED = "('about', 'uses')"


def slugify(s: str) -> str:
    """ingest.rs slugify — 소문자 → 별칭 치환 → ASCII 영숫자만."""
    lowered = s.lower()
    for alias, replacement in _ALIASES:
        lowered = lowered.replace(alias, replacement)
    return "".join(c for c in lowered if c.isascii() and c.isalnum())


def stem(slug: str) -> str:
    """꼬리 s/es/ing/ed 를 한 번 뗀다 — 뗀 뒤 3자 미만이면 그대로 둔다."""
    for suffix in STEM_SUFFIXES:
        if slug.endswith(suffix) and len(slug) - len(suffix) >= 3:
            return slug[: -len(suffix)]
    return slug


@dataclass(frozen=True)
class EntityArgs:
    name: str | None
    text: str | None
    limit: int


@dataclass(frozen=True)
class Entity:
    id: str
    kind: str
    label: str
    note_count: int

    @property
    def slug(self) -> str:
        return self.id.split(":", 1)[1]

    def as_dict(self) -> dict[str, Any]:
        return {"id": self.id, "kind": self.kind, "label": self.label, "note_count": self.note_count}


def clamp_limit(limit: int) -> int:
    return min(max(limit, 1), MAX_LIMIT)


def parse_args(arguments: Any) -> Either[EntityArgs, Rejected]:
    args = arguments if isinstance(arguments, dict) else {}
    name, text, raw_limit = args.get("name"), args.get("text"), args.get("limit")
    if (name is None) == (text is None):
        return Err(Rejected("exactly one of name or text is required"))
    value = name if name is not None else text
    field = "name" if name is not None else "text"
    if not isinstance(value, str) or not value.strip():
        return Err(Rejected(f"{field} must be a non-empty string"))
    if raw_limit is None:
        limit = DEFAULT_LIMIT
    elif isinstance(raw_limit, int) and not isinstance(raw_limit, bool):
        limit = clamp_limit(raw_limit)
    else:
        return Err(Rejected("limit must be an integer"))
    if name is not None and not slugify(name):
        return Err(Rejected("name has no [a-z0-9] characters to match"))
    return Ok(EntityArgs(name if name is not None else None, text if text is not None else None, limit))


def args_from_query(query: dict[str, str]) -> dict[str, Any]:
    """GET /entity 의 쿼리 문자열 → MCP 인자 모양. limit 이 정수가 아니면 문자열 그대로 남아 거절된다."""
    out: dict[str, Any] = {k: query[k] for k in ("name", "text") if k in query}
    if "limit" in query:
        raw = query["limit"]
        out["limit"] = int(raw) if re.fullmatch(r"-?\d+", raw) else raw
    return out


def rank_candidates(slug: str, pool: list[Entity]) -> list[tuple[str, Entity]]:
    """가까운 순 — 어간이 같음(stem) → 접두(prefix) → 포함(contains); 같은 등급은 노트 수 많은 순."""
    base = stem(slug)
    ranked: list[tuple[int, Entity, str]] = []
    for entity in pool:
        other = entity.slug
        if other == slug:
            continue
        if stem(other) == base:
            ranked.append((0, entity, "stem"))
        elif other.startswith(slug) or slug.startswith(other) or other.startswith(base):
            ranked.append((1, entity, "prefix"))
        elif slug in other:
            ranked.append((2, entity, "contains"))
    ranked.sort(key=lambda t: (t[0], -t[1].note_count, len(t[1].slug), t[1].id))
    return [(how, entity) for _, entity, how in ranked[:CANDIDATE_LIMIT]]


def windows(text: str) -> dict[str, str]:
    """글의 연속 토큰 창(1~4개)을 슬러그로 접는다 — 슬러그마다 처음 본 표면 글자 하나."""
    tokens = _TOKEN_RE.findall(text)
    out: dict[str, str] = {}
    for i in range(len(tokens)):
        for n in range(1, MAX_WINDOW_TOKENS + 1):
            if i + n > len(tokens):
                break
            surface = " ".join(tokens[i : i + n])
            slug = slugify(surface)
            if len(slug) >= MIN_SLUG_CHARS:
                out.setdefault(slug, surface)
    return out


def body_pattern(surface: str) -> str | None:
    """표면 글자를 본문 전체에서 찾는 정규식 — 낱말 경계 + 토큰 사이 구분자 허용. [a-z0-9] 아닌 토큰이 있으면 None."""
    tokens = surface.lower().split()
    if not tokens or not all(t.isascii() and t.isalnum() for t in tokens):
        return None
    return "\\m" + "[^a-z0-9]*".join(tokens) + "\\M"


def is_common(e: Entity, body_notes: dict[str, int]) -> bool:
    """본문엔 자주 나오는데 그래프가 그 말을 개념·도구로 묶은 노트는 적다 → 흔한 낱말이지 엔티티가 아니다.

    note_count / 본문에 그 말이 나온 노트 수 가 MIN_TAGGED_SHARE 미만이면 흔한 말. 본문 빈도를 못 쟀으면(키 없음) 거르지 않는다."""
    seen = body_notes.get(e.slug, 0)
    return seen > 0 and e.note_count < MIN_TAGGED_SHARE * seen


def extraction_of(
    found: list[Entity], surfaces: dict[str, str], limit: int, body_notes: dict[str, int]
) -> tuple[list[dict[str, Any]], int]:
    """확립된(노트 ≥2) 엔티티 중 흔한 낱말을 뺀 것을 노트 수 순으로. 뺀 개수도 함께 돌려준다."""
    established = [e for e in found if e.note_count >= MIN_NOTES_TO_EXTRACT and e.slug in surfaces]
    kept = [e for e in established if not is_common(e, body_notes)]
    kept.sort(key=lambda e: (-e.note_count, e.id))
    return [{**e.as_dict(), "matched": surfaces[e.slug]} for e in kept[:limit]], len(established) - len(kept)


_NOTE_COUNT_SQL = (
    "SELECT count(DISTINCT e.src) FROM edge e"
    " JOIN document d ON d.source_path = substr(e.src, 5)"
    f" WHERE e.dst = %(id)s AND e.kind IN {_LINKED} AND NOT (d.origin = ANY(%(exclude_origins)s))"
)

_EXACT_SQL = (
    "SELECT n.id, n.kind, n.label, count(DISTINCT e.src) FROM node n"
    f" LEFT JOIN (edge e JOIN document d ON d.source_path = substr(e.src, 5)"
    f" AND NOT (d.origin = ANY(%(exclude_origins)s))) ON e.dst = n.id AND e.kind IN {_LINKED}"
    " WHERE n.id = ANY(%(ids)s)"
    " GROUP BY n.id, n.kind, n.label"
    ' ORDER BY 4 DESC, n.id COLLATE "C"'
)

_POOL_SQL = (
    "SELECT n.id, n.kind, n.label FROM node n"
    " WHERE (n.id LIKE 'concept:%%' OR n.id LIKE 'tool:%%')"
    " AND (substr(n.id, strpos(n.id, ':') + 1) LIKE %(stem)s || '%%'"
    " OR substr(n.id, strpos(n.id, ':') + 1) LIKE '%%' || %(slug)s || '%%'"
    " OR %(slug)s LIKE substr(n.id, strpos(n.id, ':') + 1) || '%%')"
    " AND length(substr(n.id, strpos(n.id, ':') + 1)) >= %(min_chars)s"
    ' ORDER BY length(n.id), n.id COLLATE "C" LIMIT %(pool)s'
)

_LATEST_SQL = (
    "SELECT d.source_path, d.title, d.updated_at FROM edge e"
    " JOIN document d ON d.source_path = substr(e.src, 5)"
    f" WHERE e.dst = %(id)s AND e.kind IN {_LINKED} AND NOT (d.origin = ANY(%(exclude_origins)s))"
    ' ORDER BY d.updated_at DESC, d.source_path COLLATE "C" LIMIT %(limit)s'
)

_CO_SQL = (
    "SELECT n.id, n.kind, n.label, count(DISTINCT e2.src) AS shared FROM edge e1"
    " JOIN document d ON d.source_path = substr(e1.src, 5)"
    f" JOIN edge e2 ON e2.src = e1.src AND e2.kind IN {_LINKED} AND e2.dst <> e1.dst"
    " JOIN node n ON n.id = e2.dst"
    f" WHERE e1.dst = %(id)s AND e1.kind IN {_LINKED} AND NOT (d.origin = ANY(%(exclude_origins)s))"
    " GROUP BY n.id, n.kind, n.label"
    ' ORDER BY shared DESC, n.id COLLATE "C" LIMIT %(top)s'
)

_BODY_NOTES_SQL = (
    "SELECT regexp_replace(lower(t.m[1]), '[^a-z0-9]', '', 'g') AS slug, count(DISTINCT t.source_path) FROM ("
    " SELECT c.source_path, regexp_matches(c.content, %(pattern)s, 'gi') AS m FROM chunk c"
    " JOIN document d ON d.source_path = c.source_path AND NOT (d.origin = ANY(%(exclude_origins)s))"
    " WHERE abs(hashtext(c.source_path)) %% %(sample)s = 0"
    " ) t GROUP BY 1"
)

_ESTABLISHED_SQL = (
    "SELECT n.id, n.kind, n.label, count(DISTINCT e.src) AS notes FROM node n"
    f" JOIN edge e ON e.dst = n.id AND e.kind IN {_LINKED}"
    " JOIN document d ON d.source_path = substr(e.src, 5)"
    " WHERE n.id = ANY(%(ids)s) AND NOT (d.origin = ANY(%(exclude_origins)s))"
    " GROUP BY n.id, n.kind, n.label HAVING count(DISTINCT e.src) >= %(min_notes)s"
    ' ORDER BY notes DESC, n.id COLLATE "C"'
)


def _entities(rows: list[tuple]) -> list[Entity]:
    return [Entity(r[0], r[1], r[2], int(r[3])) for r in rows]


def _ids_of(slugs: list[str]) -> list[str]:
    return [f"{kind}:{slug}" for slug in slugs for kind in ("concept", "tool")]


def _note_of(row: tuple) -> dict[str, Any]:
    source_path, title, updated_at = row
    return {
        "source_path": source_path,
        "title": title,
        "updated_at": rfc3339(updated_at) if isinstance(updated_at, datetime) else None,
    }


def _hit_payload(
    conn: psycopg.Connection, hits: list[Entity], args: EntityArgs, ex: tuple[str, ...]
) -> Either[dict, PgError]:
    best, others = hits[0], hits[1:]
    params = {"id": best.id, "exclude_origins": list(ex), "limit": args.limit, "top": CO_OCCURRING_LIMIT}
    match _attempt(lambda: (_exec(conn, _LATEST_SQL, params), _exec(conn, _CO_SQL, params))):
        case Err(e):
            return Err(e)
        case Ok((latest, co)):
            pass
    return Ok(
        {
            "query": args.name,
            "found": True,
            **best.as_dict(),
            "latest_notes": [_note_of(r) for r in latest],
            "co_occurring": [{**e.as_dict(), "shared_notes": e.note_count} for e in _entities(co)],
            "also": [e.as_dict() for e in others],
            "limit_applied": args.limit,
        }
    )


def find(conn: psycopg.Connection, args: EntityArgs, ex: tuple[str, ...]) -> Either[dict, PgError]:
    slug = slugify(args.name or "")
    exact = {"ids": _ids_of([slug]), "exclude_origins": list(ex)}
    match _attempt(lambda: _exec(conn, _EXACT_SQL, exact)):
        case Err(e):
            return Err(e)
        case Ok(rows):
            hits = _entities(rows)
    if hits:
        return _hit_payload(conn, hits, args, ex)
    pool_params = {"stem": stem(slug), "slug": slug, "min_chars": MIN_SLUG_CHARS, "pool": CANDIDATE_POOL}
    match _attempt(lambda: _exec(conn, _POOL_SQL, pool_params)):
        case Err(e):
            return Err(e)
        case Ok(rows):
            pool = [Entity(r[0], r[1], r[2], 0) for r in rows]
    close = rank_candidates(slug, pool)
    counts = {}
    for _, entity in close:
        match _attempt(
            lambda e=entity: _exec(conn, _NOTE_COUNT_SQL, {"id": e.id, "exclude_origins": list(ex)})
        ):
            case Err(e):
                return Err(e)
            case Ok(rows):
                counts[entity.id] = int(rows[0][0])
    return Ok(
        {
            "query": args.name,
            "found": False,
            "slug": slug,
            "candidates": [
                {**Entity(e.id, e.kind, e.label, counts[e.id]).as_dict(), "match": how} for how, e in close
            ],
            "limit_applied": args.limit,
        }
    )


def extract(conn: psycopg.Connection, args: EntityArgs, ex: tuple[str, ...]) -> Either[dict, PgError]:
    surfaces = windows(args.text or "")
    params = {"ids": _ids_of(list(surfaces)), "exclude_origins": list(ex), "min_notes": MIN_NOTES_TO_EXTRACT}
    match _attempt(lambda: _exec(conn, _ESTABLISHED_SQL, params)):
        case Err(e):
            return Err(e)
        case Ok(rows):
            found = _entities(rows)
    match body_notes_of(conn, found, surfaces, ex):
        case Err(e):
            return Err(e)
        case Ok(body_notes):
            pass
    entities, dropped = extraction_of(found, surfaces, args.limit, body_notes)
    return Ok(
        {
            "entities": entities,
            "dropped_common": dropped,
            "limit_applied": args.limit,
        }
    )


def body_notes_of(
    conn: psycopg.Connection, found: list[Entity], surfaces: dict[str, str], ex: tuple[str, ...]
) -> Either[dict[str, int], PgError]:
    """뽑힌 엔티티들의 표면 글자가 본문에 나온 노트 수 — 청크 한 번 훑기로 slug 별로 센다."""
    patterns = {p for e in found if e.slug in surfaces and (p := body_pattern(surfaces[e.slug]))}
    if not patterns:
        return Ok({})
    params = {
        "pattern": "(" + "|".join(sorted(patterns)) + ")",
        "exclude_origins": list(ex),
        "sample": BODY_SAMPLE,
    }
    match _attempt(lambda: _exec(conn, _BODY_NOTES_SQL, params)):
        case Err(e):
            return Err(e)
        case Ok(rows):
            return Ok({slug: int(n) * BODY_SAMPLE for slug, n in rows if int(n) >= MIN_SAMPLE_HITS})


def answer(conn: psycopg.Connection, args: EntityArgs, exclude_origins: tuple[str, ...]) -> Either[dict, str]:
    result = (
        find(conn, args, exclude_origins) if args.name is not None else extract(conn, args, exclude_origins)
    )
    match result:
        case Err(e):
            return Err(str(e))
        case Ok(payload):
            return Ok(payload)
