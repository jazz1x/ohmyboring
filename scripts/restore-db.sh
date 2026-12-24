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

count_of() {
  in_pg psql -U boring -d "$1" -v ON_ERROR_STOP=1 -qtAc 'SELECT count(*) FROM document' </dev/null 2>/dev/null || echo unreadable
}
has_db() {
  found="$(admin_sql -c "SELECT count(*) FROM pg_database WHERE datname = '$1'")" \
    || { echo "[restore] ABORT: cannot read the database names."; exit 1; }
  [ "$found" = 1 ]
}
ways_out() {
  echo "[restore] once checked, free the space: docker compose --profile vector exec -T boring-postgres dropdb -U boring boring_prev"
  echo "[restore] to go back instead: docker compose stop boring-drudge && docker compose --profile vector exec -T boring-postgres psql -U boring -d postgres -1 -c \"ALTER DATABASE boring RENAME TO boring_bad_\$(date +%s)\" -c 'ALTER DATABASE boring_prev RENAME TO boring'"
}

ENGINE="$(docker ps -q --filter 'name=^boring-drudge$')" || { echo "[restore] ABORT: cannot tell whether boring-drudge is running — nothing touched."; exit 1; }

if has_db boring_prev; then
  echo "[restore] ABORT: an earlier restore set a database aside and this script never deletes it — nothing touched."
  echo "[restore] boring_prev ($(count_of boring_prev) documents), boring ($(count_of boring) documents)."
  ways_out
  exit 1
fi

NEW=
HAD_LIVE=no
back_out() {
  rc=$?
  trap - EXIT
  [ "$rc" != 0 ] || exit 0
  trap '' HUP INT TERM
  name=
  if [ -n "$NEW" ]; then
    name="$(admin_sql -c "SELECT datname FROM pg_database WHERE oid = $NEW")" || name=unknown
  fi
  case "$name" in
    boring)
      echo "[restore] FAILED after the swap — the database 'boring' WAS replaced by the backup. boring-drudge is left stopped." >&2
      [ "$HAD_LIVE" = no ] || ways_out >&2
      ;;
    unknown)
      echo "[restore] FAILED — cannot read the database names, so whether 'boring' was replaced is unknown. boring-drudge is left stopped." >&2
      echo "[restore] look before starting it: docker compose --profile vector exec -T boring-postgres psql -U boring -d postgres -l" >&2
      ;;
    *)
      in_pg dropdb -U boring --if-exists --force boring_restore </dev/null || echo "[restore] could not drop boring_restore; drop it by hand." >&2
      if [ -n "$ENGINE" ]; then
        $COMPOSE --profile vector start boring-drudge || echo "[restore] could not start boring-drudge; start it by hand." >&2
      fi
      echo "[restore] FAILED — the database 'boring' was not replaced." >&2
      ;;
  esac
  exit "$rc"
}
trap back_out EXIT
trap 'exit 1' HUP INT TERM

echo "[restore] stopping boring-drudge ..."
$COMPOSE --profile vector stop boring-drudge

echo "[restore] restoring from $BACKUP into boring_restore ..."
in_pg dropdb -U boring --if-exists --force boring_restore </dev/null
in_pg createdb -U boring boring_restore </dev/null
NEW="$(admin_sql -c "SELECT oid FROM pg_database WHERE datname = 'boring_restore'")"
in_pg pg_restore -U boring -d boring_restore -Fc --exit-on-error < "$BACKUP"

DOCS="$(count_of boring_restore)"
case "$DOCS" in
  ''|*[!0-9]*) echo "[restore] ABORT: the restored backup has no readable document table."; exit 1 ;;
esac
if has_db boring; then
  HAD_LIVE=yes
  NOW="$(count_of boring)"
else
  NOW=no
fi
printf "[restore] now: %s documents · backup: %s documents. Replace 'boring' with the backup? [y/N] " "$NOW" "$DOCS"
read ans
[ "$ans" = "y" ] || [ "$ans" = "Y" ] || { echo "aborted."; exit 1; }

if [ "$HAD_LIVE" = yes ]; then
  admin_sql --single-transaction \
    -c "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname IN ('boring', 'boring_restore') AND pid <> pg_backend_pid()" \
    -c "ALTER DATABASE boring RENAME TO boring_prev" \
    -c "ALTER DATABASE boring_restore RENAME TO boring" >/dev/null
  echo "[restore] the database from before is kept as boring_prev (the disk now holds both). The next restore refuses to run until it is gone."
  ways_out
else
  admin_sql -c "ALTER DATABASE boring_restore RENAME TO boring"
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
