#!/usr/bin/env bash
# CI only. Real compose stack on a runner, real scripts, made-up notes.
set -u
export BORING_UID="$(id -u)" BORING_GID="$(id -g)" BORING_VECTOR=on BORING_SURREAL_PASSWORD=boring
export BORING_URL=http://127.0.0.1:7700
REAL_DOCKER="$(command -v docker)"; export REAL_DOCKER
say() { echo "RESULT $*"; }
step() { echo; echo "=================== $*"; }
backend() {
  python3 - "$1" <<'PY'
import json, sys
cfg = json.load(open("boring.example.json"))
cfg["vector"] = {"backend": sys.argv[1]}
open("config/boring.json", "w").write(json.dumps(cfg))
PY
}
wait_engine() { for _ in $(seq 1 40); do curl -sf -m3 $BORING_URL/health >/dev/null 2>&1 && return 0; sleep 2; done; return 1; }
wait_surreal() { for _ in $(seq 1 60); do curl -sf -m3 http://127.0.0.1:8000/health >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }
running() { docker ps -q --filter 'name=^boring-drudge$'; }
sync_now() { curl -s -m600 -X POST $BORING_URL/sync >/dev/null; }
pq() { docker compose --profile vector exec -T boring-postgres psql -U boring -d "${2:-boring}" -Atc "$1" 2>&1; }
sq() { echo "$1" | docker exec -i boring-surreal /surreal sql --endpoint http://127.0.0.1:8000 --username root --password boring --namespace boring --database boring --json --hide-welcome 2>&1; }
note() { printf -- '---\ntitle: made up note %s\nproject: verifydemo\norigin: personal\nrelated: []\n---\n\n# made up note %s\n\nThe %s number %s is painted green and kept on the third shelf.\n' "$1" "$1" "$2" "$1" > "vault/wiki/verify-demo-$1.md"; }
found() { curl -s -m60 -X POST $BORING_URL/search -H 'content-type: application/json' -d "{\"query\":\"$1\",\"max_results\":5}" | grep -o 'verify-demo-[0-9]*\.md' | sort -u | tr '\n' ' '; }
schema() { docker compose --profile vector exec -T boring-postgres pg_dump -U boring -d "${1:-boring}" --schema-only | grep -vE '^(--|\\(un)?restrict)' | grep -v '^$'; }
rowcounts() { pq "SELECT string_agg(format('%s.%s=%s', n.nspname, c.relname, (xpath('/row/c/text()', query_to_xml(format('select count(*) c from %I.%I', n.nspname, c.relname), false, true, '')))[1]::text), ' ' ORDER BY n.nspname, c.relname) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE c.relkind='r' AND n.nspname NOT IN ('pg_catalog','information_schema')" "${1:-boring}"; }
meta() { pq "SELECT (SELECT string_agg(extname||'@'||extversion, ',' ORDER BY extname) FROM pg_extension), (SELECT string_agg(DISTINCT tableowner, ',') FROM pg_tables WHERE schemaname NOT IN ('pg_catalog','information_schema')), (SELECT string_agg(sequencename||'='||coalesce(last_value::text,'-'), ',' ORDER BY sequencename) FROM pg_sequences), (SELECT count(*) FROM pg_indexes WHERE schemaname NOT IN ('pg_catalog','information_schema')), (SELECT count(*) FROM pg_db_role_setting)" "${1:-boring}"; }
dbs() { pq "SELECT string_agg(datname, ',' ORDER BY datname) FROM pg_database WHERE datname LIKE 'boring%'" postgres; }

mkdir -p vault/raw vault/wiki "$HOME/.claude/projects" data/backups
ln -s config/boring.json boring.json

step "663: real engine on pgvector"
backend pgvector
docker compose --profile vector up -d --no-build boring-postgres boring-drudge; wait_engine; say "engine rc=$?"
for i in 1 2 3 4 5 6; do note $i lamp; done; sync_now
schema > schema.before; rowcounts > rows.before; meta > meta.before
make backup-db 2>&1 | tail -1
DUMP=$(ls -t data/backups/ohmyboring_*.dump | head -1)
note 7 kettle; sync_now
say "before restore: $(dbs) documents=$(pq 'select count(*) from document')"
printf 'y\n' | make restore-db FILE="$DUMP" >r.log 2>&1; say "restore-db with the real stack rc=$? engine=$([ -n "$(running)" ] && echo up || echo down)"; cat r.log
schema boring > schema.after; meta > meta.after
diff schema.before schema.after >/dev/null; say "schema same rc=$?"
diff schema.before schema.after | head
say "meta before: $(cat meta.before)"; say "meta after: $(cat meta.after)"
wait_engine
say "rows at backup:  $(cat rows.before)"
say "rows in restore: $(rowcounts)"

step "663: the README way back, word for word"
line=$(grep -F 'make restore-db` swaps' README.md)
echo "$line" | grep -o '`docker[^`]*`' | tr -d '`' > wayback.txt
cat wayback.txt
n=0
while IFS= read -r cmd; do
  n=$((n+1)); [ $n -gt 1 ] || continue   # first one frees boring_prev
  bash -c "$cmd" </dev/null >r.log 2>&1; say "way back [$n] rc=$? $(tail -1 r.log | cut -c1-120)"
done < wayback.txt
wait_engine; say "engine after way back health rc=$? dbs=$(dbs) documents=$(pq 'select count(*) from document')"
say "read after way back: $(found 'where is kettle number 7 kept')"
note 8 teapot; sync_now; say "write after way back: documents=$(pq 'select count(*) from document') search=$(found 'where is teapot number 8 kept')"
printf 'y\n' | make restore-db FILE="$DUMP" >r.log 2>&1; say "restore again after way back rc=$? $(dbs)"
printf '%s\n' "$(sed -n 4p wayback.txt 2>/dev/null)" >/dev/null
docker compose stop boring-drudge >/dev/null 2>&1
bash -c "$(sed -n 3p wayback.txt)" </dev/null >r.log 2>&1; say "way back a second time rc=$? $(tail -1 r.log | cut -c1-160) dbs=$(dbs)"

step "663: fresh surreal install, README backup pair then restore"
docker compose --profile vector down >/dev/null 2>&1
sudo rm -rf data/pgdata data/surrealdata data/backups; mkdir -p data/backups; rm -f vault/wiki/*.md
backend surreal
docker compose --profile vector --profile surreal up -d --no-build boring-postgres boring-surreal; wait_surreal
docker compose --profile vector up -d --no-build boring-drudge; wait_engine; say "surreal engine rc=$?"
for i in 1 2 3 4 5 6; do note $i lamp; done; sync_now
say "surreal documents=$(sq 'SELECT count() FROM document GROUP ALL;' | tr -d '\n ') pg documents=$(pq 'select count(*) from document') pg event_log=$(pq 'select count(*) from event_log') query_log=$(pq 'select count(*) from query_log')"
make backup-db 2>&1 | tail -1
DUMP=$(ls -t data/backups/ohmyboring_*.dump | head -1)
make backup-surreal PAIR="$DUMP" 2>&1 | tail -1
SURQL="${DUMP%.dump}.surql"
docker compose stop boring-drudge >/dev/null 2>&1
printf 'y\n' | make restore-db FILE="$DUMP" >r.log 2>&1; say "#663 restore-db of a surreal install's pg dump rc=$?"; cat r.log
git show "$TRUNK_SHA:scripts/restore-db.sh" > scripts/_trunk_restore_db.sh
printf 'y\n' | FILE="$DUMP" sh scripts/_trunk_restore_db.sh >r.log 2>&1; say "trunk restore-db of the same dump rc=$? event_log=$(pq 'select count(*) from event_log')"
rm scripts/_trunk_restore_db.sh

empty_surreal() {
  docker compose stop boring-drudge >/dev/null 2>&1
  docker compose --profile surreal stop boring-surreal >/dev/null 2>&1
  sudo rm -rf data/surrealdata; mkdir data/surrealdata
  docker compose --profile surreal up -d --force-recreate boring-surreal >/dev/null 2>&1; wait_surreal; sleep 3
}
mark() { sq 'SELECT VALUE state FROM vector_meta:fill;' | tr -d '\n' | cut -c1-90; }
docs() { sq 'SELECT count() FROM document GROUP ALL;' | tr -d '\n ' | cut -c1-90; }
try_engine() {
  docker compose up -d boring-drudge >/dev/null 2>&1; sleep 20
  if curl -sf -m3 $BORING_URL/health >/dev/null 2>&1; then echo STARTS; else echo "refused: $(docker compose logs --tail 40 boring-drudge 2>/dev/null | grep -o '채움 표시가[^.]*' | tail -1)"; fi
  docker compose stop boring-drudge >/dev/null 2>&1
}

step "665: good restore"
empty_surreal
make restore-surreal FILE="$SURQL" TARGET=boring-surreal >r.log 2>&1; say "good restore rc=$? mark=$(mark) docs=$(docs) engine: $(try_engine)"
step "665: a statement fails in the middle"
L=$(grep -n '^-- TABLE: edge' "$SURQL" | head -1 | cut -d: -f1)
{ head -n $((L - 2)) "$SURQL"; echo "THROW 'injected failure';"; tail -n +$((L - 1)) "$SURQL"; } > data/backups/bad.surql; cp "$DUMP" data/backups/bad.dump
empty_surreal
make restore-surreal FILE=data/backups/bad.surql TARGET=boring-surreal >r.log 2>&1; say "thrown rc=$? mark=$(mark) docs=$(docs) engine: $(try_engine)"
grep -E "FAILED|could not" r.log | cut -c1-200
say "retry without emptying: $(make restore-surreal FILE="$SURQL" TARGET=boring-surreal 2>&1 | grep -o 'REFUSED[^;]*' | cut -c1-120)"

mkdir -p shim
cat > shim/docker <<'SHIM'
#!/bin/bash
if [[ "$*" == exec*"/surreal import"* ]]; then
  if [ -n "${CUT_AT:-}" ]; then
    [ -z "${KILL_AFTER:-}" ] || { (sleep "$KILL_AFTER"; eval "$KILL_DO") & }
    { head -c "$CUT_AT"; sleep 8; cat; } | "$REAL_DOCKER" "$@"; exit
  fi
  "$REAL_DOCKER" "$@"; rc=$?
  eval "${AFTER_IMPORT:-:}"
  exit $rc
fi
exec "$REAL_DOCKER" "$@"
SHIM
chmod +x shim/docker
size=$(wc -c < "$SURQL")
step "665: the script is stopped while the dump goes in"
for signal in KILL INT; do
  for cut in $((size*30/100)) $((size*70/100)) $((size-200)) $((size-3)); do
    empty_surreal
    CUT_AT=$cut KILL_AFTER=3 KILL_DO="kill -$signal 0" PATH="$PWD/shim:$PATH" FILE="$SURQL" TARGET=boring-surreal setsid -w sh scripts/restore-surreal.sh >r.log 2>&1
    rc=$?; sleep 10
    say "$signal at byte $cut of $size: rc=$rc mark=$(mark) docs=$(docs) engine: $(try_engine)"
  done
done
step "665: the server dies while the dump goes in"
empty_surreal
CUT_AT=$((size*70/100)) KILL_AFTER=3 KILL_DO="$REAL_DOCKER kill boring-surreal >/dev/null" PATH="$PWD/shim:$PATH" make restore-surreal FILE="$SURQL" TARGET=boring-surreal >r.log 2>&1; rc=$?
docker compose --profile surreal up -d boring-surreal >/dev/null 2>&1; wait_surreal; sleep 3
say "server died mid import: rc=$rc mark=$(mark) docs=$(docs) engine: $(try_engine)"; grep -E "FAILED|could not" r.log | cut -c1-200
step "665: the import fails and the mark cannot be written"
empty_surreal
AFTER_IMPORT="$REAL_DOCKER kill boring-surreal >/dev/null" PATH="$PWD/shim:$PATH" make restore-surreal FILE=data/backups/bad.surql TARGET=boring-surreal >r.log 2>&1; rc=$?
docker compose --profile surreal up -d boring-surreal >/dev/null 2>&1; wait_surreal; sleep 3
say "mark cannot be written: rc=$rc mark=$(mark) docs=$(docs) engine: $(try_engine)"; grep -E "FAILED|could not" r.log | cut -c1-200

step "665: graph eval on the real stack"
empty_surreal
docker compose up -d boring-drudge >/dev/null 2>&1
say "note: empty store, eval gate"
make restore-surreal FILE="$SURQL" TARGET=boring-surreal >/dev/null 2>&1 || true
docker compose stop boring-drudge >/dev/null 2>&1; empty_surreal; sudo rm -rf data/pgdata
docker compose --profile vector up -d --force-recreate boring-postgres >/dev/null 2>&1; sleep 10
docker compose --profile vector up -d boring-drudge >/dev/null 2>&1; wait_engine
./scripts/eval-gate.sh >eval.log 2>&1; say "eval-gate surreal rc=$?"; grep -E "multi-hop|simple lookups|graph eval" eval.log
backend pgvector; docker compose --profile vector up -d --force-recreate boring-drudge >/dev/null 2>&1; wait_engine
./scripts/eval-gate.sh >eval.log 2>&1; say "eval-gate pgvector rc=$?"; grep -E "multi-hop|simple lookups|graph eval" eval.log
true
