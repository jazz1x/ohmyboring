#!/bin/sh
# doctor's card-press failure line (d4c): `drudge events recent-card-press-failures` read through the
# real debug drudge against a fixture spool. Scenes: a failure in the last 24h = red with the count and
# window on the line (violation), no failure = green, a failure only outside the window = green
# (control), a spool that cannot be read = red "cannot measure" with the reason on the same line.
# Only the (d4c) line is asserted; doctor has no single-check mode, so it runs whole against a fixture
# home. POSIX tools only (CI runner has no rg/fd/sd).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DOCTOR="${DOCTOR_UNDER_TEST:-$ROOT/scripts/doctor.sh}"
tmp="$(mktemp -d)"
fails=0
mkdir -p "$tmp/home/.cache/boring-distill/queue" "$tmp/home/.cache/oh-my-boring" "$tmp/boring" "$tmp/hermes"
trap 'rm -rf "$tmp"' EXIT
. "$ROOT/scripts/lib/fake_host_cli.sh"
install_host_cli "$tmp/boring"

log="$tmp/home/.cache/oh-my-boring/events.ndjson"
iso_ago() {  # iso_ago <hours> — UTC instant that long ago
    t=$(( $(date +%s) - $1 * 3600 ))
    date -u -r "$t" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -d "@$t" +%Y-%m-%dT%H:%M:%SZ
}
row() {  # row <event> <hours ago> <stage> <reason>
    printf '{"ts":"%s","component":"slack-card","event":"%s","status":"ok","stage":"%s","card_ts":"1.2","idx":0,"reason":"%s"}\n' \
        "$(iso_ago "$2")" "$1" "$3" "$4"
}

# scene <label> <want-mark ✗|✓> <want-text>   (the spool at $log is the caller's)
sink_mode=spool   # the spool is read only when the sink is spool-only; a scene on the engine says so
sink_url=""
scene() {
    out="$(env HOME="$tmp/home" BORING_HOME="$tmp/boring" BORING_EVENT_LOG="$log" \
        DOCTOR_EVENT_SINK_MODE="$sink_mode" BORING_EVENT_SINK_URL="$sink_url" \
        BORING_SKIP_LEDGER_PROBE=1 BORING_SKIP_CONFIG_PROBE=1 BORING_HERMES_HOME="$tmp/hermes" \
        sh "$DOCTOR" 2>&1 || true)"
    line="$(printf '%s\n' "$out" | grep -e '^✓ .*card press' -e '^✗ .*card press' | head -1)"
    case "$line" in
        "$1"*"$2"*) echo "ok - $3" ;;
        *) echo "FAIL: $3 — wanted '$1 ... $2', saw: ${line:-<no card press line>}"; fails=$((fails + 1)) ;;
    esac
}

row card_press_failed 1 hook_payload "payload had no card" >"$log"
row card_press_failed 2 draft_post "slack said no" >>"$log"
scene "✗" "2 card press failure(s) in the last 24h" "violation: two failures in the window = red with count and window"
case "$out" in
    *"stage=hook_payload reason=payload had no card"*) echo "ok - violation: each failure shows its stage and reason" ;;
    *) echo "FAIL: violation: stage and reason lines missing"; fails=$((fails + 1)) ;;
esac

row card_press_done 1 - - >"$log"
scene "✓" "0 card press failure(s) in the last 24h" "no failure = green"

row card_press_failed 30 draft_post "yesterday's" >"$log"
scene "✓" "0 card press failure(s) in the last 24h" "control: a failure outside the window = green"

rm -f "$log"
mkdir "$log"  # exists, and cannot be read as a file
scene "✗" "cannot measure card press failures — drudge events recent-card-press-failures exited 2: [events] cannot read" \
    "unreadable spool = red with the reason on the line"

# Spool-only and no log file at the path: a path with a letter wrong cannot be told from "none", so it
# is red with the path on the line. The real file holds a failure the wrong path would hide.
rm -rf "$log"
real_log="$tmp/home/.cache/oh-my-boring/one.ndjson"
row card_press_failed 1 draft_post "behind the typo" >"$real_log"
log="$tmp/home/.cache/oh-my-boring/one.ndjsn"
scene "✗" "cannot measure card press failures — drudge events recent-card-press-failures exited 2: [events] cannot measure — no log file at $log" \
    "spool-only, no log file at the path = red with the path, not 0"

