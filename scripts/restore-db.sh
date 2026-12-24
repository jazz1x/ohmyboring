#!/bin/sh
# Restore the ohmyboring pgvector database from a backup dump.
# Interactive by default. Stops drudge, drops/recreates the DB, restores, then starts drudge (pgvector only).
#   make restore-db                    # use latest backup
#   make restore-db FILE=path/to.dump  # use specific backup
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

BACKUP_DIR="${BORING_BACKUP_DIR:-$ROOT/data/backups}"

if docker compose version 2>&1 | grep -q "Docker Compose"; then
  COMPOSE="docker compose"
else
  COMPOSE="docker-compose"
fi

if [ -n "${FILE:-}" ]; then
  BACKUP="$FILE"
else
  BACKUP="$(ls -t "$BACKUP_DIR"/ohmyboring_*.dump 2>/dev/null | head -1)"
fi

if [ -z "$BACKUP" ] || [ ! -f "$BACKUP" ]; then
  echo "[restore] no backup found in $BACKUP_DIR"
  exit 1
fi

echo "[restore] target backup: $BACKUP"

# Validate the archive BEFORE touching the live DB. A 0-byte/partial/wrong-format
# dump (e.g. a failed pg_dump) must never reach the drop step, or a bad backup
# wipes the database with nothing to restore. `pg_restore -l` reads the archive
# TOC without restoring and fails on any non-custom-format / corrupt input.
if [ ! -s "$BACKUP" ]; then
  echo "[restore] ABORT: backup is empty (0 bytes): $BACKUP — live DB left untouched."
  exit 1
fi
echo "[restore] validating backup archive ..."
if ! $COMPOSE --profile vector exec -T boring-postgres pg_restore -l >/dev/null 2>&1 < "$BACKUP"; then
  echo "[restore] ABORT: '$BACKUP' is not a readable pg_restore custom-format archive — live DB left untouched."
  exit 1
fi

BACKEND="$(uv run --locked python -c '
from ohmyboring import config
cfg = config.load()
if not cfg:
    raise SystemExit(1)
print((cfg.get("vector") or {}).get("backend", "pgvector"))
')" || BACKEND=unknown

printf '⚠️  This will DESTROY the current ohmyboring database and replace it with the backup. Continue? [y/N] '
read ans
[ "$ans" = "y" ] || [ "$ans" = "Y" ] || { echo "aborted."; exit 0; }

echo "[restore] stopping boring-drudge ..."
$COMPOSE --profile vector stop boring-drudge || true

echo "[restore] recreating database ..."
$COMPOSE --profile vector exec -T boring-postgres dropdb -U boring --if-exists boring
$COMPOSE --profile vector exec -T boring-postgres createdb -U boring boring

echo "[restore] restoring from $BACKUP ..."
$COMPOSE --profile vector exec -T boring-postgres pg_restore -U boring -d boring -Fc < "$BACKUP"

case "$BACKEND" in
  surreal)
    echo "[restore] done — Postgres only. boring-drudge is left stopped: vector.backend=surreal, and a sync now would write on a SurrealDB that is not restored yet."
    echo "[restore] next: make restore-surreal FILE=${BACKUP%.dump}.surql TARGET=boring-surreal (into an empty SurrealDB), then docker compose up -d boring-drudge"
    ;;
  unknown)
    echo "[restore] done — boring-drudge is left stopped: boring.json could not be read, so vector.backend is unknown."
    echo "[restore] next: on surreal restore that side first (make restore-surreal), then docker compose up -d boring-drudge"
    ;;
  *)
    echo "[restore] starting boring-drudge ..."
    $COMPOSE --profile vector start boring-drudge
    echo "[restore] done — the engine will run a startup sync shortly."
    ;;
esac
