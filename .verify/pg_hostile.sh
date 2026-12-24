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
load boring dump 30; dump_of boring > "$work/good.dump"

restore() { # file [engine]; extra env comes from the caller
  echo "${2:-running}" > "$ENGINE_STATE"
  rc=0
  echo y | PATH="$work/bin:$PATH" FILE="$1" BORING_BACKUP_DIR="$work/backups" setsid -w bash -c 'sh "$0/scripts/restore-db.sh"' "$ROOT" >"$work/out" 2>&1 || rc=$?
}
said() { grep -E "FAILED|ABORT|not replaced|kept as|swapping|could not|error" "$work/out" | head -${1:-3} | cut -c1-170 | tr '\n' '|'; }

step "bad inputs"
reset
size=$(wc -c < "$work/good.dump")
for pct in 1 10 25 50 75 90 99; do head -c $((size*pct/100)) "$work/good.dump" > "$work/cut$pct.dump"; restore "$work/cut$pct.dump"; say "cut at $pct%: rc=$rc $(state)"; done
: > "$work/zero.dump"; restore "$work/zero.dump"; say "0 bytes: rc=$rc $(state)"
"$REAL_DOCKER" exec "$NAME" pg_dump -U boring -d boring -Fp > "$work/plain.dump"; restore "$work/plain.dump"; say "plain sql: rc=$rc $(state)"
"$REAL_DOCKER" exec "$NAME" pg_dump -U boring -d boring -Ft > "$work/tar.dump"; restore "$work/tar.dump"; say "tar format: rc=$rc $(state) :: $(said)"
gzip -c "$work/good.dump" > "$work/gz.dump"; restore "$work/gz.dump"; say "gzipped: rc=$rc $(state)"
q "CREATE DATABASE nod" postgres; q "CREATE TABLE document (id int)" nod; dump_of nod > "$work/nodocs.dump"; q "DROP DATABASE nod" postgres
restore "$work/nodocs.dump"; say "0 documents: rc=$rc $(state) :: $(said)"
q "CREATE DATABASE other" postgres; q "CREATE TABLE document (id int)" other; q "INSERT INTO document VALUES (1)" other; dump_of other > "$work/other.dump"; q "DROP DATABASE other" postgres

