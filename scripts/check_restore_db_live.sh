#!/bin/sh
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REAL_DOCKER="$(command -v docker)" || { echo "cannot measure: docker missing" >&2; exit 1; }
IMAGE="pgvector/pgvector:0.8.2-pg16@sha256:00ba258a66dac104fd5171074a0084462a64a1369d8513f3d0a634e2f24d15bc"
NAME="restore-db-check-$$"
work="$(mktemp -d)"
cleanup() { "$REAL_DOCKER" rm -f "$NAME" >/dev/null 2>&1 || true; rm -rf "$work"; }
trap cleanup EXIT
trap 'exit 1' INT TERM
fails=0
pass() { echo "ok - $1"; }
fail() { echo "FAIL: $1"; fails=$((fails + 1)); }

"$REAL_DOCKER" run -d --name "$NAME" -e POSTGRES_USER=boring -e POSTGRES_PASSWORD=boring -e POSTGRES_DB=boring "$IMAGE" >/dev/null
streak=0
tries=0
while [ "$streak" -lt 3 ]; do
    tries=$((tries + 1))
    [ "$tries" -le 90 ] || { echo "cannot measure: postgres never became ready" >&2; exit 1; }
    if "$REAL_DOCKER" exec "$NAME" psql -h 127.0.0.1 -U boring -d boring -tAc 'SELECT 1' >/dev/null 2>&1; then
        streak=$((streak + 1))
    else
        streak=0
    fi
    sleep 1
done

mkdir "$work/bin" "$work/scripts"
cat > "$work/bin/docker" <<'SHIM'
#!/bin/sh
case "$1" in
  compose)
    shift
    [ "$1" != version ] || { echo "Docker Compose version v2"; exit 0; }
    [ "$1" != --profile ] || shift 2
    verb=$1
    shift
    case "$verb" in
      stop) echo stopped > "$ENGINE_STATE" ;;
      start) echo running > "$ENGINE_STATE" ;;
      exec)
        [ "$1" != -T ] || shift
        [ "$1" = boring-postgres ] || exit 9
        shift
        case "${SHIM_BREAK_SWAP:-}:$*" in
          1:*RENAME*) exec "$REAL_DOCKER" exec -i "$PG_NAME" "$@" -c 'SELECT 1/0' ;;
        esac
        case "${SHIM_SIGNAL_AFTER_SWAP:-}:$*" in
          1:*"RENAME TO boring"*)
            rc=0
            "$REAL_DOCKER" exec -i "$PG_NAME" "$@" || rc=$?
            kill -TERM "$PPID"
            exit "$rc"
            ;;
        esac
        exec "$REAL_DOCKER" exec -i "$PG_NAME" "$@"
        ;;
      *) exit 9 ;;
    esac
    ;;
  ps) [ "$(cat "$ENGINE_STATE")" != running ] || echo fake-engine ;;
  *) exit 9 ;;
esac
SHIM
printf '#!/bin/sh\necho pgvector\n' > "$work/bin/uv"
chmod +x "$work/bin/docker" "$work/bin/uv"

in_pg() { "$REAL_DOCKER" exec -i "$NAME" "$@"; }
q() { in_pg psql -U boring -d "${2:-boring}" -v ON_ERROR_STOP=1 -qtAc "$1"; }
dump_of() { in_pg pg_dump -U boring -d "$1" -Fc; }
rows() {
    q 'SELECT count(*) FROM document' "${1:-boring}" 2>/dev/null || echo none
}
databases() { q "SELECT string_agg(datname, ' ' ORDER BY datname) FROM pg_database WHERE datname LIKE 'boring%'" postgres; }
db_from() {
    q "CREATE DATABASE src" postgres
    q "$1" src
    dump_of src > "$work/$2.dump"
    q "DROP DATABASE src" postgres
}

q "CREATE EXTENSION vector;
   CREATE TABLE a_filler AS SELECT g, md5(g::text) || md5((g * 7)::text) AS body FROM generate_series(1, 40000) g;
   CREATE TABLE document AS SELECT g AS id, md5(g::text) AS body FROM generate_series(1, 41) g;"
dump_of boring > "$work/good.dump"
head -c "$(($(wc -c < "$work/good.dump") / 2))" "$work/good.dump" > "$work/cut.dump"
: > "$work/zero.dump"
printf 'SELECT 1;\n' > "$work/text.dump"
q "CREATE ROLE gone_owner; ALTER TABLE document OWNER TO gone_owner;"
dump_of boring > "$work/norole.dump"
q "ALTER TABLE document OWNER TO boring; DROP ROLE gone_owner;"
db_from "CREATE TABLE event_log AS SELECT g FROM generate_series(1, 20000) g; CREATE TABLE document (id int, body text);" fresh
head -c "$(($(wc -c < "$work/fresh.dump") / 2))" "$work/fresh.dump" > "$work/freshcut.dump"
db_from "CREATE TABLE something_else (id int)" nodocument
db_from "CREATE TABLE document AS SELECT g AS id, 'wrong' AS body FROM generate_series(1, 3) g" wrong

