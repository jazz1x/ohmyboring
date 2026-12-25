#!/bin/sh
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

FILES="docker-compose.yml Makefile scripts/test_schema_parity.sh .github/workflows/ci.yml .github/workflows/db-tests.yml"
PIN='pgvector/pgvector:[A-Za-z0-9._-]*@sha256:[0-9a-f]\{64\}'

one_pinned_image() {
    for f in $FILES; do
        refs="$(grep -o 'pgvector/pgvector:[^ ]*' "$1/$f")" || { echo "no Postgres image in $f"; return 1; }
        echo "$refs"
    done > "$work/refs"
    if grep -v -x "$PIN" "$work/refs" >&2; then echo "an image without a digest"; return 1; fi
    [ "$(sort -u "$work/refs" | wc -l | tr -d ' ')" = 1 ] || { echo "the files name different images"; return 1; }
}

why="$(one_pinned_image "$ROOT")" || {
    echo "FAIL: $why; a moving Postgres tag swaps glibc and pgvector under the live data when the container is recreated" >&2
    exit 1
}
echo "ok - every Postgres image is the same digest"

copy() {
    rm -rf "$work/tree"
    for f in $FILES; do mkdir -p "$work/tree/$(dirname "$f")"; cp "$ROOT/$f" "$work/tree/$f"; done
}
red() {
    if one_pinned_image "$work/tree" > /dev/null 2>&1; then echo "FAIL: mutation survived: $1" >&2; exit 1; fi
    echo "ok - mutation: $1 is red"
}

copy
sed 's/@sha256:[0-9a-f]*//' "$ROOT/docker-compose.yml" > "$work/tree/docker-compose.yml"
red "a tag without a digest"
copy
sed '/pgvector\/pgvector/s/sha256:0/sha256:1/' "$ROOT/Makefile" > "$work/tree/Makefile"
red "one file on another digest"
copy
sed '/pgvector\/pgvector/d' "$ROOT/docker-compose.yml" > "$work/tree/docker-compose.yml"
red "a file that names no image"
