#!/bin/sh
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REAL_DOCKER="$(command -v docker)" || { echo "cannot measure: docker missing" >&2; exit 1; }
IMAGE="$(sed -n 's/^ *image: \(surrealdb\/surrealdb:.*\)$/\1/p' "$ROOT/docker-compose.yml")"
[ -n "$IMAGE" ] || { echo "cannot measure: no surrealdb image in docker-compose.yml" >&2; exit 1; }
NAME="restore-surreal-check-$$"
work="$(mktemp -d)"
cleanup() { "$REAL_DOCKER" rm -f "$NAME" >/dev/null 2>&1 || true; rm -rf "$work"; }
trap cleanup EXIT
trap 'exit 1' INT TERM
fails=0
pass() { echo "ok - $1"; }
fail() { echo "FAIL: $1"; fails=$((fails + 1)); }

"$REAL_DOCKER" run -d --name "$NAME" --user root "$IMAGE" start --user root --pass root memory >/dev/null
tries=0
until "$REAL_DOCKER" exec "$NAME" /surreal is-ready --endpoint http://127.0.0.1:8000 >/dev/null 2>&1; do
    tries=$((tries + 1))
    [ "$tries" -le 60 ] || { echo "cannot measure: surreal never became ready" >&2; exit 1; }
    sleep 1
done

mkdir "$work/bin"
printf '#!/bin/sh\necho "boring $CHECK_DB"\n' > "$work/bin/uv"
cat > "$work/bin/docker" <<'SHIM'
#!/bin/sh
case "$*" in
  *" import "*)
    : > "$SHIM_IMPORTED"
    if [ -n "${SHIM_KILL_IN_IMPORT:-}" ]; then
      head -n 12 | "$REAL_DOCKER" "$@" >/dev/null 2>&1
      cat >/dev/null
      kill -9 "$PPID"
      exit 1
    fi
    ;;
  *" sql "*)
    if [ -n "${SHIM_NO_SQL_AFTER_IMPORT:-}" ] && [ -f "$SHIM_IMPORTED" ]; then
      cat >/dev/null
      exit 1
    fi
    ;;
esac
exec "$REAL_DOCKER" "$@"
SHIM
chmod +x "$work/bin/uv" "$work/bin/docker"
conn="--endpoint http://127.0.0.1:8000 --username root --password root --namespace boring --database"
q() { echo "$2" | "$REAL_DOCKER" exec -i "$NAME" /surreal sql $conn "$1" --json --hide-welcome; }

q src "DEFINE TABLE document; CREATE document:a SET body = 'a'; CREATE document:b SET body = 'b'; DEFINE TABLE vector_meta; UPSERT vector_meta:claim SET dirty = 7; UPSERT vector_meta:fill SET state = 'done';" >/dev/null
"$REAL_DOCKER" exec "$NAME" /surreal export --log warn $conn src - > "$work/good.surql"
cat "$work/good.surql"
printf 'pg' > "$work/good.dump"

variant() {
    cp "$work/good.dump" "$work/$1.dump"
}
broken() {
    awk -v bad="$2" '$0 == "-- TABLE DATA: vector_meta" && !done { print bad; print ""; done = 1 } { print }' \
        "$work/good.surql" > "$work/$1.surql"
    variant "$1"
}
broken thrown "THROW 'broken statement';"
broken garbled "INSERT [ { id: document:c, body: } ];"
broken mute "THROW 'broken statement';"
cp "$work/good.surql" "$work/killed.surql"
variant killed

restore() {
    rc=0
    rm -f "$work/imported"
    out="$(PATH="$work/bin:$PATH" REAL_DOCKER="$REAL_DOCKER" SHIM_IMPORTED="$work/imported" CHECK_DB="$1" \
        BORING_SURREAL_PASSWORD=root FILE="$work/$1.surql" TARGET="$NAME" \
        sh "$ROOT/scripts/restore-surreal.sh" 2>&1)" || rc=$?
    state="$(q "$1" 'SELECT VALUE state FROM vector_meta:fill;' 2>&1 || true)"
    printf '# %s: rc=%s fill=%s\n%s\n' "$1" "$rc" "$state" "$out"
}

restore good
case "$rc:$state" in
    0:*'"done"'*) pass "a good dump: imported, marked done" ;;
    *) fail "good dump" ;;
esac
rows="$(q good 'SELECT VALUE body FROM document ORDER BY body; SELECT VALUE dirty FROM vector_meta:claim;' | tr -d ' \n')"
case "$rows" in
    *'["a","b"]'*'[7]'*) pass "a good dump: its rows and its other vector_meta records are in" ;;
    *) fail "good dump rows: $rows" ;;
esac

marked_unfinished() {
    case "$rc:$state" in
        0:*) fail "$1: reported as success" ;;
        *'"running"'*) pass "$1: the store is marked unfinished" ;;
        *) fail "$1: fill=$state, so the engine is not held back" ;;
    esac
}
restore thrown
marked_unfinished "a statement fails in the middle"
restore garbled
marked_unfinished "the dump does not parse"
SHIM_NO_SQL_AFTER_IMPORT=1
export SHIM_NO_SQL_AFTER_IMPORT
restore mute
unset SHIM_NO_SQL_AFTER_IMPORT
marked_unfinished "the import fails and nothing can be written afterwards"
SHIM_KILL_IN_IMPORT=1
export SHIM_KILL_IN_IMPORT
restore killed
unset SHIM_KILL_IN_IMPORT
marked_unfinished "the script is killed during the import"

[ "$fails" -eq 0 ] || { echo "restore-surreal live check: $fails failed."; exit 1; }
echo "restore-surreal live check passed."
