#!/bin/sh
# Guardrail: scripts/lib/drudge_health_readiness.sh, exercised through the REAL jq.
#
# The helper's whole job is distinguishing "db_healthy is false" from "db_healthy is
# absent". jq's `//` collapses those two — `false // empty` prints nothing — so a filter
# written that way reports every degraded engine as healthy and the gates stay green
# through an outage. A fake jq cannot catch that; only the real binary can.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# shellcheck source=lib/drudge_health_readiness.sh
. "$ROOT/scripts/lib/drudge_health_readiness.sh"

if ! command -v jq >/dev/null 2>&1; then
    echo "SKIP: jq not installed — this test exists to check real jq semantics"
    exit 0
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"; [ -n "${SRV:-}" ] && kill "$SRV" 2>/dev/null' EXIT

fails=0
check() {
    label="$1"; expected="$2"; url="$3"
    if [ "${stub_down:-0}" = 1 ]; then  # a check against a stub that never answered proves nothing
        stub_down=0
        echo "FAIL: $label — stub server did not come up"
        fails=$((fails + 1))
        return 0
    fi
    check_drudge_db_healthy "$url" >/dev/null 2>&1
    actual=$?
    if [ "$actual" = "$expected" ]; then
        echo "PASS: $label (exit $actual)"
    else
        echo "FAIL: $label — expected exit $expected, got $actual"
        fails=$((fails + 1))
    fi
}

# A one-shot HTTP server per case keeps this hermetic: no drudge, no postgres, no docker.
# The stub picks its own port (a fixed one collides with a second run of this suite); it lands in $port.
. "$ROOT/scripts/lib/stub_port.sh"
serve_once() {
    rm -f "$TMP/stub.port"
    python3 "$ROOT/scripts/lib/health_stub.py" "$1" "$TMP/stub.port" &
    SRV=$!
    stub_down=0
    port="$(await_stub_port "$TMP/stub.port")" || stub_down=1
}

stop_server() { [ -n "${SRV:-}" ] && kill "$SRV" 2>/dev/null; SRV=""; sleep 0.2; }

# The case the `//` bug silently inverted.
serve_once '{"status":"degraded","vector":true,"sync":"idle","corpus_count":5,"db_healthy":false}'
check "db_healthy=false blocks" 1 "http://127.0.0.1:$port"
stop_server

serve_once '{"status":"ok","vector":true,"sync":"idle","corpus_count":5,"db_healthy":true}'
check "db_healthy=true passes" 0 "http://127.0.0.1:$port"
stop_server

# Wiki-first engine or a build older than the probe: absence must not fail a gate.
serve_once '{"status":"ok","vector":false,"sync":"idle","corpus_count":5}'
check "absent db_healthy passes" 0 "http://127.0.0.1:$port"
stop_server

serve_once 'not json at all'
check "non-JSON body passes" 0 "http://127.0.0.1:$port"
stop_server

# Engine reachability is the callers' own check; this helper must not double-fail it.
# Port 1 is never served (tcpmux), unlike a number another run's stub might hold.
check "unreachable engine passes" 0 "http://127.0.0.1:1"

# Without jq the helper cannot parse anything, so it must fail open rather than red.
PATH_BACKUP="$PATH"
mkdir -p "$TMP/nojq"
PATH="$TMP/nojq"
serve_once_status=0
check "missing jq passes" 0 "http://127.0.0.1:1"
PATH="$PATH_BACKUP"

if [ "$fails" -ne 0 ]; then
    echo "FAILED: $fails case(s)"
    exit 1
fi
echo "ok - drudge health readiness helper"
