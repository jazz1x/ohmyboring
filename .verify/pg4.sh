#!/usr/bin/env bash
# CI only. scripts/restore-db.sh against throwaway postgres containers, failing at every place. Made-up rows.
set -u
ROOT="$PWD"
REAL_DOCKER="$(command -v docker)"
IMAGE="pgvector/pgvector:0.8.2-pg16@sha256:00ba258a66dac104fd5171074a0084462a64a1369d8513f3d0a634e2f24d15bc"
NAME=vhost-pg
work="$(mktemp -d)"
export REAL_DOCKER PG_NAME="$NAME" ENGINE_STATE="$work/engine" work
say() { echo "RESULT $*"; }
step() { echo; echo "=================== $*"; }

ready() { local n=0; for _ in $(seq 1 90); do if "$REAL_DOCKER" exec "$1" psql -h 127.0.0.1 -U boring -d postgres -tAc 'select 1' >/dev/null 2>&1; then n=$((n+1)); [ $n -ge 3 ] && return 0; else n=0; fi; sleep 1; done; return 1; }
"$REAL_DOCKER" run -d --name "$NAME" -e POSTGRES_USER=boring -e POSTGRES_PASSWORD=boring -e POSTGRES_DB=boring "$IMAGE" >/dev/null
ready "$NAME" || { say "cannot measure: postgres"; exit 1; }

mkdir "$work/bin"
cat > "$work/bin/docker" <<'SHIM'
#!/bin/bash
hit() { # phase "$joined"
  [ -n "${SHIM_AT:-}" ] && [ "${SHIM_PHASE:-before}" = "$1" ] && [[ "$2" == *$SHIM_AT* ]]
}
case "$1" in
  compose)
    shift
    [ "$1" != version ] || { echo "Docker Compose version v2"; exit 0; }
    [ "$1" != --profile ] || shift 2
    all="$*"
    verb=$1; shift
    hit before "$all" && eval "$SHIM_DO"
    case "$verb" in
      stop) [ -z "${SHIM_STOP_FAILS:-}" ] || exit 1; echo stopped > "$ENGINE_STATE"; rc=0 ;;
      start) echo running > "$ENGINE_STATE"; rc=0 ;;
      exec)
        [ "$1" != -T ] || shift
        shift
        if [ -n "${SHIM_SLOW:-}" ] && [[ "$all" == *"pg_restore -U"* ]]; then
          { head -c "$SHIM_SLOW"; sleep 6; cat; } | "$REAL_DOCKER" exec -i "$PG_NAME" "$@"; rc=$?
        else
          "$REAL_DOCKER" exec -i "$PG_NAME" "$@"; rc=$?
        fi ;;
      *) exit 9 ;;
    esac
    hit after "$all" && eval "$SHIM_DO"
    exit $rc ;;
  ps) [ -z "${SHIM_PS_FAILS:-}" ] || exit 1; [ "$(cat "$ENGINE_STATE")" != running ] || echo fake-engine ;;
  *) exit 9 ;;
esac
SHIM
printf '#!/bin/sh\necho "${CHECK_BACKEND:-pgvector}"\n' > "$work/bin/uv"
chmod +x "$work/bin/docker" "$work/bin/uv"

q() { "$REAL_DOCKER" exec -i "$NAME" psql -U boring -d "${2:-boring}" -v ON_ERROR_STOP=1 -qtAc "$1"; }
dump_of() { "$REAL_DOCKER" exec -i "$NAME" pg_dump -U boring -d "$1" -Fc; }
dbs() { q "SELECT coalesce(string_agg(datname, ',' ORDER BY datname),'') FROM pg_database WHERE datname LIKE 'boring%'" postgres; }
sig() { q "SELECT min(body)||':'||count(*) FROM document" "$1" 2>/dev/null || echo -; }
state() { echo "boring=$(sig boring) prev=$(sig boring_prev) dbs=$(dbs) engine=$(cat "$ENGINE_STATE")"; }
load() { # db tag rows
  q "DROP DATABASE IF EXISTS $1 WITH (FORCE)" postgres; q "CREATE DATABASE $1" postgres
  q "CREATE EXTENSION vector; CREATE TABLE a_filler AS SELECT g, md5(g::text)||md5((g*7)::text) body FROM generate_series(1,40000) g;
     CREATE TABLE document (id serial PRIMARY KEY, body text, v vector(3)); INSERT INTO document (body, v) SELECT '$2', '[1,2,3]' FROM generate_series(1,$3); CREATE INDEX document_body ON document (body);" "$1"
}
reset() { # orig boring(41) + older boring_prev(17)
  for d in $(q "SELECT datname FROM pg_database WHERE datname LIKE 'boring%'" postgres); do q "DROP DATABASE \"$d\" WITH (FORCE)" postgres; done
  load boring orig 41; load boring_prev older 17
}

restore() { # file [engine]; extra env comes from the caller
  echo "${2:-running}" > "$ENGINE_STATE"
  rc=0
  echo y | PATH="$work/bin:$PATH" FILE="$1" BORING_BACKUP_DIR="$work/backups" setsid -w bash -c 'sh "$0/scripts/restore-db.sh"' "$ROOT" >"$work/out" 2>&1 || rc=$?
}
said() { grep -E "FAILED|ABORT|not replaced|kept as|swapping|could not|error" "$work/out" | head -${1:-3} | cut -c1-170 | tr '\n' '|'; }
load boring dump 30; dump_of boring > "$work/good.dump"
safe() { for _ in $(seq 1 90); do q 'select 1' postgres >/dev/null 2>&1 && return 0; sleep 2; done; return 1; }

step "no room on disk, then room is freed"
"$REAL_DOCKER" rm -f "$NAME" >/dev/null
export PG_NAME=vhost-small; NAME=vhost-small; sudo mkdir -p /mnt/pgsmall; sudo mount -t tmpfs -o size=720m tmpfs /mnt/pgsmall
"$REAL_DOCKER" run -d --name "$NAME" -v /mnt/pgsmall:/var/lib/postgresql/data -e POSTGRES_USER=boring -e POSTGRES_PASSWORD=boring -e POSTGRES_DB=boring "$IMAGE" -c max_wal_size=64MB -c min_wal_size=32MB >/dev/null
ready "$NAME"
q "CREATE TABLE document (id serial PRIMARY KEY, body text); INSERT INTO document (body) SELECT repeat(md5(g::text),8) FROM generate_series(1,700000) g"
dump_of boring > "$work/big.dump"
"$REAL_DOCKER" exec "$NAME" bash -c 'dd if=/dev/zero of=/var/lib/postgresql/data/ballast bs=1M count=200 2>/dev/null; df -m /var/lib/postgresql/data | tail -1'
restore "$work/big.dump"; say "disk full: rc=$rc engine=$(cat "$ENGINE_STATE") :: $(said 5)"
say "before freeing room: documents=$(q 'select count(*) from document' 2>&1 | head -1)"
sudo rm /mnt/pgsmall/ballast
say "container before: $("$REAL_DOCKER" inspect -f "{{.State.Status}}" "$NAME")"; "$REAL_DOCKER" start "$NAME" >/dev/null; safe; say "after freeing room: documents=$(q 'select count(*) from document') dbs=$(dbs)"
say "server log: $("$REAL_DOCKER" logs "$NAME" 2>&1 | grep -E 'PANIC|terminated by signal' | head -2 | cut -c1-200 | tr '\n' '|')"
restore "$work/big.dump"; say "restore again with room: rc=$rc documents=$(q 'select count(*) from document') dbs=$(dbs) :: $(said 3)"
"$REAL_DOCKER" rm -f "$NAME" >/dev/null
true