restore() {
    echo "$2" > "$work/engine"
    rc=0
    out="$(printf 'y\ny\n' | PATH="$work/bin:$PATH" REAL_DOCKER="$REAL_DOCKER" PG_NAME="$NAME" ENGINE_STATE="$work/engine" \
        FILE="$1" sh "${3:-$ROOT/scripts/restore-db.sh}" 2>&1)" || rc=$?
}
reset_live() {
    for db in $(q "SELECT datname FROM pg_database WHERE datname LIKE 'boring%'" postgres); do
        q "DROP DATABASE \"$db\" WITH (FORCE)" postgres
    done
    q "CREATE DATABASE boring" postgres
    in_pg pg_restore -U boring -d boring -Fc < "$work/good.dump"
}
kept() {
    now="$(rows)"
    engine="$(cat "$work/engine")"
    if [ "$rc" != 0 ] && [ "$now" = 41 ] && [ "$engine" = "$2" ] && [ "$(databases)" = boring ]; then
        pass "$1 (engine $2): refused, 41 documents kept"
    else
        fail "$1 (engine $2): rc=$rc documents=$now engine=$engine databases='$(databases)'
$out"
    fi
    reset_live
}
verdict() {
    name=$1
    shift
    if "$@"; then
        pass "$name"
    else
        fail "$name: rc=$rc documents=$(rows) previous=$(rows boring_prev) engine=$(cat "$work/engine") databases='$(databases)'
$out"
    fi
}
said() { printf '%s\n' "$out" | grep -q -- "$1"; }

for before in running stopped; do
    restore "$work/cut.dump" "$before"
    kept "truncated dump" "$before"
done
restore "$work/zero.dump" running
kept "0-byte dump" running
restore "$work/text.dump" running
kept "not a pg_restore archive" running
restore "$work/norole.dump" running
kept "failure in the middle of a restore" running
restore "$work/freshcut.dump" running
kept "truncated dump of a store with no documents" running
restore "$work/nodocument.dump" running
kept "dump without a document table" running

restore "$work/fresh.dump" running
verdict "a whole dump with 0 documents (a new surreal install) is restored" \
    eval '[ "$rc" = 0 ] && [ "$(rows)" = 0 ] && [ "$(rows boring_prev)" = 41 ]'
verdict "both counts are shown before the swap" eval 'said "now: 41 documents" && said "backup: 0 documents"'
reset_live

restore "$work/wrong.dump" running
restore "$work/wrong.dump" running
verdict "a wrong dump restored twice keeps the original" eval '[ "$rc" != 0 ] && [ "$(rows boring_prev)" = 41 ]'
verdict "the refusal says how many documents boring_prev holds" eval 'said "boring_prev (41 documents)"'
SHIM_BREAK_SWAP=1
export SHIM_BREAK_SWAP
restore "$work/good.dump" running
unset SHIM_BREAK_SWAP
verdict "boring_prev is not dropped by a restore whose swap fails" eval '[ "$rc" != 0 ] && [ "$(rows boring_prev)" = 41 ]'
reset_live

q "INSERT INTO document SELECT g, 'later' FROM generate_series(42, 50) g"
SHIM_BREAK_SWAP=1
export SHIM_BREAK_SWAP
restore "$work/good.dump" running
unset SHIM_BREAK_SWAP
verdict "a failure between the two renames leaves the old database under its name" \
    eval '[ "$rc" != 0 ] && [ "$(rows)" = 50 ] && [ "$(databases)" = boring ]'
reset_live

SHIM_SIGNAL_AFTER_SWAP=1
export SHIM_SIGNAL_AFTER_SWAP
restore "$work/wrong.dump" running
unset SHIM_SIGNAL_AFTER_SWAP
verdict "a signal right after the rename: the message says boring was replaced" \
    eval '[ "$rc" != 0 ] && [ "$(rows)" = 3 ] && [ "$(rows boring_prev)" = 41 ] && said "WAS replaced" && ! said "was not replaced"'
reset_live

way_back() {
    line="$(printf '%s\n' "$out" | sed -n 's/^.*to go back instead: //p')"
    [ -n "$line" ] && PATH="$work/bin:$PATH" REAL_DOCKER="$REAL_DOCKER" PG_NAME="$NAME" ENGINE_STATE="$work/engine" \
        sh -c "$line" >/dev/null 2>&1
}
for turn in first second; do
    restore "$work/wrong.dump" running
    back=0
    way_back || back=$?
    verdict "the printed way back works the $turn time" eval '[ "$rc" = 0 ] && [ "$back" = 0 ] && [ "$(rows)" = 41 ]'
    sleep 1
done
reset_live

q "CREATE DATABASE boring_restore" postgres
q "CREATE TABLE document (id int)" boring_restore
restore "$work/good.dump" running
verdict "a boring_restore left by a killed run does not stop the next restore" eval '[ "$rc" = 0 ] && [ "$(rows)" = 41 ]'
reset_live

holding() {
    "$REAL_DOCKER" exec -d "$NAME" psql -U boring -d boring -c 'SELECT pg_sleep(60)'
    sleep 2
}
holding
restore "$work/good.dump" running
verdict "another connection on boring does not stop the swap" eval '[ "$rc" = 0 ] && [ "$(rows boring_prev)" = 41 ]'
reset_live

sed '/pg_terminate_backend/d' "$ROOT/scripts/restore-db.sh" > "$work/scripts/mutant.sh"
holding
restore "$work/good.dump" running "$work/scripts/mutant.sh"
verdict "mutation: without ending other connections the swap fails" eval '[ "$rc" != 0 ]'
reset_live

sed '/dropdb .*--if-exists --force boring_restore <\/dev\/null$/d' "$ROOT/scripts/restore-db.sh" > "$work/scripts/mutant.sh"
q "CREATE DATABASE boring_restore" postgres
restore "$work/good.dump" running "$work/scripts/mutant.sh"
verdict "mutation: without dropping the leftover the restore fails" eval '[ "$rc" != 0 ]'
reset_live

[ "$fails" -eq 0 ] || { echo "restore-db live check: $fails failed."; exit 1; }
echo "restore-db live check passed."
