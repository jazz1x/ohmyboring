#!/bin/sh
# restore-surreal.sh must refuse a dump the target server cannot take BEFORE it uploads anything, stream the dump
# without leaving a copy, keep the projection markers, run from any folder, and docker-compose.yml must give boring-surreal a limit above the server's 4 GiB default (a 28k-note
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
  *" sql "*) cat >/dev/null; echo '[{"tables": {}}]' ;;
  *" import "*) cat > "$STUB_LOG.received"; exit "${STUB_IMPORT_RC:-0}" ;;
esac
STUB
printf '#!/bin/sh\n[ -f pyproject.toml ] || exit 1\necho "boring boring"\n' > "$work/bin/uv"
chmod +x "$work/bin/docker" "$work/bin/uv"
printf 'pg' > "$work/d.dump"
printf '0123456789' > "$work/d.surql" # 10 bytes

restore() { # <container env line> [script]; sets rc, out
    : > "$work/calls"
    rc=0
    out="$(cd "${FROM:-$ROOT}" && PATH="$work/bin:$PATH" STUB_LOG="$work/calls" STUB_ENV="$1" \
        FILE="${DUMP:-$work/d.surql}" TARGET=t sh "${2:-$ROOT/scripts/restore-surreal.sh}" 2>&1)" || rc=$?
}
uploaded() { grep -Eq '^cp | import ' "$work/calls"; }
left_in_container() { grep -Eq '^cp ' "$work/calls"; }
marker_touched() { grep -Eq 'psql|sync_state' "$work/calls"; }

restore SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=9
case "$rc:$out" in
    "1:"*"REFUSED: dump is 10 bytes, t takes 9 "*) ! uploaded && pass "over the limit: refused before the upload" || fail "over the limit: uploaded first" ;;
    *) fail "over the limit — rc=$rc $out" ;;
esac
restore SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=10
{ [ "$rc" = 0 ] && uploaded && pass "at the limit: imported"; } || fail "at the limit — rc=$rc $out"
restore ""
{ [ "$rc" = 0 ] && uploaded && pass "no limit set: judged by the default"; } || fail "no limit set — rc=$rc $out"
# The default itself, one byte either side of 4 GiB (a sparse file: no bytes are written).
mv "$work/d.surql" "$work/small"
sparse() { dd if=/dev/zero of="$work/d.surql" bs=1 count=0 seek="$1" 2>/dev/null; }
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
{ [ "$rc" = 0 ] && cmp -s "$work/d.surql" "$work/calls.received" && ! left_in_container \
    && pass "the dump is streamed in whole and no copy stays in the container"; } || fail "streamed import — rc=$rc $out"
{ [ "$rc" = 0 ] && ! marker_touched && pass "a paired restore leaves the projection markers alone"; } \
    || fail "markers — rc=$rc $(cat "$work/calls")"
STUB_IMPORT_RC=1; export STUB_IMPORT_RC
restore ""
{ [ "$rc" = 1 ] && ! left_in_container && pass "a failed import leaves no copy in the container"; } \
    || fail "failed import — rc=$rc $out"
unset STUB_IMPORT_RC
FROM="$work" DUMP=d.surql restore ""
{ [ "$rc" = 0 ] && cmp -s "$work/d.surql" "$work/calls.received" && pass "run from another folder with a relative FILE"; } \
    || fail "another folder — rc=$rc $out"

limit="$(sed -n 's/^ *SURREAL_HTTP_MAX_IMPORT_BODY_SIZE: "\([0-9]*\)".*/\1/p' "$ROOT/docker-compose.yml")"
{ [ "${limit:-0}" -gt 4294967296 ] && pass "compose raises the limit above the default ($limit)"; } \
    || fail "compose limit is '${limit:-unset}'"

# Mutant: without the comparison the oversized dump must get through, or the first case proves nothing.
sed 's/\[ "\$BYTES" -le "\$LIMIT" \]/true/' "$ROOT/scripts/restore-surreal.sh" > "$work/scripts/mutant.sh"
restore SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=9 "$work/scripts/mutant.sh"
{ [ "$rc" = 0 ] && uploaded && pass "mutation: no comparison lets the oversized dump through"; } || fail "mutation survived — rc=$rc $out"

[ "$fails" -eq 0 ] || { echo "restore-surreal guardrails: $fails failed."; exit 1; }
echo "restore-surreal guardrails passed."
