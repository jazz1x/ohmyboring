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
scene() {
    out="$(env HOME="$tmp/home" BORING_HOME="$tmp/boring" BORING_EVENT_LOG="$log" \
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

if [ "$fails" -ne 0 ]; then echo "$fails failure(s)"; exit 1; fi
