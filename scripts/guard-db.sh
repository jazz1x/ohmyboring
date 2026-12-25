#!/bin/sh
# drudge 통합 시험(tests/ 아래 test 대상)을 DB 와 함께 하나씩 직렬로 돈다 (C-TRUNK-CI2).
# guard.sh 3b 에서 뗀 것이다 — 로컬 guard.sh 는 이 스크립트를 그대로 부르고, CI 는 db-gate 잡이 직접 부른다.
#
# 한 번에 하나씩, --test-threads=1: 이 시험들은 한 DB 를 같이 쓴다 (병렬 `CREATE EXTENSION` 이
# Store::open 에서 "pg_extension_name_index" 로 경합한다). 대상마다 따로 불러서 빨간 하나가 뒤의 것을 가리지 않는다.
# lib/bins/doc 시험은 여기 없다 — DB 를 안 쓰므로 guard.sh 3a 가 돈다.
#
# 대상 이름은 cargo 가 아는 이름이다: tests/<name>.rs 와 tests/<name>/main.rs 둘 다 `--test <name>`.
set -eu

[ -n "${BORING_TEST_DATABASE_URL:-}" ] || { echo "guard-db.sh: BORING_TEST_DATABASE_URL is not set" >&2; exit 1; }

cd "$(dirname "$0")/../drudge"

fail=0
count=0
for path in tests/*.rs tests/*/main.rs; do
  [ -f "$path" ] || continue
  case "$path" in
    tests/*/main.rs) name="${path#tests/}"; name="${name%/main.rs}" ;;
    *) name="${path#tests/}"; name="${name%.rs}" ;;
  esac
  count=$((count + 1))
  echo "3b) cargo test --test $name (DB, --test-threads=1)…"
  cargo test --quiet --test "$name" -- --test-threads=1 || { echo "FAILED: $name"; fail=1; }
done

[ "$count" -gt 0 ] || { echo "guard-db.sh: no test targets found under drudge/tests" >&2; exit 1; }
echo "guard-db.sh: $count test targets, fail=$fail"
exit "$fail"
