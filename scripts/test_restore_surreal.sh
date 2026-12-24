#!/bin/sh
# restore-surreal.sh must refuse a dump the target server cannot take BEFORE it uploads anything, and
# docker-compose.yml must give boring-surreal a limit above the server's 4 GiB default (a 28k-note
# dump is 4.9 GB). Offline: stub `docker` and `uv`; the stub records every docker call.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fails=0
pass() { echo "ok - $1"; }
fail() { echo "FAIL: $1"; fails=$((fails + 1)); }

mkdir -p "$work/bin" "$work/scripts"
: > "$work/pyproject.toml"
cat > "$work/bin/docker" <<'STUB'
#!/bin/sh
echo "$*" >> "$STUB_LOG"
case "$*" in
  inspect*) [ "${STUB_ENV:-}" != unreadable ] || exit 1; printf 'PATH=/bin\n%s\n' "${STUB_ENV:-}" ;;
  ps\ *) [ "${STUB_ENGINE:-}" != unreadable ] || exit 1; printf '%s' "${STUB_ENGINE:-}" ;;
  *" sql "*) in="$(cat)"; echo "$in" >> "$STUB_LOG.sql"; case "$in" in *"state = 'done'"*) echo '[["done"]]' ;; DELETE*) echo '[[]]' ;; *UPSERT*) echo "${STUB_MARK-[[\"running\"]]}" ;; *) printf '[{"tables": {%s}}]\n' "${STUB_TABLES:-}" ;; esac ;;
  *" export "*) echo "-- dump" ;;
  *" import "*) head -c 1048576 > "$STUB_LOG.received"; cat >/dev/null; exit "${STUB_IMPORT_RC:-0}" ;;
esac
STUB
printf '#!/bin/sh\n[ -f pyproject.toml ] || exit 1\necho "boring boring"\n' > "$work/bin/uv"
chmod +x "$work/bin/docker" "$work/bin/uv"
printf 'pg' > "$work/d.dump"
finished() { # a dump that ends the way `surreal export` leaves vector_meta, the last table
    printf '\n\n-- TABLE DATA: vector_meta\n-- ------------------------------\n\nINSERT [ { id: vector_meta:claim }, { id: vector_meta:fill, state: '\''done'\'' } ];\n\n'
}
sent() { sed 's/^INSERT \[ { id: vector_meta:claim/INSERT IGNORE [ { id: vector_meta:claim/' "$work/d.surql" | cmp -s - "$work/calls.received"; }
finished > "$work/d.surql"
size="$(wc -c < "$work/d.surql" | tr -d ' ')"

restore() { # <container env line> [script]; sets rc, out
    : > "$work/calls"
    : > "$work/calls.sql"
    rc=0
    out="$(cd "${FROM:-$ROOT}" && PATH="$work/bin:$PATH" STUB_LOG="$work/calls" STUB_ENV="$1" \
        FILE="${DUMP:-$work/d.surql}" TARGET="${CHECK_TARGET:-t}" sh "${2:-$ROOT/scripts/restore-surreal.sh}" 2>&1)" || rc=$?
}
uploaded() { grep -Eq '^cp | import ' "$work/calls"; }
left_in_container() { grep -Eq '^cp ' "$work/calls"; }
marker_touched() { grep -Eq 'psql|sync_state' "$work/calls"; }

restore SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=$((size - 1))
case "$rc:$out" in
    "1:"*"REFUSED: dump is $size bytes, t takes $((size - 1)) "*) ! uploaded && pass "over the limit: refused before the upload" || fail "over the limit: uploaded first" ;;
    *) fail "over the limit — rc=$rc $out" ;;
esac
restore SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=$size
{ [ "$rc" = 0 ] && uploaded && pass "at the limit: imported"; } || fail "at the limit — rc=$rc $out"
restore ""
{ [ "$rc" = 0 ] && uploaded && pass "no limit set: judged by the default"; } || fail "no limit set — rc=$rc $out"
# The default itself, one byte either side of 4 GiB (a sparse file: no bytes are written).
mv "$work/d.surql" "$work/small"
sparse() {
    dd if=/dev/zero of="$work/d.surql" bs=1 count=0 seek="$(($1 - size))" 2>/dev/null
    finished >> "$work/d.surql"
}
sparse 4294967297
restore ""
case "$rc:$out" in
    "1:"*"REFUSED: dump is 4294967297 bytes, t takes 4294967296 "*) ! uploaded && pass "no limit set, over 4 GiB: refused before the upload" || fail "over the default: uploaded first" ;;
    *) fail "over the default — rc=$rc $out" ;;
