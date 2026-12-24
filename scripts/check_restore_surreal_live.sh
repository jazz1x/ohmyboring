#!/bin/sh
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
command -v docker >/dev/null || { echo "cannot measure: docker missing" >&2; exit 1; }
IMAGE="$(sed -n 's/^ *image: \(surrealdb\/surrealdb:.*\)$/\1/p' "$ROOT/docker-compose.yml")"
[ -n "$IMAGE" ] || { echo "cannot measure: no surrealdb image in docker-compose.yml" >&2; exit 1; }
NAME="restore-surreal-check-$$"
work="$(mktemp -d)"
cleanup() { docker rm -f "$NAME" >/dev/null 2>&1 || true; rm -rf "$work"; }
trap cleanup EXIT
trap 'exit 1' INT TERM
fails=0
pass() { echo "ok - $1"; }
fail() { echo "FAIL: $1"; fails=$((fails + 1)); }

docker run -d --name "$NAME" --user root "$IMAGE" start --user root --pass root memory >/dev/null
tries=0
until docker exec "$NAME" /surreal is-ready --endpoint http://127.0.0.1:8000 >/dev/null 2>&1; do
    tries=$((tries + 1))
    [ "$tries" -le 60 ] || { echo "cannot measure: surreal never became ready" >&2; exit 1; }
    sleep 1
done

mkdir "$work/bin"
printf '#!/bin/sh\necho "boring $CHECK_DB"\n' > "$work/bin/uv"
chmod +x "$work/bin/uv"
conn="--endpoint http://127.0.0.1:8000 --username root --password root --namespace boring --database"
q() { echo "$2" | docker exec -i "$NAME" /surreal sql $conn "$1" --json --hide-welcome; }

q src "DEFINE TABLE document; CREATE document:a SET body = 'a'; CREATE document:b SET body = 'b'; DEFINE TABLE vector_meta; UPSERT vector_meta:fill SET state = 'done';" >/dev/null
docker exec "$NAME" /surreal export --log warn $conn src - > "$work/good.surql"
tail -n 8 "$work/good.surql"
printf 'pg' > "$work/good.dump"

broken() {
    awk -v bad="$2" '$0 == "-- TABLE DATA: vector_meta" && !done { print bad; print ""; done = 1 } { print }' \
        "$work/good.surql" > "$work/$1.surql"
    cp "$work/good.dump" "$work/$1.dump"
}
broken thrown "THROW 'broken statement';"
broken garbled "INSERT [ { id: document:c, body: } ];"

restore() {
    rc=0
    out="$(PATH="$work/bin:$PATH" CHECK_DB="$1" BORING_SURREAL_PASSWORD=root FILE="$work/$1.surql" TARGET="$NAME" \
        sh "$ROOT/scripts/restore-surreal.sh" 2>&1)" || rc=$?
    state="$(q "$1" 'SELECT VALUE state FROM vector_meta:fill;' 2>&1 || true)"
    printf '# %s: rc=%s fill=%s\n%s\n' "$1" "$rc" "$state" "$out"
}

restore good
case "$rc:$state" in
    0:*done*) pass "a good dump: imported, marked done" ;;
    *) fail "good dump" ;;
esac
for dump in thrown garbled; do
    restore "$dump"
    case "$rc:$state" in
        0:*) fail "$dump: a failed statement was reported as success" ;;
        *done*) fail "$dump: failed, but the fill is still marked done" ;;
        *) pass "$dump: failed, not marked done" ;;
    esac
done

[ "$fails" -eq 0 ] || { echo "restore-surreal live check: $fails failed."; exit 1; }
echo "restore-surreal live check passed."