# A file that is there and empty is none (control). doctor shows drudge's own line as well as its mark;
# only the raw line (no mark) comes from the echo, so it proves the output is not hidden.
log="$real_log"
: >"$log"
scene "✓" "0 card press failure(s) in the last 24h" "spool-only, empty log file = none"
case "$out" in
    *"
0 card press failure(s) in the last 24h log=$log"*) echo "ok - green output is not hidden: drudge's own line is shown" ;;
    *) echo "FAIL: green output hid drudge's own line"; fails=$((fails + 1)) ;;
esac

# The engine is the sink (the production default). A dead or wrong-shaped engine is not "no failures",
# and the spool is not read in its place — here there is none, which is exactly the lie to refuse.
sink_mode=""
sink_url="http://127.0.0.1:1/events"
scene "✗" "cannot measure card press failures — drudge events recent-card-press-failures exited 2: [events] engine read failed" \
    "engine down = red, not 0 from a missing spool"

. "$ROOT/scripts/lib/stub_port.sh"
python3 "$ROOT/scripts/lib/events_stub.py" wrong "$tmp/stub.port" &
srv=$!
trap 'kill "$srv" 2>/dev/null; rm -rf "$tmp"' EXIT
if port="$(await_stub_port "$tmp/stub.port")"; then
    sink_url="http://127.0.0.1:$port/events"
    scene "✗" "cannot measure card press failures — drudge events recent-card-press-failures exited 2: [events] engine read failed" \
        "engine answers JSON with no entries = red, not 0"
else
    echo "FAIL: engine answers JSON with no entries — stub did not come up"; fails=$((fails + 1))
fi

# (d4) resolution quality — same rule as d4c: an engine that cannot be read, or a spool-only sink with no
# file at the path, is red "cannot measure" with the reason on the line, never the green "no recent ...".
# scene_d4 <want-mark> <want-text> <label>   (spool at $log, sink as the scenes above left it)
scene_d4() {
    out="$(env HOME="$tmp/home" BORING_HOME="$tmp/boring" BORING_EVENT_LOG="$log" \
        DOCTOR_EVENT_SINK_MODE="$sink_mode" BORING_EVENT_SINK_URL="$sink_url" \
        BORING_SKIP_LEDGER_PROBE=1 BORING_SKIP_CONFIG_PROBE=1 BORING_HERMES_HOME="$tmp/hermes" \
        sh "$DOCTOR" 2>&1 || true)"
    line="$(printf '%s\n' "$out" | grep -e '^✓ .*resolution quality' -e '^✗ .*resolution quality' | head -1)"
    case "$line" in
        "$1"*"$2"*) echo "ok - $3" ;;
        *) echo "FAIL: $3 — wanted '$1 ... $2', saw: ${line:-<no resolution quality line>}"; fails=$((fails + 1)) ;;
    esac
}

# the engine is still the dead one from above (sink_mode empty)
sink_url="http://127.0.0.1:1/events"
scene_d4 "✗" "cannot measure recent resolution quality failures — drudge events recent-resolution-failures exited 2: [events] engine read failed" \
    "d4: engine down = red, not 0 from a missing spool"
if port="$(await_stub_port "$tmp/stub.port")"; then
    sink_url="http://127.0.0.1:$port/events"
    scene_d4 "✗" "cannot measure recent resolution quality failures — drudge events recent-resolution-failures exited 2: [events] engine read failed" \
        "d4: engine answers JSON with no entries = red, not 0"
else
    echo "FAIL: d4 engine answers JSON with no entries — stub did not come up"; fails=$((fails + 1))
fi
sink_mode=spool; sink_url=""
log="$tmp/home/.cache/oh-my-boring/none-here.ndjsn"
scene_d4 "✗" "cannot measure recent resolution quality failures — drudge events recent-resolution-failures exited 2: [events] cannot measure — no log file at $log" \
    "d4: spool-only, no log file at the path = red with the path, not 0"
log="$real_log"
: >"$log"
scene_d4 "✓" "no recent resolution quality failures" "d4 control: spool-only, empty log file = none"
printf '{"ts":"%s","event":"distill_resolution","session_id":"s","resolution":"evidence","status":"failed","verifier_status":"failed"}\n' "$(iso_ago 1)" >"$log"
scene_d4 "✗" "recent resolution quality failures found" "d4 violation: a failed resolution in the window = red (rc 1 unchanged)"

if [ "$fails" -ne 0 ]; then echo "$fails failure(s)"; exit 1; fi
