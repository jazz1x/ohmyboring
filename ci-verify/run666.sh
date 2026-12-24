#!/usr/bin/env bash
set -euo pipefail
part=$1
root=$PWD
base=8dd8b5e

surreal() {
  docker rm -f surreal >/dev/null 2>&1 || true
  docker run -d --name surreal -p 127.0.0.1:8000:8000 --user root --tmpfs /data \
    surrealdb/surrealdb:v3.3.5@sha256:3db515b88e79737aa828c05fbf1515748004ba57495ff89a013851cc3f1ad4b9 \
    start --user root --pass root --log warn rocksdb:/data/db >/dev/null
  for _ in $(seq 1 60); do
    curl -sf -m3 http://127.0.0.1:8000/health >/dev/null 2>&1 && break
    sleep 1
  done
}

case $part in
diff)
  git worktree add -q "$RUNNER_TEMP/old" "$base"
  cp drudge/tests/zz_v666.rs "$RUNNER_TEMP/old/drudge/tests/"
  export V666_OUT=$RUNNER_TEMP/out
  mkdir -p "$V666_OUT"
  for tag in old new; do
    tree=$root
    [ "$tag" = old ] && tree=$RUNNER_TEMP/old
    surreal
    echo "#### $tag"
    (cd "$tree/drudge" && V666_TAG=$tag cargo test --test zz_v666 -- --ignored --nocapture)
  done
  python3 ci-verify/v666.py compare
  ;;
mutate)
  surreal
  python3 ci-verify/v666.py mutate
  ;;
repeat)
  cargo test --manifest-path drudge/Cargo.toml --no-run --test code_index_surreal
  green=0
  for i in $(seq 1 20); do
    surreal
    if cargo test --manifest-path drudge/Cargo.toml --no-fail-fast --test code_index_surreal -- --ignored --test-threads=1 --nocapture >run.log 2>&1; then
      green=$((green + 1))
      echo "run $i green"
    else
      echo "run $i RED"
      grep -E "panicked at" -A3 run.log | head -20
    fi
    grep -E "index status around" run.log || true
    if [ "$i" = 1 ]; then grep -E "^test |with no source index|WITH INDEX|Iterate|IndexScan|TableScan" run.log | cut -c1-600; fi
  done
  echo "green $green/20"
  ;;
esac
