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

mkdir "$work/bin"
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
q "CREATE DATABASE empty_src" postgres
q "CREATE TABLE document (id int)" empty_src
dump_of empty_src > "$work/nodocs.dump"
q "DROP DATABASE empty_src" postgres

restore() {
    echo "$2" > "$work/engine"
    rc=0
    out="$(echo y | PATH="$work/bin:$PATH" REAL_DOCKER="$REAL_DOCKER" PG_NAME="$NAME" ENGINE_STATE="$work/engine" \
        FILE="$1" sh "$ROOT/scripts/restore-db.sh" 2>&1)" || rc=$?
}
kept() {
    now="$(rows)"
    engine="$(cat "$work/engine")"
    if [ "$rc" != 0 ] && [ "$now" = 41 ] && [ "$engine" = "$2" ] && [ "$(databases)" = boring ]; then
        pass "$1 (engine $2): refused, 41 documents kept"
    else
        fail "$1 (engine $2): rc=$rc documents=$now engine=$engine databases='$(databases)'
$out"
        reset_live
    fi
}
reset_live() {
    q "DROP DATABASE IF EXISTS boring WITH (FORCE)" postgres
    q "DROP DATABASE IF EXISTS boring_prev WITH (FORCE)" postgres
    q "DROP DATABASE IF EXISTS boring_restore WITH (FORCE)" postgres
    q "CREATE DATABASE boring" postgres
    in_pg pg_restore -U boring -d boring -Fc < "$work/good.dump"
}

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
restore "$work/nodocs.dump" running
kept "dump with 0 documents" running

q "INSERT INTO document SELECT g, 'later' FROM generate_series(42, 50) g"
SHIM_BREAK_SWAP=1
export SHIM_BREAK_SWAP
restore "$work/good.dump" running
unset SHIM_BREAK_SWAP
if [ "$rc" != 0 ] && [ "$(rows)" = 50 ] && [ "$(databases)" = boring ]; then
    pass "a failure between the two renames leaves the old database under its name"
else
    fail "broken swap: rc=$rc documents=$(rows) databases='$(databases)'
$out"
    reset_live
    q "INSERT INTO document SELECT g, 'later' FROM generate_series(42, 50) g"
fi

restore "$work/good.dump" running
if [ "$rc" = 0 ] && [ "$(rows)" = 41 ] && [ "$(rows boring_prev)" = 50 ] && [ "$(cat "$work/engine")" = running ]; then
    pass "a good dump: swapped in, the old database kept as boring_prev, engine running"
else
    fail "good dump: rc=$rc documents=$(rows) previous=$(rows boring_prev) engine=$(cat "$work/engine")
$out"
fi
restore "$work/cut.dump" running
if [ "$rc" != 0 ] && [ "$(rows)" = 41 ] && [ "$(rows boring_prev)" = 50 ]; then
    pass "a failed second restore keeps boring_prev too"
else
    fail "failed second restore: rc=$rc documents=$(rows) previous=$(rows boring_prev)
$out"
fi
restore "$work/good.dump" running
if [ "$rc" = 0 ] && [ "$(rows)" = 41 ] && [ "$(rows boring_prev)" = 41 ] && [ "$(databases)" = "boring boring_prev" ]; then
    pass "a second good restore replaces boring_prev"
else
    fail "second restore: rc=$rc documents=$(rows) previous=$(rows boring_prev) databases='$(databases)'
$out"
fi

q "INSERT INTO document VALUES (99, 'only in boring_prev')" boring_prev
in_pg psql -U boring -d postgres -v ON_ERROR_STOP=1 -q -1 -c 'ALTER DATABASE boring RENAME TO boring_bad' -c 'ALTER DATABASE boring_prev RENAME TO boring'
if [ "$(rows)" = 42 ] && [ "$(rows boring_bad)" = 41 ]; then
    pass "the printed way back returns the database from before"
else
    fail "way back: documents=$(rows) set aside=$(rows boring_bad) databases='$(databases)'"
fi

[ "$fails" -eq 0 ] || { echo "restore-db live check: $fails failed."; exit 1; }
echo "restore-db live check passed."
