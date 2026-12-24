#!/bin/sh
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

has_init() {
    awk '
        /^  [A-Za-z0-9_-]+:/ { inside = ($1 == "boring-postgres:"); seen += inside }
        inside && /^    init: true *$/ { found = 1 }
        END { exit !(seen == 1 && found) }
    ' "$1"
}

has_init "$ROOT/docker-compose.yml" || {
    echo "FAIL: boring-postgres needs 'init: true' in docker-compose.yml; without it an orphaned health check that exits 2 makes Postgres restart every session" >&2
    exit 1
}
echo "ok - boring-postgres runs under an init process"

sed '/^    init: true *$/d' "$ROOT/docker-compose.yml" > "$work/without.yml"
if has_init "$work/without.yml"; then echo "FAIL: mutation survived: init removed" >&2; exit 1; fi
echo "ok - mutation: without init the check is red"

sed 's/^  boring-postgres:/  other-postgres:/' "$ROOT/docker-compose.yml" > "$work/renamed.yml"
if has_init "$work/renamed.yml"; then echo "FAIL: mutation survived: service renamed" >&2; exit 1; fi
echo "ok - mutation: a missing service is red, not a pass"
