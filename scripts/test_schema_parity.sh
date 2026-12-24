#!/bin/sh
# Schema parity: a database upgraded from the committed baseline must end up identical to one
# created from scratch.
#
# Every DB suite in this repo starts from an empty container, so "the migration was never written"
# is a defect class no test can see. It has already cost real work: `CHECK (language IN ('rust'))`
# lives inside `CREATE TABLE IF NOT EXISTS`, which never runs again once the table exists, so
# widening the literal reached new databases only. A worker hid that by hand-ALTERing the live
# database to make its own proof pass, and every gate stayed green.
#
# `data/schema/baseline.sql` is a snapshot of the schema as shipped. It is deliberately NOT
# regenerated when the schema changes — it stands for "a database already out there". Refresh it
# only when dropping support for upgrading from that far back, and say so in the commit.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BASELINE="$ROOT/data/schema/baseline.sql"
[ -f "$BASELINE" ] || { echo "✗ baseline not found: $BASELINE" >&2; exit 1; }
command -v docker >/dev/null 2>&1 || { echo "✗ docker required" >&2; exit 1; }

NAME="drudge-schema-parity-$$"
TMP="$(mktemp -d)"
cleanup() { docker rm -f "$NAME" >/dev/null 2>&1 || true; rm -rf "$TMP"; }
trap cleanup EXIT INT TERM

echo "▶ starting disposable pgvector container ($NAME) …"
docker run -d --name "$NAME" -p 127.0.0.1::5432 \
    -e POSTGRES_USER=boring -e POSTGRES_PASSWORD=boring -e POSTGRES_DB=boring \
    pgvector/pgvector:0.8.2-pg16@sha256:00ba258a66dac104fd5171074a0084462a64a1369d8513f3d0a634e2f24d15bc >/dev/null || { echo "✗ failed to start $NAME" >&2; exit 1; }

# The postgres image runs a temporary server during initdb and shuts it down before starting the
# real one, so a single pg_isready can pass against a server that is about to disappear — CI hit
# exactly that ("the database system is shutting down" one second after ready). Require the
# readiness to hold, and prove it with a real query rather than a socket probe.
ready=0
streak=0
for _ in $(seq 1 60); do
    if docker exec "$NAME" psql -U boring -d postgres -tAc 'SELECT 1' >/dev/null 2>&1; then
        streak=$((streak + 1))
        [ "$streak" -ge 3 ] && { ready=1; break; }
    else
        streak=0
    fi
    sleep 1
done
[ "$ready" = 1 ] || { echo "✗ pgvector container never became ready" >&2; exit 1; }
port="$(docker port "$NAME" 5432/tcp | cut -d: -f2)"

# Two databases in one container: cheaper than two containers, and they cannot see each other.
docker exec "$NAME" psql -U boring -d postgres -q -c 'CREATE DATABASE fresh;' >/dev/null
docker exec "$NAME" psql -U boring -d postgres -q -c 'CREATE DATABASE upgraded;' >/dev/null

# `upgraded` starts life as the shipped schema, the way a real installation does.
docker exec -i "$NAME" psql -U boring -d upgraded -q -v ON_ERROR_STOP=1 <"$BASELINE" >/dev/null

# Both databases then get the current code's initialize path. `fresh` builds from nothing;
# `upgraded` must migrate. The suites are the initialize path — running them is how this
# script avoids a second, drift-prone copy of the DDL.
run_suites() {
    db="$1"
    BORING_TEST_DATABASE_URL="postgresql://boring:boring@127.0.0.1:$port/$db" \
        sh -c 'cd "$0/drudge" && cargo test -p drudge --test store_integration --test code_index_integration -- --test-threads=1' \
        "$ROOT" >"$TMP/$db.log" 2>&1 || {
        echo "✗ initialize/suites failed against '$db' — see $TMP/$db.log" >&2
        tail -20 "$TMP/$db.log" >&2
        return 1
    }
}
echo "▶ initializing 'fresh' from nothing …"
run_suites fresh
echo "▶ initializing 'upgraded' from $BASELINE …"
run_suites upgraded

# Compare structure only. Row data differs (each suite writes its own fixtures) and is not the
# subject; `--schema-only` already excludes it.
dump() {
    # `\restrict`/`\unrestrict` carry a nonce pg_dump regenerates per run, so they differ on
    # every comparison and say nothing about the schema. Dropping those two lines is the whole
    # normalisation — everything else stays comparable, including constraint definitions.
    docker exec "$NAME" pg_dump -U boring -d "$1" --schema-only --no-owner --no-privileges \
        | sed '/^--/d; /^$/d; /^\\restrict /d; /^\\unrestrict /d' | sort
}
dump fresh >"$TMP/fresh.sql"
dump upgraded >"$TMP/upgraded.sql"

if diff -u "$TMP/fresh.sql" "$TMP/upgraded.sql" >"$TMP/diff.txt"; then
    echo "✓ schema parity — an upgraded database matches a fresh one"
    exit 0
fi

echo "✗ SCHEMA PARITY BROKEN — a database upgraded from the baseline is not what fresh code builds." >&2
echo "  Something changed the schema without a migration that repairs an existing database." >&2
echo "  (-fresh / +upgraded)" >&2
head -40 "$TMP/diff.txt" >&2
exit 1