step "cut the dump at every offset (small dump, pg_restore with the script's flags)"
q "DROP DATABASE IF EXISTS small" postgres; q "CREATE DATABASE small" postgres
q "CREATE TABLE document (id serial PRIMARY KEY, body text); INSERT INTO document (body) SELECT md5(g::text) FROM generate_series(1,60) g; CREATE TABLE zz_last (id int, body text); INSERT INTO zz_last SELECT g, md5(g::text) FROM generate_series(1,60) g; CREATE INDEX zz_i ON zz_last(body);" small
dump_of small > "$work/small.dump"
"$REAL_DOCKER" cp "$work/small.dump" "$NAME:/tmp/small.dump"
"$REAL_DOCKER" exec "$NAME" bash -c '
  sig="SELECT (SELECT count(*) FROM document)||\",\"||(SELECT count(*) FROM zz_last)||\",\"||(SELECT count(*) FROM pg_indexes WHERE schemaname=\x27public\x27)||\",\"||(SELECT last_value FROM document_id_seq)"
  sig=${sig//\"/\x27}
  size=$(wc -c < /tmp/small.dump); full=; ok=0; bad=0; tried=0
  dropdb -U boring --if-exists w; createdb -U boring w; pg_restore -U boring -d w -Fc --exit-on-error < /tmp/small.dump; full=$(psql -U boring -d w -tAc "$sig")
  dirty=1
  for off in $(seq 1 $((size-1))); do
    [ $dirty = 0 ] || { dropdb -U boring --if-exists w; createdb -U boring w; }
    tried=$((tried+1))
    if head -c $off /tmp/small.dump | pg_restore -U boring -d w -Fc --exit-on-error >/dev/null 2>&1; then
      got=$(psql -U boring -d w -tAc "$sig" 2>&1)
      if [ "$got" = "$full" ]; then ok=$((ok+1)); else bad=$((bad+1)); echo "SILENT-LOSS off=$off size=$size got=$got full=$full"; fi
    fi
    dirty=$(psql -U boring -d w -tAc "SELECT CASE WHEN count(*)>0 THEN 1 ELSE 0 END FROM pg_class c JOIN pg_namespace n ON n.oid=relnamespace WHERE nspname=\x27public\x27")
  done
  echo "RESULT every offset: size=$size tried=$tried exit0_and_complete=$ok exit0_but_different=$bad full=$full"
' 2>&1 | grep -E "RESULT|SILENT" | head -20

step "kill / Ctrl-C / TERM / HUP at each place"
for at in "stop boring-drudge" "createdb" "pg_restore -U" "FROM document" "FROM pg_database" "boring_prev" "RENAME"; do
  for phase in before after; do
    for signal in KILL INT TERM HUP; do
      reset
      SHIM_AT="$at" SHIM_PHASE=$phase SHIM_DO="kill -$signal 0" restore "$work/good.dump"
      say "$signal $phase [$at]: rc=$rc $(state) scratch=$(sig boring_restore) :: $(said 2)"
    done
  done
done

step "signal while pg_restore is running (slow input)"
for signal in KILL INT TERM HUP; do
  reset
  SHIM_SLOW=4000 SHIM_AT="pg_restore -U" SHIM_DO="(sleep 3; kill -$signal 0) &" restore "$work/good.dump"
  sleep 8
  say "$signal during restore: rc=$rc $(state) scratch=$(sig boring_restore) :: $(said 2)"
done

step "connection cut during restore"
reset
( sleep 3; q "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname='boring_restore'" postgres >/dev/null ) &
SHIM_SLOW=4000 restore "$work/good.dump"; wait
say "backend terminated: rc=$rc $(state) scratch=$(sig boring_restore) :: $(said)"
reset
( sleep 3; "$REAL_DOCKER" restart -t 1 "$NAME" >/dev/null ) &
SHIM_SLOW=4000 restore "$work/good.dump"; wait; ready "$NAME"
say "postgres restarted: rc=$rc $(state) scratch=$(sig boring_restore) :: $(said)"

step "leftovers, other connections, engine"
reset; load boring_restore junk 5; restore "$work/good.dump"; say "scratch db already there: rc=$rc $(state)"
reset; "$REAL_DOCKER" exec -d "$NAME" psql -U boring -d boring -c "SELECT pg_sleep(40)"; "$REAL_DOCKER" exec -d "$NAME" psql -U boring -d boring_prev -c "SELECT pg_sleep(40)"; sleep 1
restore "$work/good.dump"; say "sessions on boring and boring_prev: rc=$rc $(state)"
for i in 1 2 3 4 5; do
  reset
  "$REAL_DOCKER" exec -d "$NAME" bash -c 'end=$((SECONDS+12)); while [ $SECONDS -lt $end ]; do for j in 1 2 3 4 5 6 7 8; do psql -U boring -d boring -c "select pg_sleep(0.3)" >/dev/null 2>&1 & done; sleep 0.02; done'
  sleep 1; restore "$work/good.dump"; say "client reconnecting to boring ($i): rc=$rc $(state) :: $(said 2)"; sleep 12
done
reset; SHIM_STOP_FAILS=1 restore "$work/good.dump"; say "engine will not stop: rc=$rc $(state) :: $(said)"
reset; SHIM_PS_FAILS=1 restore "$work/good.dump"; say "docker ps fails: rc=$rc $(state) :: $(said)"
reset; restore "$work/cut50.dump" stopped; say "cut, engine was stopped: rc=$rc $(state)"
reset; CHECK_BACKEND=surreal restore "$work/cut50.dump" running; say "cut, surreal, engine was running: rc=$rc $(state)"
reset; CHECK_BACKEND=surreal restore "$work/good.dump" running; say "good, surreal: rc=$rc $(state)"

step "two successful restores of a wrong dump"
reset
restore "$work/other.dump"; say "wrong dump once: rc=$rc $(state)"
cp "$work/out" "$work/out1"
restore "$work/other.dump"; say "wrong dump twice: rc=$rc $(state)"
echo "--- everything the script printed on the second run"; cat "$work/out"

step "a much smaller dump"
reset; load boring orig 50000; restore "$work/good.dump"; say "50000 -> 30: rc=$rc $(state)"; cat "$work/out"

step "database-level settings"
reset
q "CREATE ROLE reader LOGIN; ALTER DATABASE boring SET work_mem='7MB'; ALTER DATABASE boring SET search_path=public,pg_catalog; COMMENT ON DATABASE boring IS 'mine'; REVOKE CONNECT ON DATABASE boring FROM PUBLIC; GRANT CONNECT ON DATABASE boring TO reader; ALTER DATABASE boring CONNECTION LIMIT 33" postgres
meta() { q "SELECT d.datname, pg_get_userbyid(d.datdba), pg_encoding_to_char(d.encoding), d.datcollate, d.datconnlimit, coalesce(d.datacl::text,'-'), coalesce(shobj_description(d.oid,'pg_database'),'-'), coalesce((SELECT setconfig::text FROM pg_db_role_setting s WHERE s.setdatabase=d.oid AND setrole=0),'-') FROM pg_database d WHERE datname IN ('boring','boring_prev') ORDER BY datname" postgres; }
echo "before:"; meta
dump_of boring > "$work/settings.dump"; restore "$work/settings.dump"; say "settings restore rc=$rc"; echo "after:"; meta

step "no room on disk"
"$REAL_DOCKER" rm -f "$NAME" >/dev/null
export PG_NAME=vhost-small; NAME=vhost-small
"$REAL_DOCKER" run -d --name "$NAME" --tmpfs /var/lib/postgresql/data:size=420m -e POSTGRES_USER=boring -e POSTGRES_PASSWORD=boring -e POSTGRES_DB=boring "$IMAGE" -c max_wal_size=64MB -c min_wal_size=32MB >/dev/null
ready "$NAME"
q "CREATE TABLE document (id serial PRIMARY KEY, body text); INSERT INTO document (body) SELECT repeat(md5(g::text),8) FROM generate_series(1,700000) g"
dump_of boring > "$work/big.dump"
"$REAL_DOCKER" exec "$NAME" df -m /var/lib/postgresql/data | tail -1
restore "$work/big.dump"; say "disk full: rc=$rc documents=$(q 'select count(*) from document') dbs=$(dbs) engine=$(cat "$ENGINE_STATE") :: $(said 4)"
"$REAL_DOCKER" rm -f "$NAME" >/dev/null
true
