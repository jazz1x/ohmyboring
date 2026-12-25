#!/bin/sh
# Restore the ohmyboring pgvector database from a backup dump.
# Interactive by default. Stops drudge, restores into boring_restore, swaps it in, then starts drudge (pgvector only).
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

printf '⚠️  This will replace the current ohmyboring database with the backup (needs disk room for a second copy). Continue? [y/N] '
read ans
[ "$ans" = "y" ] || [ "$ans" = "Y" ] || { echo "aborted."; exit 0; }

in_pg() { $COMPOSE --profile vector exec -T boring-postgres "$@"; }
admin_sql() { in_pg psql -U boring -d postgres -v ON_ERROR_STOP=1 -qtA "$@" </dev/null; }

ENGINE="$(docker ps -q --filter 'name=^boring-drudge$')" || { echo "[restore] ABORT: cannot tell whether boring-drudge is running — nothing touched."; exit 1; }
SWAPPED=no

back_out() {
  rc=$?
  trap - EXIT
  [ "$SWAPPED" = no ] && [ "$rc" != 0 ] || exit "$rc"
  in_pg dropdb -U boring --if-exists --force boring_restore </dev/null || echo "[restore] could not drop boring_restore; drop it by hand." >&2
  if [ -n "$ENGINE" ]; then
    $COMPOSE --profile vector start boring-drudge || echo "[restore] could not start boring-drudge; start it by hand." >&2
  fi
  echo "[restore] FAILED — the database 'boring' was not replaced." >&2
  exit "$rc"
}
trap back_out EXIT
trap 'exit 1' HUP INT TERM

echo "[restore] stopping boring-drudge ..."
$COMPOSE --profile vector stop boring-drudge

echo "[restore] restoring from $BACKUP into boring_restore ..."
in_pg dropdb -U boring --if-exists --force boring_restore </dev/null
in_pg createdb -U boring boring_restore </dev/null
in_pg pg_restore -U boring -d boring_restore -Fc --exit-on-error < "$BACKUP"

DOCS="$(in_pg psql -U boring -d boring_restore -v ON_ERROR_STOP=1 -qtAc 'SELECT count(*) FROM document' </dev/null)"
case "$DOCS" in
  ''|0|*[!0-9]*) echo "[restore] ABORT: the restored backup holds no documents (count: '$DOCS')."; exit 1 ;;
esac

echo "[restore] swapping in $DOCS documents ..."
if [ "$(admin_sql -c "SELECT count(*) FROM pg_database WHERE datname = 'boring'")" = 1 ]; then
  in_pg dropdb -U boring --if-exists --force boring_prev </dev/null
  admin_sql --single-transaction \
    -c "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname IN ('boring', 'boring_restore') AND pid <> pg_backend_pid()" \
    -c "ALTER DATABASE boring RENAME TO boring_prev" \
    -c "ALTER DATABASE boring_restore RENAME TO boring" >/dev/null
  SWAPPED=yes
  echo "[restore] the database from before is kept as boring_prev (the disk now holds both). The next restore replaces it."
  echo "[restore] once checked, free the space: docker compose --profile vector exec -T boring-postgres dropdb -U boring boring_prev"
  echo "[restore] to go back instead: docker compose stop boring-drudge && docker compose --profile vector exec -T boring-postgres psql -U boring -d postgres -1 -c 'ALTER DATABASE boring RENAME TO boring_bad' -c 'ALTER DATABASE boring_prev RENAME TO boring'"
else
  admin_sql -c "ALTER DATABASE boring_restore RENAME TO boring"
  SWAPPED=yes
fi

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