esac
sed 's/LIMIT:-4294967296/LIMIT:-9223372036854775807/' "$ROOT/scripts/restore-surreal.sh" > "$work/scripts/mutant.sh"
restore "" "$work/scripts/mutant.sh"
{ [ "$rc" = 0 ] && uploaded && pass "mutation: no default limit lets 4 GiB + 1 through"; } || fail "default mutation survived — rc=$rc $out"
rm "$work/d.surql"
sparse 4294967296
restore ""
{ [ "$rc" = 0 ] && uploaded && pass "no limit set, exactly 4 GiB: imported"; } || fail "at the default — rc=$rc $out"
mv "$work/small" "$work/d.surql"
restore SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=16GiB
case "$rc:$out" in
    "0:"*"size not checked"*) pass "a limit that is not plain bytes: says it did not check" ;;
    *) fail "suffixed limit — rc=$rc $out" ;;
esac
restore unreadable
{ [ "$rc" = 1 ] && ! uploaded && pass "container cannot be inspected: refused"; } || fail "unreadable — rc=$rc $out"

restore ""
{ [ "$rc" = 0 ] && sent && ! left_in_container \
    && pass "the dump is streamed in whole and no copy stays in the container"; } || fail "streamed import — rc=$rc $out"
{ [ "$rc" = 0 ] && ! marker_touched && pass "a paired restore leaves the projection markers alone"; } \
    || fail "markers — rc=$rc $(cat "$work/calls")"
STUB_IMPORT_RC=1; export STUB_IMPORT_RC
restore ""
{ [ "$rc" = 1 ] && ! left_in_container && pass "a failed import leaves no copy in the container"; } \
    || fail "failed import — rc=$rc $out"
unset STUB_IMPORT_RC
mkdir "$work/elsewhere"
FROM="$work/elsewhere" DUMP=../d.surql restore ""
{ [ "$rc" = 0 ] && sent && pass "run from another folder with a relative FILE"; } \
    || fail "another folder — rc=$rc $out"
sed '/^cd "\$(dirname/d' "$ROOT/scripts/restore-surreal.sh" > "$work/scripts/mutant.sh"
FROM="$work/elsewhere" DUMP=../d.surql restore "" "$work/scripts/mutant.sh"
{ [ "$rc" = 1 ] && ! uploaded && pass "mutation: without the cd the other folder is refused"; } || fail "cd mutation survived — rc=$rc $out"
mv "$work/d.surql" "$work/whole"
refused_as_cut() { # <name>: the dump now in d.surql must be refused before the upload
    restore ""
    case "$rc:$out" in
        "1:"*"REFUSED: dump does not end like a finished export"*) ! uploaded && pass "$1: refused before the upload" || fail "$1: uploaded first" ;;
        *) fail "$1 — rc=$rc $out" ;;
    esac
}
lines="$(wc -l < "$work/whole" | tr -d ' ')"
keep=1
while [ "$keep" -lt "$lines" ]; do
    head -n "$keep" "$work/whole" > "$work/d.surql"
    refused_as_cut "cut after line $keep of $lines"
    keep=$((keep + 1))
done
{ cat "$work/whole"; printf -- '-- ------------------------------\n-- TABLE DATA: zz\n-- ------------------------------\n\nINSERT [ 1'; } > "$work/d.surql"
refused_as_cut "cut in the middle of a line"
printf '\n\n-- TABLE DATA: edge\n-- ------------------------------\n\nINSERT [ { id: edge:a } ];\n\n' > "$work/d.surql"
refused_as_cut "cut after a whole table that is not the last one"
printf '\n\n-- TABLE DATA: vector_meta\n-- ------------------------------\n\n\n' > "$work/d.surql"
restore ""
{ [ "$rc" = 0 ] && uploaded && pass "a finished export whose last table is empty: imported"; } || fail "empty last table — rc=$rc $out"
printf '\n\n-- TABLE DATA: edge\n-- ------------------------------\n\nINSERT [ 1 ];\n\n' > "$work/d.surql"
sed 's/ || refuse "dump does not end like a finished export.*$/ || true/' "$ROOT/scripts/restore-surreal.sh" > "$work/scripts/mutant.sh"
restore "" "$work/scripts/mutant.sh"
{ [ "$rc" = 0 ] && uploaded && pass "mutation: without the ending check a cut dump goes in"; } || fail "ending mutation survived — rc=$rc $out"
mv "$work/whole" "$work/d.surql"
for engine in 4f2a unreadable; do
    STUB_ENGINE=$engine; export STUB_ENGINE
    restore ""
    { [ "$rc" = 1 ] && ! uploaded && pass "engine $engine: refused before the upload"; } || fail "engine $engine — rc=$rc $out"
    unset STUB_ENGINE
done
STUB_TABLES='"note": ""'; export STUB_TABLES
CHECK_TARGET=boring-surreal
restore ""
case "$rc:$out" in
    "1:"*"already has tables"*"data/surrealdata"*) ! uploaded && pass "a filled compose target: refused, with the way to empty it" || fail "filled target: uploaded" ;;
    *) fail "filled target — rc=$rc $out" ;;
