#!/usr/bin/env bash
set -euo pipefail
part=$1
root=$PWD
base=a3e1aa9

surreal() {
  docker rm -f surreal >/dev/null 2>&1 || true
  mkdir -p "$RUNNER_TEMP/sdb"
  docker run -d --name surreal -p 127.0.0.1:8000:8000 --user root -v "$RUNNER_TEMP/sdb:/data" \
    surrealdb/surrealdb:v3.3.5@sha256:3db515b88e79737aa828c05fbf1515748004ba57495ff89a013851cc3f1ad4b9 \
    start --user root --pass root --log warn "$1" >/dev/null
  for _ in $(seq 1 60); do
    curl -sf -m3 http://127.0.0.1:8000/health >/dev/null 2>&1 && break
    sleep 1
  done
  curl -sf -m3 http://127.0.0.1:8000/health
}

driver() {
  (cd "$1/drudge" && CARGO_TARGET_DIR="$2" cargo test --no-run --test zz_v648_diff --message-format=json) |
    python3 -c 'import json,sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("executable") and m["target"]["name"] == "zz_v648_diff":
        print(m["executable"])'
}

case $part in
diff)
  surreal memory
  git worktree add -q "$RUNNER_TEMP/old" "$base"
  cp drudge/tests/zz_v648_diff.rs "$RUNNER_TEMP/old/drudge/tests/"
  old=$(driver "$RUNNER_TEMP/old" "$RUNNER_TEMP/old-target")
  new=$(driver "$root" "$root/drudge/target")
  mkdir -p "$RUNNER_TEMP/out"
  export V648_OUT=$RUNNER_TEMP/out V648_FROM=0 V648_TO=6
  V648_MODE=seed "$old" v648_diff --ignored --exact --nocapture
  V648_MODE=query V648_TAG=old "$old" v648_diff --ignored --exact --nocapture
  V648_MODE=query V648_TAG=new-noindex "$new" v648_diff --ignored --exact --nocapture
  V648_MODE=catchup "$new" v648_diff --ignored --exact --nocapture
  V648_MODE=query V648_TAG=new-index "$new" v648_diff --ignored --exact --nocapture
  python3 ci-verify/compare.py
  echo "== entity answers in the new-index run"
  cat "$V648_OUT"/*new-index* | grep -E '^entity ' | grep -oE '"found":(true|false)|"considered_concepts":[1-9]|"co_occurring":\[\{|error [A-Za-z]+' | sort | uniq -c || true
  echo "== census"
  python3 ci-verify/census.py http://127.0.0.1:8000 v648_5 d
  ;;
scale)
  surreal rocksdb:/data/db
  V648_BIN=$(driver "$root" "$root/drudge/target")
  export V648_BIN
  V648_MODE=seed V648_FROM=0 V648_TO=1 "$V648_BIN" v648_diff --ignored --exact
  python3 ci-verify/scale.py 170000
  ;;
repeat)
  cd drudge
  suites=(--test surreal_claim_read_plans --test surreal_batch_read_plans
    --test surreal_filtered_search --test surreal_reads --test surreal_doc_reads
    --test vector_surreal_adversarial --test vector_surreal_project_tables --test vector_surreal_swap
    --test neighbors_linked_integration)
  cargo test --no-run "${suites[@]}"
  green=0
  for i in $(seq 1 20); do
    surreal memory >/dev/null
    if cargo test --no-fail-fast "${suites[@]}" -- --ignored --test-threads=1 >run.log 2>&1; then
      green=$((green + 1))
      echo "run $i green"
    else
      echo "run $i RED"
    fi
    echo "run $i: ok $(grep -cE '\.\.\. ok$' run.log) failed: $(grep -E '\.\.\. FAILED$' run.log | awk '{print $2}' | tr '\n' ' ')"
  done
  echo "green $green/20"
  ;;
mutdiff)
  surreal memory
  git worktree add -q "$RUNNER_TEMP/old" "$base"
  cp drudge/tests/zz_v648_diff.rs "$RUNNER_TEMP/old/drudge/tests/"
  old=$(driver "$RUNNER_TEMP/old" "$RUNNER_TEMP/old-target")
  mkdir -p "$RUNNER_TEMP/out"
  export V648_OUT=$RUNNER_TEMP/out V648_FROM=0 V648_TO=6
  V648_MODE=seed "$old" v648_diff --ignored --exact
  V648_MODE=query V648_TAG=old "$old" v648_diff --ignored --exact
  python3 ci-verify/mutdiff.py
  ;;
mutorigin)
  surreal memory
  python3 - <<'EOF'
import pathlib
import sys

sys.path.insert(0, "ci-verify")
from mutate import M648

for name, path, old, new in M648:
    if name == "declared keeps no origin":
        file = pathlib.Path(path)
        assert old in file.read_text()
        file.write_text(file.read_text().replace(old, new))
EOF
  git diff --stat
  cd drudge
  cargo test --no-fail-fast --test surreal_reads --test surreal_claim_read_plans --test hermes_memory_parity \
    --test hook_parity --test advice_write_parity -- --ignored --test-threads=1 2>&1 |
    grep -E "^test |test result|panicked|Running" || true
  ;;
mutate653)
  surreal memory
  python3 ci-verify/mutate.py 653
  ;;
mutate655)
  surreal memory
  python3 ci-verify/mutate.py 655
  ;;
cause)
  export PGPASSWORD=boring
  psql -h 127.0.0.1 -U boring -d boring -v ON_ERROR_STOP=1 -f ci-verify/cause.sql
  ;;
esac
