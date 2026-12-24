#!/usr/bin/env bash
# CI only. Throwaway stack on a runner: real scripts, real SurrealDB and Postgres, made-up notes.
set -u
export BORING_UID="$(id -u)" BORING_GID="$(id -g)" BORING_VECTOR=on BORING_SURREAL_PASSWORD=boring
export BORING_URL=http://127.0.0.1:7700
say() { echo "RESULT $*"; }
step() { echo; echo "=================== $*"; }

backend() { # surreal|pgvector
  python3 - "$1" <<'PY'
import json, sys
cfg = json.load(open("boring.example.json"))
cfg["vector"] = {"backend": sys.argv[1]}
open("config/boring.json", "w").write(json.dumps(cfg))
PY
}
wait_engine() { for _ in $(seq 1 60); do curl -sf -m3 $BORING_URL/health >/dev/null 2>&1 && return 0; sleep 3; done; return 1; }
wait_surreal() { for _ in $(seq 1 60); do curl -sf -m3 http://127.0.0.1:8000/health >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }
engine_up() { docker compose --profile vector up -d --no-build --force-recreate --no-deps boring-drudge >/dev/null 2>&1; wait_engine; }
running() { docker ps -q --filter 'name=^boring-drudge$'; }
sync_now() { curl -s -m600 -X POST $BORING_URL/sync >/dev/null; }
sq() { echo "$1" | docker exec -i boring-surreal /surreal sql --endpoint http://127.0.0.1:8000 --username root --password boring --namespace boring --database boring --json --hide-welcome 2>&1; }
pq() { docker compose --profile vector exec -T boring-postgres psql -U boring -d boring -Atc "$1" 2>&1; }
counts() {
  for t in document chunk claim_row node edge vector_meta; do printf '%s=%s ' "$t" "$(sq "SELECT count() FROM $t GROUP ALL;" | tr -d '\n ')"; done; echo
  for t in document chunk edge event_log query_log sync_state; do printf 'pg.%s=%s ' "$t" "$(pq "SELECT count(*) FROM $t")"; done; echo
}
ground() { # out-file
  uv run --locked --extra memory python - >"$1" <<'PY'
import json, sys
sys.path.insert(0, "data/eval")
import run_eval
for p in json.load(open(run_eval.PAIRS))["pairs"]:
    head, target = p.get("head") or f"eval-mh-{p['n']}-head", p.get("target") or f"eval-mh-{p['n']}-target"
    for name, fn in (("store", run_eval.ground_from_store), ("pg", run_eval.ground_from_pg)):
        g = fn(head, target)
        print(name, p["n"], g if isinstance(g, str) else f"shared={g.shared} target_older={g.target_at < g.head_at}")
PY
  cat "$1"
}

mkdir -p vault/raw vault/wiki "$HOME/.claude/projects" data/backups
backend surreal
ln -s config/boring.json boring.json

step "start stack on surreal"
docker compose --profile vector --profile surreal up -d --no-build boring-postgres boring-surreal
wait_surreal
docker compose --profile vector up -d --no-build boring-drudge
wait_engine; say "fresh surreal install engine health rc=$?"

step "661: graph eval gate on backend=surreal"
./scripts/eval-gate.sh >eval-surreal.log 2>&1; say "eval-gate surreal rc=$?"
grep -E "^pair|multi-hop|simple lookups|graph eval|Recall@|cannot" eval-surreal.log

step "661: ground per pair, engine-written SurrealDB"
cp data/eval/fixtures/eval-*.md vault/wiki/; touch -t 202001010000 vault/wiki/eval-mh-*-target.md; sync_now
ground ground-surreal.txt
say "pg documents on the surreal stack: $(pq 'SELECT count(*) FROM document')"
step "661: wrong or missing password must be a failure, not a zero"
BORING_SURREAL_PASSWORD=wrong uv run --locked --extra memory python data/eval/run_eval.py --graph >eval-bad.log 2>&1; say "graph eval with wrong surreal password rc=$?"
grep -E "^pair 1|multi-hop|graph eval" eval-bad.log
rm -f vault/wiki/eval-*.md; sync_now

step "660: follow the README backup order"
for i in 1 2 3 4 5 6; do printf -- '---\ntitle: made up note %s\nproject: verifydemo\norigin: personal\nrelated: []\n---\n\n# made up note %s\n\nThe lamp number %s is painted green and kept on the third shelf.\n' "$i" "$i" "$i" > "vault/wiki/verify-demo-$i.md"; done
sync_now
counts | tee counts-before.txt
make backup-db 2>&1 | tail -2
DUMP=$(ls -t data/backups/ohmyboring_*.dump | head -1)
make backup-surreal PAIR="$DUMP" 2>&1 | tail -3
SURQL="${DUMP%.dump}.surql"
say "pair: $(ls -l "$DUMP" "$SURQL" | awk '{print $5}' | tr '\n' ' ')"
make restore-surreal FILE="$SURQL" TARGET=boring-surreal >r.log 2>&1; say "restore-surreal with engine running rc=$?"; grep -E "REFUSED" r.log

step "660: follow the README restore order"
docker compose stop boring-drudge
printf 'y\n' | make restore-db FILE="$DUMP" 2>&1 | tail -4
say "engine after restore-db on surreal: '$(running)'"
make restore-surreal FILE="$SURQL" TARGET=boring-surreal >r.log 2>&1; say "restore-surreal into filled rc=$?"; grep -E "REFUSED" r.log
docker compose --profile surreal stop boring-surreal && mv data/surrealdata data/surrealdata.old && mkdir data/surrealdata && docker compose --profile surreal up -d boring-surreal
say "emptying command as written rc=$?"
make restore-surreal FILE="$SURQL" TARGET=boring-surreal >r.log 2>&1; say "restore-surreal right after the emptying command rc=$?"; tail -3 r.log
wait_surreal
if [ -z "$(sq 'SELECT count() FROM document GROUP ALL;' | grep '"count"')" ]; then
  make restore-surreal FILE="$SURQL" TARGET=boring-surreal >r.log 2>&1; say "restore-surreal after waiting rc=$?"; tail -3 r.log
fi
docker compose up -d boring-drudge; wait_engine; say "engine after full restore health rc=$?"
sync_now
counts | tee counts-after.txt
diff counts-before.txt counts-after.txt; say "counts differ rc=$?"
curl -s -m60 -X POST $BORING_URL/search -H 'content-type: application/json' -d '{"query":"where is lamp number 3 kept","max_results":3}' | head -c 600; echo

empty_surreal() {
  docker compose stop boring-drudge >/dev/null 2>&1
  docker compose --profile surreal stop boring-surreal >/dev/null 2>&1
  sudo rm -rf data/surrealdata; mkdir data/surrealdata
  docker compose --profile surreal up -d --force-recreate boring-surreal >/dev/null 2>&1; wait_surreal; sleep 3
}
step "660: cut dump"
empty_surreal
head -c $(($(wc -c < "$SURQL") / 2)) "$SURQL" > cut.surql; cp cut.surql data/backups/cut.surql; cp "$DUMP" data/backups/cut.dump
make restore-surreal FILE=data/backups/cut.surql TARGET=boring-surreal >r.log 2>&1; say "cut dump rc=$?"; grep -E "REFUSED|FAILED" r.log

step "660: import that fails half way"
L=$(grep -n '^-- TABLE: edge' "$SURQL" | head -1 | cut -d: -f1)
{ head -n $((L - 2)) "$SURQL"; echo "THROW 'injected failure';"; tail -n +$((L - 1)) "$SURQL"; } > data/backups/bad.surql; cp "$DUMP" data/backups/bad.dump
empty_surreal
make restore-surreal FILE=data/backups/bad.surql TARGET=boring-surreal >r.log 2>&1; say "failing statement in the middle rc=$?"; grep -E "REFUSED|FAILED|done" r.log | cut -c1-300
counts
docker compose up -d boring-drudge >/dev/null 2>&1; sleep 25
say "engine on that store: running='$(running)' health='$(curl -s -m3 $BORING_URL/health | head -c 120)'"
docker compose logs --tail 4 boring-drudge | cut -c1-260

step "660: a cut-off import (parse error: unterminated text) then engine start"
{ head -n $((L - 2)) "$SURQL"; echo "INSERT [ { id: edge:x, src: 'unterminated"; echo; printf -- '-- ------------------------------\n-- TABLE DATA: vector_meta\n-- ------------------------------\n\nINSERT [ { id: vector_meta:x } ];\n\n'; } > data/backups/bad2.surql; cp "$DUMP" data/backups/bad2.dump
empty_surreal
make restore-surreal FILE=data/backups/bad2.surql TARGET=boring-surreal >r.log 2>&1; say "broken text rc=$?"; grep -E "REFUSED|FAILED|done" r.log | cut -c1-300
counts
docker compose up -d boring-drudge >/dev/null 2>&1; sleep 25
say "engine on that store: running='$(running)' health='$(curl -s -m3 $BORING_URL/health | head -c 120)'"
docker compose logs --tail 4 boring-drudge | cut -c1-260

step "660: import cut by the server dying"
empty_surreal
( make restore-surreal FILE="$SURQL" TARGET=boring-surreal >r.log 2>&1; echo "rc=$?" >>r.log ) & IMPORTER=$!
sleep 1; docker kill boring-surreal >/dev/null; wait $IMPORTER; say "server killed during import: $(tail -1 r.log)"; grep -E "REFUSED|FAILED|done" r.log | cut -c1-300

step "661: same notes on backend=pgvector"
empty_surreal
backend pgvector
engine_up; say "engine on pgvector rc=$?"
./scripts/eval-gate.sh >eval-pg.log 2>&1; say "eval-gate pgvector rc=$?"
grep -E "^pair|multi-hop|simple lookups|graph eval|Recall@|cannot" eval-pg.log
cp data/eval/fixtures/eval-*.md vault/wiki/; touch -t 202001010000 vault/wiki/eval-mh-*-target.md; sync_now
ground ground-pg.txt
say "ground surreal vs pg (store rows):"
diff <(grep '^store' ground-surreal.txt) <(grep '^store' ground-pg.txt); say "ground differs rc=$?"
rm -f vault/wiki/eval-*.md; sync_now

step "660: restore-db on pgvector still starts the engine"
make backup-db 2>&1 | tail -1
PGDUMP=$(ls -t data/backups/ohmyboring_*.dump | head -1)
printf 'y\n' | make restore-db FILE="$PGDUMP" >r.log 2>&1; say "restore-db rc=$? engine='$(running)'"; tail -2 r.log
wait_engine
step "660: cut pg dump (restore-db.sh)"
before=$(pq 'SELECT count(*) FROM document')
head -c $(($(wc -c < "$PGDUMP") / 2)) "$PGDUMP" > data/backups/pgcut.dump
printf 'y\n' | make restore-db FILE=data/backups/pgcut.dump >r.log 2>&1; say "cut pg dump rc=$? engine='$(running)' documents $before -> $(pq 'SELECT count(*) FROM document')"; tail -5 r.log
true