esac
unset CHECK_TARGET
restore ""
case "$rc:$out" in
    "1:"*"data/surrealdata"*) fail "another target is told to empty the compose SurrealDB" ;;
    "1:"*"already has tables"*"t is not the compose SurrealDB"*) pass "another filled target: not told to empty the compose one" ;;
    *) fail "another filled target — rc=$rc $out" ;;
esac
unset STUB_TABLES
STUB_IMPORT_RC=1; export STUB_IMPORT_RC
CHECK_TARGET=boring-surreal
restore ""
case "$rc:$out" in
    "1:"*"half-filled"*"data/surrealdata"*) pass "a failed import names the way to empty the target" ;;
    *) fail "failed import guide — rc=$rc $out" ;;
esac
unset CHECK_TARGET
restore ""
{ [ "$rc" = 1 ] && grep -q "state = 'running'" "$work/calls.sql" && ! grep -q "state = 'done'" "$work/calls.sql" \
    && pass "a failed import leaves the fill marked unfinished"; } || fail "unfinished mark — rc=$rc $out"
unset STUB_IMPORT_RC
STUB_MARK='[["done"]]'; export STUB_MARK
restore ""
case "$rc:$out" in
    "1:"*"could not mark t as unfinished, so nothing was imported"*) ! uploaded && pass "a mark that did not take: nothing is imported" || fail "mark not taken: imported anyway" ;;
    *) fail "mark not taken — rc=$rc $out" ;;
esac
unset STUB_MARK

backups="$work/backups"
backup() { # [PAIR]; runs backup-surreal against the stubs
    PATH="$work/bin:$PATH" STUB_LOG="$work/calls" BORING_BACKUP_DIR="$backups" PAIR="${1:-}" \
        sh "$ROOT/scripts/backup-surreal.sh" >"$work/backup.out" 2>&1
}
count() { ls "$backups"/ohmyboring_*."$1" 2>/dev/null | wc -l | tr -d ' '; }
mkdir "$backups"
printf 'pg' > "$backups/ohmyboring_20200101_000000.dump"
day=1
while [ "$day" -le 7 ]; do
    echo x > "$backups/ohmyboring_2021010${day}_000000.surql"
    day=$((day + 1))
done
{ backup && [ -f "$backups/ohmyboring_20200101_000000.dump" ] && pass "eight unpaired Surreal dumps leave the pg dump"; } \
    || fail "unpaired dumps pushed the pg dump out — $(cat "$work/backup.out")"
{ [ "$(count surql)" = 7 ] && pass "unpaired Surreal dumps are still capped"; } || fail "unpaired kept: $(count surql)"
grep -q "make backup-db" "$work/backup.out" && grep -q "PAIR=" "$work/backup.out" && pass "an unpaired backup says how to make a pair" \
    || fail "no pairing guide — $(cat "$work/backup.out")"
rm -f "$backups"/*
day=1
while [ "$day" -le 8 ]; do
    printf 'pg' > "$backups/ohmyboring_2022010${day}_000000.dump"
    echo x > "$backups/ohmyboring_2022010${day}_000000.surql"
    day=$((day + 1))
done
{ backup "$backups/ohmyboring_20220108_000000.dump" && [ "$(count dump)" = 7 ] && [ "$(count surql)" = 7 ] \
    && [ ! -e "$backups/ohmyboring_20220101_000000.surql" ] && pass "the oldest pair is pruned together"; } \
    || fail "pair retention — dumps $(count dump), surql $(count surql)"

used="$(du -sk "$work" | cut -f1)"
{ [ "$used" -lt 4096 ] && pass "the test keeps under 4 MiB on disk"; } || fail "the test left ${used} KiB on disk"

limit="$(sed -n 's/^ *SURREAL_HTTP_MAX_IMPORT_BODY_SIZE: "\([0-9]*\)".*/\1/p' "$ROOT/docker-compose.yml")"
{ [ "${limit:-0}" -gt 4294967296 ] && pass "compose raises the limit above the default ($limit)"; } \
    || fail "compose limit is '${limit:-unset}'"

# Mutant: without the comparison the oversized dump must get through, or the first case proves nothing.
sed 's/\[ "\$BYTES" -le "\$LIMIT" \]/true/' "$ROOT/scripts/restore-surreal.sh" > "$work/scripts/mutant.sh"
restore SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=9 "$work/scripts/mutant.sh"
{ [ "$rc" = 0 ] && uploaded && pass "mutation: no comparison lets the oversized dump through"; } || fail "mutation survived — rc=$rc $out"

[ "$fails" -eq 0 ] || { echo "restore-surreal guardrails: $fails failed."; exit 1; }
echo "restore-surreal guardrails passed."
