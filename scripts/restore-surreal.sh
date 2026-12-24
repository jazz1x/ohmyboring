#!/bin/sh
# Import a Surreal dump into an EMPTY Surreal container.
# No default target: restore-db.sh's "latest dump into the live DB" is deliberately not copied here.
#   make restore-surreal FILE=data/backups/ohmyboring_<TS>.surql TARGET=<surreal container>
# Refuses (exit 1, nothing written) when an argument is missing, the dump has no pg pair of the same prefix,
# boring.json is unreadable, or the target namespace/database is not empty.
set -eu

FILE="${FILE:-}"
TARGET="${TARGET:-}"
SURREAL_PASSWORD="${BORING_SURREAL_PASSWORD:-boring}"

refuse() { echo "[restore-surreal] REFUSED: $1 — nothing written." >&2; exit 1; }
if [ "$TARGET" = boring-surreal ]; then
  HOW_TO_EMPTY="to empty the compose SurrealDB: docker compose --profile surreal stop boring-surreal && mv data/surrealdata data/surrealdata.old && mkdir data/surrealdata && docker compose --profile surreal up -d boring-surreal"
else
  HOW_TO_EMPTY="$TARGET is not the compose SurrealDB: start a fresh empty one in its place"
fi

[ -n "$FILE" ] || refuse "FILE (the .surql dump) is required"
[ -n "$TARGET" ] || refuse "TARGET (surreal container to import into) is required; there is no default"
[ -s "$FILE" ] || refuse "dump missing or empty: $FILE"
case "$FILE" in *.surql) ;; *) refuse "FILE must be a .surql dump: $FILE" ;; esac
case "$FILE" in /*) ;; *) FILE="$PWD/$FILE" ;; esac
cd "$(dirname "$0")/.."

PAIR="${FILE%.surql}.dump"
[ -s "$PAIR" ] || refuse "no pg pair for this dump (expected $PAIR) — a Surreal dump alone is not a restore point"

ENGINE="$(docker ps -q --filter 'name=^boring-drudge$')" || refuse "cannot tell whether boring-drudge is running"
[ -z "$ENGINE" ] || refuse "boring-drudge is running and would write while the dump goes in — stop it first: docker compose stop boring-drudge"

NSDB="$(uv run --locked python -c '
from ohmyboring import config
cfg = config.load()
if not cfg:
    raise SystemExit(1)
s = (cfg.get("vector") or {}).get("surreal") or {}
print(s.get("namespace", "boring"), s.get("database", "boring"))
')" || refuse "boring.json unreadable — namespace/database unknown"
NS="${NSDB% *}"
DB="${NSDB#* }"

SURREAL="docker exec -i $TARGET /surreal"
CONN="--endpoint http://127.0.0.1:8000 --username root --password $SURREAL_PASSWORD --namespace $NS --database $DB"

# A failing statement does not stop a Surreal import, so importing over rows would blend old and new: empty only.
# INFO FOR DB lists every table; a fresh namespace/database has none. A query that cannot be answered is "cannot measure" = refuse.
INFO="$(echo 'INFO FOR DB;' | $SURREAL sql $CONN --json --hide-welcome)" || refuse "cannot read $NS/$DB on $TARGET"
EMPTY=0
echo "$INFO" | python3 -c '
import json, sys
def tables(node):
    if isinstance(node, dict):
        if "tables" in node:
            return node["tables"]
        for v in node.values():
            t = tables(v)
            if t is not None:
                return t
    if isinstance(node, list):
        for v in node:
            t = tables(v)
            if t is not None:
                return t
    return None
t = tables(json.load(sys.stdin))
if t is None:
    sys.exit(2)
sys.exit(1 if t else 0)
' || EMPTY=$?
case "$EMPTY" in
  0) ;;
  1) refuse "$NS/$DB on $TARGET already has tables — import only into an empty fresh namespace/database; $HOW_TO_EMPTY" ;;
  *) refuse "could not read the table list of $NS/$DB on $TARGET" ;;
esac

# A dump over the server's import body limit fails only after the whole upload, with `length limit exceeded`.
# The limit is an env of the container; unset = the server's default, 4 GiB (surrealdb.com/docs/surrealdb/cli/env).
TARGET_ENV="$(docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$TARGET")" || refuse "cannot inspect $TARGET"
LIMIT="$(printf '%s\n' "$TARGET_ENV" | sed -n 's/^SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=//p')"
LIMIT="${LIMIT:-4294967296}"
BYTES="$(wc -c < "$FILE" | tr -d ' ')"
case "$LIMIT" in
  *[!0-9]*) echo "[restore-surreal] import limit of $TARGET is '$LIMIT', not plain bytes — size not checked ($BYTES bytes)." >&2 ;;
  *) [ "$BYTES" -le "$LIMIT" ] || refuse "dump is $BYTES bytes, $TARGET takes $LIMIT (start it with SURREAL_HTTP_MAX_IMPORT_BODY_SIZE above the dump, as docker-compose.yml does)" ;;
esac

tail -n 5 "$FILE" | awk '
{ line[NR] = $0 }
END {
  n = NR
  head = "-- TABLE DATA: vector_meta"
  rows = line[n] == "" && line[n-1] ~ /^INSERT .*;$/ && line[n-2] == "" && line[n-3] ~ /^-- -+$/ && line[n-4] == head
  none = line[n] == "" && line[n-1] == "" && line[n-2] ~ /^-- -+$/ && line[n-3] == head
  exit !(rows || none)
}' || refuse "dump does not end like a finished export (the vector_meta table, the last one) — cut short?"

mark_is() {
  MARK="$(echo "$1 SELECT VALUE state FROM vector_meta:fill;" | $SURREAL sql $CONN --json --hide-welcome)" || return 1
  case "$MARK" in *"$2"*) ;; *) return 1 ;; esac
}
LAST="$(tail -n 2 "$FILE" | head -n 1)"
dump_stream() {
  case "$LAST" in
    "INSERT "*)
      head -c "$((BYTES - $(tail -n 2 "$FILE" | wc -c)))" "$FILE" && tail -n 2 "$FILE" | sed 's/^INSERT /INSERT IGNORE /' ;;
    *) cat "$FILE" ;;
  esac
}

mark_is "UPSERT vector_meta:fill SET state = 'running';" '["running"]' || {
  echo "[restore-surreal] FAILED: could not mark $TARGET as unfinished, so nothing was imported; do NOT start boring-drudge on it — $HOW_TO_EMPTY" >&2
  exit 1
}

FLAGS="$(mktemp -d)"
trap 'rm -rf "$FLAGS"' EXIT
trap 'exit 1' HUP INT TERM
HALF="$TARGET may be half-filled and stays marked unfinished — discard it; $HOW_TO_EMPTY"

echo "[restore-surreal] importing $FILE into $TARGET ($NS/$DB), pg pair $PAIR ..."
{ dump_stream || : > "$FLAGS/cut"; } | $SURREAL import $CONN /dev/stdin || {
  echo "[restore-surreal] FAILED: surreal import returned an error; $HALF" >&2
  exit 1
}
[ ! -e "$FLAGS/cut" ] || { echo "[restore-surreal] FAILED: the dump could not be read to its end; $HALF" >&2; exit 1; }

case "$LAST" in
  *"id: vector_meta:fill, state: 'done'"*)
    mark_is "UPSERT vector_meta:fill SET state = 'done';" '["done"]' \
      || { echo "[restore-surreal] FAILED: imported, but could not mark it finished; $HALF" >&2; exit 1; } ;;
  *"id: vector_meta:fill,"*)
    echo "[restore-surreal] the dump was taken during an unfinished fill: the engine will not start on $TARGET." >&2 ;;
  *)
    mark_is "DELETE vector_meta:fill;" '[]' \
      || { echo "[restore-surreal] FAILED: imported, but could not lift the unfinished mark; $HALF" >&2; exit 1; } ;;
esac

# E2 (11-16, v3.3.5): export carries the chunk/claim HNSW and BM25 index definitions; INFO FOR TABLE on the
# restored db listed them. If a future version drops them, catch_up (vector_surreal.rs:2265) redefines them.
echo "[restore-surreal] done — restore $PAIR into Postgres too; the next sync visits the notes changed since it (every note: drudge link --full). Then: docker compose up -d boring-drudge"
