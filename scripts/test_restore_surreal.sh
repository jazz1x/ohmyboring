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

mkdir -p "$work/bin"
cat > "$work/bin/docker" <<'STUB'
#!/bin/sh
echo "$*" >> "$STUB_LOG"
case "$*" in
  inspect*) [ "${STUB_ENV:-}" != unreadable ] || exit 1; printf 'PATH=/bin\n%s\n' "${STUB_ENV:-}" ;;
  *" sql "*) cat >/dev/null; echo '[{"tables": {}}]' ;;
esac
STUB
printf '#!/bin/sh\necho "boring boring"\n' > "$work/bin/uv"
chmod +x "$work/bin/docker" "$work/bin/uv"
printf 'pg' > "$work/d.dump"
printf '0123456789' > "$work/d.surql" # 10 bytes

restore() { # <container env line> [script]; sets rc, out
    : > "$work/calls"
    rc=0
    out="$(PATH="$work/bin:$PATH" STUB_LOG="$work/calls" STUB_ENV="$1" FILE="$work/d.surql" TARGET=t \
        PG_CONTAINER=p PG_DSN=dsn sh "${2:-$ROOT/scripts/restore-surreal.sh}" 2>&1)" || rc=$?
}
uploaded() { grep -Eq '^cp | import ' "$work/calls"; }

restore SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=9
case "$rc:$out" in
    "1:"*"REFUSED: dump is 10 bytes, t takes 9 "*) ! uploaded && pass "over the limit: refused before the upload" || fail "over the limit: uploaded first" ;;
    *) fail "over the limit — rc=$rc $out" ;;
esac
restore SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=10
{ [ "$rc" = 0 ] && uploaded && pass "at the limit: imported"; } || fail "at the limit — rc=$rc $out"
restore ""
{ [ "$rc" = 0 ] && uploaded && pass "no limit set: judged by the default"; } || fail "no limit set — rc=$rc $out"
restore SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=16GiB
case "$rc:$out" in
    "0:"*"size not checked"*) pass "a limit that is not plain bytes: says it did not check" ;;
    *) fail "suffixed limit — rc=$rc $out" ;;
esac
restore unreadable
{ [ "$rc" = 1 ] && ! uploaded && pass "container cannot be inspected: refused"; } || fail "unreadable — rc=$rc $out"

limit="$(sed -n 's/^ *SURREAL_HTTP_MAX_IMPORT_BODY_SIZE: "\([0-9]*\)".*/\1/p' "$ROOT/docker-compose.yml")"
{ [ "${limit:-0}" -gt 4294967296 ] && pass "compose raises the limit above the default ($limit)"; } \
    || fail "compose limit is '${limit:-unset}'"

# Mutant: without the comparison the oversized dump must get through, or the first case proves nothing.
sed 's/\[ "\$BYTES" -le "\$LIMIT" \]/true/' "$ROOT/scripts/restore-surreal.sh" > "$work/mutant.sh"
restore SURREAL_HTTP_MAX_IMPORT_BODY_SIZE=9 "$work/mutant.sh"
{ [ "$rc" = 0 ] && uploaded && pass "mutation: no comparison lets the oversized dump through"; } || fail "mutation survived — rc=$rc $out"

[ "$fails" -eq 0 ] || { echo "restore-surreal guardrails: $fails failed."; exit 1; }
echo "restore-surreal guardrails passed."
