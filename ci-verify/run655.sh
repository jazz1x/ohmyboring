#!/usr/bin/env bash
set -euo pipefail
part=$1
root=$PWD
base=a3e1aa9
head=e7e5f8b74ca962b8e31e36930b509c97b7e8d621
new_tree=$RUNNER_TEMP/new
git worktree add -q "$new_tree" "$head"
git -C "$new_tree" log --oneline -1

source <(sed -n '/^surreal() {/,/^}/p;/^driver() {/,/^}/p' "$root/ci-verify/run.sh")

info() {
  curl -s -u root:root -H 'Accept: application/json' -H "surreal-ns: $1" -H 'surreal-db: d' \
    --data-binary "$2" http://127.0.0.1:8000/sql
  echo
}

case $part in
priors)
  surreal memory
  git worktree add -q "$RUNNER_TEMP/old" "$base"
  for tree in "$RUNNER_TEMP/old" "$new_tree"; do
    cp drudge/tests/zz_v648_diff.rs "$tree/drudge/tests/"
    python3 ci-verify/priors.py "$tree/drudge/tests/zz_v648_diff.rs"
  done
  old=$(driver "$RUNNER_TEMP/old" "$RUNNER_TEMP/old-target")
  new=$(driver "$new_tree" "$new_tree/drudge/target")
  mkdir -p "$RUNNER_TEMP/out"
  export V648_OUT=$RUNNER_TEMP/out V648_FROM=0 V648_TO=6
  V648_MODE=seed "$old" v648_diff --ignored --exact
  V648_MODE=query V648_TAG=old "$old" v648_diff --ignored --exact
  V648_MODE=query V648_TAG=new-noindex "$new" v648_diff --ignored --exact
  V648_MODE=catchup "$new" v648_diff --ignored --exact
  echo "== filled store: claim index after catch_up"
  for i in 0 5; do info "v648_$i" "INFO FOR INDEX claim_row_kind ON claim_row;"; done
  V648_MODE=query V648_TAG=new-index "$new" v648_diff --ignored --exact
  python3 ci-verify/compare.py
  echo "== priors lines"
  for f in "$V648_OUT"/new-index_*.txt; do
    grep '^priors ' "$f" | awk '{split($3,n,"=");split($4,w,"=");l++;r+=n[2];s+=w[2]} END {print "lines",l,"rows",r,"with prior",s}'
  done
  grep -E '^priors /v/wiki/prior-' "$V648_OUT/new-index_0.txt" | cut -c1-90
  echo "== new store: catch_up twice"
  V648_FROM=9 V648_TO=10 V648_MODE=catchup "$new" v648_diff --ignored --exact
  V648_FROM=9 V648_TO=10 V648_MODE=catchup "$new" v648_diff --ignored --exact
  info v648_9 "INFO FOR INDEX claim_row_kind ON claim_row;"
  info v648_9 "INFO FOR DB;" | head -c 1500
  ;;
newstore)
  surreal memory
  cp drudge/tests/zz_v648_diff.rs "$new_tree/drudge/tests/"
  new=$(driver "$new_tree" "$new_tree/drudge/target")
  mkdir -p "$RUNNER_TEMP/out"
  export V648_OUT=$RUNNER_TEMP/out
  info v648_9 "DEFINE NAMESPACE v648_9; USE NS v648_9; DEFINE DATABASE d;"
  for n in first second; do
    echo "== empty database, $n catch_up"
    V648_FROM=9 V648_TO=10 V648_MODE=catchup "$new" v648_diff --ignored --exact | grep "test result"
    info v648_9 "INFO FOR INDEX claim_row_kind ON claim_row;"
    info v648_9 "INFO FOR DB;" | grep -oE '"code_[a-z_]+"|"claim_row"' | sort -u | tr '\n' ' '
    echo
  done
  echo "== filled from an empty pg, then catch_up"
  V648_FROM=6 V648_TO=7 V648_MODE=seed "$new" v648_diff --ignored --exact | grep "test result"
  V648_FROM=6 V648_TO=7 V648_MODE=catchup "$new" v648_diff --ignored --exact | grep "test result"
  info v648_6 "INFO FOR INDEX claim_row_kind ON claim_row;"
  info v648_6 "INFO FOR DB;" | grep -oE '"code_[a-z_]+"' | sort -u | tr '\n' ' '
  echo
  ;;
repeat)
  cd "$new_tree/drudge"
  suites=(--test surreal_batch_read_plans --test surreal_claim_read_plans --test surreal_reads
    --test code_index_surreal)
  cargo test --no-run "${suites[@]}"
  green=0
  for i in $(seq 1 20); do
    surreal memory >/dev/null
    if cargo test --no-fail-fast "${suites[@]}" -- --ignored --test-threads=1 >run.log 2>&1; then
      green=$((green + 1))
      echo "run $i green"
    else
      echo "run $i RED"
      grep -E "panicked at" -A3 run.log | head -20
    fi
    echo "run $i: ok $(grep -cE '\.\.\. ok$' run.log) failed: $(grep -E '\.\.\. FAILED$' run.log | awk '{print $2}' | tr '\n' ' ')"
    if [ "$i" = 1 ]; then grep -E '^test .*(recurrences_leave|claim_priors|declared_claims|catch_up|walk_no_table)' run.log; fi
  done
  echo "green $green/20"
  ;;
esac
