"""증류 설정 — 노트 언어와 해상도. 표준 라이브러리만 쓰므로 호스트 훅도 부른다."""

from __future__ import annotations

import os
import sys

from ohmyboring import config as boring_config
from ohmyboring.distill.resolution import ALLOWED_RESOLUTIONS, normalize_resolution

NOTE_LANG = boring_config.note_lang()
# 16 chunks of 12,000 chars cover 2,898 of 2,950 sessions whole (98.2%; ~/.claude/projects top-level
# transcripts of 500+ extracted chars, 14 days to 2026-11-30; p90 53,990 chars, max 3,032,295).
MAX_CHUNKS_DEFAULT = 16


def distill_max_chunks() -> int:
    raw = os.environ.get("BORING_DISTILL_MAX_CHUNKS")
    cap = int(raw) if raw else MAX_CHUNKS_DEFAULT
    if cap < 1:
        raise ValueError(f"BORING_DISTILL_MAX_CHUNKS must be >= 1, got {cap}")
    return cap


def distill_resolution() -> str:
    raw = os.environ.get("BORING_DISTILL_RESOLUTION")
    level = normalize_resolution(raw or "evidence", default="evidence")
    if raw and raw.strip().lower() not in ALLOWED_RESOLUTIONS:
        print(
            f"[distill-session] invalid BORING_DISTILL_RESOLUTION={raw!r}; using 'evidence'",
            file=sys.stderr,
        )
    return level
