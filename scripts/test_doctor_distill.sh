#!/bin/sh
# doctor's distill-ingest line (d7d): a worker that runs but lands nothing. Scenes against a stub
# /events: stalled (failed+dead, no ok) = red, healthy = green, one ok among failures = green
# (control: a bad session is not a stall), engine down = red "cannot measure", and no row at all
# read against the queue.
# Only the (d7d) line is asserted; doctor has no single-check mode, so it runs whole against a
# fixture home. POSIX tools only (CI runner has no rg/fd/sd).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
STUB="$ROOT/scripts/lib/events_stub.py"
DOCTOR="${DOCTOR_UNDER_TEST:-$ROOT/scripts/doctor.sh}"
tmp="$(mktemp -d)"
fails=0
srv=""
mkdir -p "$tmp/home/.cache/boring-distill/queue" "$tmp/home/.cache/oh-my-boring" "$tmp/boring" "$tmp/hermes"
trap '[ -n "$srv" ] && kill "$srv" 2>/dev/null; rm -rf "$tmp"' EXIT
. "$ROOT/scripts/lib/fake_host_cli.sh"
install_host_cli "$tmp/boring"

serve() {  # serve <port> <stub args...>
    port="$1"; shift
    python3 "$STUB" "$@" "$port" &
    srv=$!
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        curl -s -m1 -o /dev/null "http://127.0.0.1:$port/events" && return 0
        sleep 0.3
    done
    echo "FAIL: stub did not come up on $port"; fails=$((fails + 1))
}
stop() { [ -n "$srv" ] && { kill "$srv" 2>/dev/null; wait "$srv" 2>/dev/null; }; srv=""; }

# scene <label> <port> <want-mark ✗|✓> <want-text> <stub args...>
scene() {
    label="$1"; port="$2"; mark="$3"; text="$4"; shift 4
    serve "$port" "$@"
    out="$(env HOME="$tmp/home" BORING_HOME="$tmp/boring" BORING_URL="http://127.0.0.1:$port" \
        BORING_EVENT_LOG="$tmp/home/.cache/oh-my-boring/events.ndjson" \
        BORING_SKIP_LEDGER_PROBE=1 BORING_SKIP_CONFIG_PROBE=1 BORING_HERMES_HOME="$tmp/hermes" \
        sh "$DOCTOR" 2>&1 || true)"
    stop
    line="$(printf '%s\n' "$out" | grep 'distill ingest' | head -1)"
    case "$line" in
        "$mark"*"$text"*) echo "ok - $label" ;;
        *) echo "FAIL: $label — wanted '$mark ... $text', saw: ${line:-<no distill ingest line>}"; fails=$((fails + 1)) ;;
    esac
}

scene "stalled: failed and dead, no ok = red"          7871 "✗" "distill ingest is failing — 0 ok of 9" 0 7 2
scene "healthy: ok present = green"                    7872 "✓" "distill ingest: 5 ok of 5"             5 0 0
scene "control: one ok among many failures = green"    7873 "✓" "distill ingest: 1 ok of 11"            1 8 2
scene "engine answers 500 = cannot measure"            7875 "✗" "cannot measure distill ingest — could not read" down

# No row in the window is read against the queue: quiet weekend, just queued, nobody draining.
queue="$tmp/home/.cache/boring-distill/queue"
scene "no row, empty queue = nothing to do"            7874 "✓" "distill ingest: nothing to do" 0 0 0
echo '{}' >"$queue/a.json"
scene "no row, item just queued = green"               7876 "✓" "distill ingest: 0 ingest_queue events" 0 0 0
touch -t 202001010000 "$queue/a.json"
scene "no row, item waiting over 1h = cannot measure"  7877 "✗" "cannot measure distill ingest — no ingest_queue" 0 0 0
rm -rf "$queue"
scene "no row, queue unreadable = cannot measure"      7878 "✗" "cannot measure distill ingest — no ingest_queue" 0 0 0

# A host CLI whose answer is not the line this doctor expects (an older or newer build): red with the
# answer in the line, and doctor still runs to its end. The stub holds 5 ok, so only the CLI is wrong.
answer_scene() {  # answer_scene <label> <port> <want-text> <shell that answers ingest-queue>
    write_host_cli "$tmp/boring/drudge/target/release/drudge" \
        "[ \"\${1:-} \${2:-}\" = \"doctor-probe ingest-queue\" ] && { $4; }"
    scene "$1" "$2" "✗" "$3" 5 0 0
    case "$out" in
        *"doctor: drudge is "*) ;;
        *) echo "FAIL: $1 — doctor stopped before its closing line"; fails=$((fails + 1)) ;;
    esac
}
answer_scene "COUNT with no fields = cannot measure"     7879 "cannot measure distill ingest" "echo COUNT; exit 0"
answer_scene "COUNT with words = cannot measure"         7880 "cannot measure distill ingest" "printf 'COUNT\\ta\\tb\\tc\\n'; exit 0"
answer_scene "CLI without the subcommand = cannot measure" 7881 "ingest-queue exited 2" "exit 2"

if [ "$fails" -ne 0 ]; then echo "$fails failure(s)"; exit 1; fi
