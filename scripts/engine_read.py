"""Reads of the engine's own HTTP routes for the hand-run measurement scripts (C-PORT-NODB1).

These scripts used to `docker exec boring-postgres psql`. The engine answers the same questions on
either backend (pg or Surreal), so no Python reaches the database. Read-only routes only.
"""

import json
import os
import urllib.error
import urllib.parse
import urllib.request

DEFAULT_URL = os.environ.get("BORING_URL") or "http://127.0.0.1:7700"
PAGE = 1000  # the engine's /events clamps `limit` to this


class EngineError(Exception):
    """The engine did not answer: a read that failed must stop the script, not read as 0 rows."""


def _call(req):
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except (urllib.error.URLError, TimeoutError, OSError, ValueError) as exc:
        raise EngineError(
            f"engine unreachable at {req.full_url if hasattr(req, 'full_url') else req}: {exc}"
        ) from exc


def get_json(base_url, path, **params):
    return _call(f"{base_url.rstrip('/')}{path}?{urllib.parse.urlencode(params)}")


def post_json(base_url, path, body):
    req = urllib.request.Request(
        f"{base_url.rstrip('/')}{path}",
        data=json.dumps(body).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    return _call(req)


def events_all(base_url, name, since_hours=None):
    """Every `/events` row of one event name, newest first, paged back by `before_id` so the
    1000-row clamp never cuts the window. A page that is not full ends the walk; a page the
    server calls truncated is followed, not reported as the sample."""
    rows, before = [], None
    while True:
        params = {"limit": PAGE, "event": name}
        if since_hours:
            params["since_hours"] = int(since_hours)
        if before is not None:
            params["before_id"] = before
        body = get_json(base_url, "/events", **params)
        page = body.get("entries") or []
        rows.extend(page)
        if not page or not body.get("maybe_truncated"):
            return rows
        if page[-1]["id"] == before:
            # the cursor did not move: the same page again would loop for ever
            raise EngineError(f"/events returned the same page twice for event={name} (before_id={before})")
        before = page[-1]["id"]


def closed_claims(base_url, lo, hi):
    """(closed, closed next/decision) with `valid_from` in [lo, hi); bounds RFC 3339 with a zone."""
    body = get_json(base_url, "/closed-claims", lo=lo, hi=hi)
    return int(body["total"]), int(body["next_decision"])


def uptake_edges(base_url, session_ids):
    return post_json(base_url, "/uptake-edges", {"session_ids": list(session_ids)})
