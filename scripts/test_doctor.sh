#!/bin/sh
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
REAL_PY="$(command -v python3)"
export ROOT REAL_PY
. "$ROOT/scripts/lib/fake_host_cli.sh"

# (d7d) doctor reads ingest_queue events from the engine; every scene below that expects a pass
# needs a worker that landed something. A real stub answers (5 ok, 0 failed, 0 dead) — the check
# stays on. The stalled/unreadable scenes live in test_doctor_distill.sh.
. "$ROOT/scripts/lib/stub_port.sh"
"$REAL_PY" "$ROOT/scripts/lib/events_stub.py" 5 0 0 "$TMP/ingest-stub.port" &
INGEST_STUB_PID=$!
trap 'kill "$INGEST_STUB_PID" 2>/dev/null; rm -rf "$TMP"' EXIT INT TERM
INGEST_STUB_PORT="$(await_stub_port "$TMP/ingest-stub.port")"
for _ in 1 2 3 4 5 6 7 8 9 10; do
    curl -s -m1 -o /dev/null "http://127.0.0.1:$INGEST_STUB_PORT/events" 2>/dev/null && break
    sleep 0.3
done
export BORING_INGEST_EVENTS_URL="http://127.0.0.1:$INGEST_STUB_PORT"

make_fake_path() {
    fakebin="$1"
    mkdir -p "$fakebin"

    cat >"$fakebin/curl" <<'SH'
#!/bin/sh
# Three shapes of /health call in doctor.sh: the engine status probe (-w %{http_code}),
# the engine body read that carries build_sha, and the door probe at 127.0.0.1:7710.
# Answering only the first is what left the drift check untestable.
case " $* " in
  *":7710"*)
    # The read-only door. Default body mirrors the engine's, so every existing case that
    # leaves the door alone still sees door == engine; DOCTOR_DOOR_CODE/DOCTOR_DOOR_BODY
    # model a stopped (000), broken (502), or diverged door.
    if [ -n "${DOCTOR_DOOR_BODY:-}" ]; then
        door_body="$DOCTOR_DOOR_BODY"
    elif [ -n "${DOCTOR_BUILD_SHA:-}" ]; then
        door_body="{\"status\":\"ok\",\"build_sha\":\"$DOCTOR_BUILD_SHA\"}"
    else
        door_body='{"status":"ok"}'
    fi
    case " $* " in
      *" -w %{http_code} "*) printf '%s' "${DOCTOR_DOOR_CODE:-200}"; exit 0 ;;
    esac
    case " $* " in
      *"/health"*) printf '%s' "$door_body"; exit 0 ;;
    esac
    ;;
esac
case " $* " in
  *" -w %{http_code} "*) printf 200; exit 0 ;;
esac
case " $* " in
  *"/health"*)
    if [ -n "${DOCTOR_BUILD_SHA:-}" ]; then
        printf '{"status":"ok","build_sha":"%s"}' "$DOCTOR_BUILD_SHA"
    else
        printf '{"status":"ok"}'
    fi
    exit 0
    ;;
esac
# Anything this fake does not recognise is an unmodelled call, and answering it with a
# cheerful exit 0 is how a fixture stops being able to see a check at all — #217 removed
# exactly this catch-all from the fake python3, and it was re-introduced here one binary
# over. A new curl-based doctor check must fail loudly here until this fake models it.
echo "fake curl: unmodelled call: $*" >&2
exit 7
SH

    cat >"$fakebin/docker" <<'SH'
#!/bin/sh
if [ "${1:-}" = compose ] && [ "${2:-}" = version ]; then
    echo "Docker Compose version v2.27.0"
    exit 0
fi
if [ "${1:-}" = compose ] && [ "${2:-}" = ps ]; then
    echo "boring-drudge Up"
    exit 0
fi
# `compose exec … drudge audit` is doctor's config probe: it asks the RUNNING binary to parse the
# config on disk, because a config written for a newer binary is invisible until a restart turns
# it into a crash loop.
# (d5f) `compose exec -T boring-postgres psql … -f -` is the graph A·B query. DOCTOR_FAKE_GRAPH_AB
# is its one-row answer; `fail` makes psql fail the way a down database does.
if [ "${1:-}" = compose ] && [ "${2:-}" = exec ] && [ "${4:-}" = boring-postgres ]; then
    query="$(cat)"
    # (d5g) graph-onto.sql announces itself in its first comment line. DOCTOR_FAKE_GRAPH_ONTO is its
    # answer verbatim (the S line, then E lines); `fail` makes psql fail like a down database.
    case "$query" in *C-ONTO1-METRICS1*)
        if [ "${DOCTOR_FAKE_GRAPH_ONTO:-}" = fail ]; then
            echo 'ERROR:  relation "event_log" does not exist' >&2
            exit 3
        fi
        # Default: 6 notes, 1 with no concept (f), 4 concepts (1 on one note: w); a-b-c are one
        # component (3 notes), d-e another (2). approved 3, declined 1.
        printf '%b\n' "${DOCTOR_FAKE_GRAPH_ONTO:-S|6|1|4|1|3|1\nE|a|x\nE|b|x\nE|b|y\nE|c|y\nE|d|z\nE|e|z\nE|e|w}"
        exit 0 ;;
    esac
    if [ "${DOCTOR_FAKE_GRAPH_AB:-}" = fail ]; then
        # The shape psql prints under ON_ERROR_STOP: reason first, then LINE n: and a caret.
        echo 'ERROR:  relation "edge" does not exist' >&2
        echo 'LINE 9:     select e.src, e.dst from edge e join notes n on n.id = e.src' >&2
        echo '                                     ^' >&2
        exit 3
    fi
    printf '%s\n' "${DOCTOR_FAKE_GRAPH_AB:-100|80|50|20}"
    exit 0
fi
if [ "${1:-}" = compose ] && [ "${2:-}" = exec ]; then
    if [ "${DOCTOR_CONFIG_UNREADABLE:-0}" = 1 ]; then
        echo "Error: deserialize boring.json" >&2
        echo "    unknown variant \`cobol\`, expected one of \`rust\`, \`python\`, \`shell\`" >&2
        exit 1
    fi
    # Real engine: unknown-field warnings go to stderr on every run, success or not.
    echo "[config] warning: unknown top-level field 'zzz' in boring.json" >&2
    echo "[config] warning: unknown top-level field 'yyy' in boring.json" >&2
    if [ "${DOCTOR_AUDIT_LOCKED:-0}" = 1 ]; then
        echo "Error: canceling statement due to lock timeout" >&2
        exit 1
    fi
    exit 0
fi
if [ "${1:-}" = logs ]; then
    # `docker logs <svc> --tail N` — doctor reads the tail because --since returns nothing for
    # these containers. DOCTOR_FAKE_LOOPING names a service whose tail is mostly failures.
    svc="${2:-}"
    if [ "$svc" = "${DOCTOR_FAKE_LOOPING:-}" ]; then
        i=0
        while [ "$i" -lt 40 ]; do
            echo "ERROR slack_bolt.AsyncApp: Failed to connect (error: Session is closed)"
            i=$((i + 1))
        done
        exit 0
    fi
    echo "INFO ready"
    exit 0
fi
# doctor (d7c) asks which host folders the hermes container binds. The default is a real, filled
# folder of the fixture; DOCTOR_AGENT_MOUNTS replaces it (newline-separated), and
# DOCTOR_AGENT_INSPECT_FAIL models a daemon that cannot be reached or a container that is gone.
if [ "${1:-}" = inspect ] && [ "${DOCTOR_AGENT_INSPECT_FAIL:-0}" = 1 ]; then
    echo "Error: No such object: boring-agent" >&2
    exit 1
fi
if [ "${1:-}" = inspect ]; then
    printf '%s\n' "${DOCTOR_AGENT_MOUNTS:-$HOME/.claude}"
    exit 0
fi
# doctor (d5b2) in the hooks state asks the agent whether it can run the hooks (the installer's
# probe). DOCTOR_AGENT_PROBE is its answer: ready (default), no-patch, or unreachable.
case "$*" in
  "exec boring-agent sh -c "*_handle_block_action_event*)
    if [ "${DOCTOR_AGENT_PROBE:-ready}" = unreachable ]; then
        echo "Cannot connect to the Docker daemon" >&2
        exit 1
    fi
    echo "${DOCTOR_AGENT_PROBE:-ready}"
    exit 0
    ;;
esac
echo "fake docker: unmodelled call: $*" >&2
exit 7
SH

    cat >"$fakebin/jq" <<'SH'
#!/bin/sh
case "${2:-}" in
  '.llm.provider // "ollama"') echo ollama ;;
  '.llm.base_url // "http://host.docker.internal:11434/v1"') echo "http://localhost:11434/v1" ;;
  *) exit 1 ;;
esac
SH

    cat >"$fakebin/python3" <<'SH'
#!/bin/sh
# A python3 that doctor (or a hook it replays) runs directly, not through the uv fake, is logged
# to the same file as the uv calls, so the exact-list assertion sees it too.
if [ -n "${DOCTOR_UV_CALLS:-}" ] && [ -z "${DOCTOR_VIA_UV:-}" ]; then
    printf 'python3 %s\n' "$(basename "${1:-}")" >>"$DOCTOR_UV_CALLS"
fi
case "${1:-}" in
  */uptake_core.py)
    # The three scorer checks are drudge doctor-probe subcommands now (scripts/lib/fake_host_cli.sh
    # models their blind and crash answers); doctor reaching Python for one is the regression.
    echo "fake python3: unmodelled uptake_core call: $*" >&2
    exit 7
    ;;
  */agent_wiring.py)
    # doctor asks the installer which files it writes, rather than keeping its own list.
    # Invocation is: agent_wiring.py --list-hermes-scripts --boring-home <BORING_HOME>
    if [ "${2:-}" = --list-hermes-scripts ]; then
        for n in briefing.py slack_briefing.py; do
            echo "${4:-}/agents/hermes/$n"
        done
        exit 0
    fi
    # (d5b2) the card/memory wiring verdict is the real checker reading the fixture HOME, so a
    # scene goes red on what config.yaml and the allowlist hold, not on a canned line.
    # DOCTOR_WIRING_CHECK_DEAD=1 is a checker that dies without a word.
    if [ "${2:-}" = --check-hermes-wiring ]; then
        [ "${DOCTOR_WIRING_CHECK_DEAD:-0}" = 1 ] && exit 3
        py="$ROOT/.venv/bin/python"
        [ -x "$py" ] || py="$REAL_PY"
        exec "$py" "$ROOT/agents/shared/agent_wiring.py" --check-hermes-wiring
    fi
    echo "fake python3: unmodelled agent_wiring call: $*" >&2
    exit 7
    ;;
esac
if [ "${2:-}" = --status ]; then
    echo "[codex-status] host_worker found=true loaded=true kind=launchd path=/tmp/fake.plist"
    exit 0
fi
# (a1b) the probe needs the real interpreter — extraction parses the fixture JSON, and the
# sentinel must record what the replayed command delivered. Models above take precedence.
if [ "${1:-}" = "-" ] || { [ -n "${1:-}" ] && [ -f "${1:-}" ]; }; then
    exec "$REAL_PY" "$@"
fi
exit 1
SH

    # doctor runs the host interpreter as `uv run --locked --project <dir> python <args…>`;
    # strip that prefix and hand the rest to the python3 fake above.
    cat >"$fakebin/uv" <<'SH'
#!/bin/sh
[ "${1:-}" = run ] || exit 1
shift
while [ "$#" -gt 0 ]; do
    case "$1" in
        --locked) shift ;;
        --project) shift 2 ;;
        python) shift; break ;;
        *) exit 1 ;;
    esac
done
# One line per call doctor itself makes through uv: script name and its flags, minus the
# --boring-home pair that only names the checkout.
if [ -n "${DOCTOR_UV_CALLS:-}" ]; then
    line="$(basename "${1:-}")"
    shift_n=1
    for a in "$@"; do
        if [ "$shift_n" -eq 1 ]; then shift_n=0; continue; fi
        [ "$a" = --boring-home ] && break
        line="$line $a"
    done
    printf '%s\n' "$line" >>"$DOCTOR_UV_CALLS"
fi
DOCTOR_VIA_UV=1 exec python3 "$@"
SH

    chmod +x "$fakebin/curl" "$fakebin/docker" "$fakebin/jq" "$fakebin/python3" "$fakebin/uv"
}

window_ts() {
    python3 - "$ROOT" "$1" <<'PY'
import sys
sys.path.insert(0, sys.argv[1] + "/agents/shared")
from datetime import datetime, timedelta, timezone
import verdict_core
start = datetime.strptime(verdict_core.WINDOW_SINCE, "%Y-%m-%d").replace(tzinfo=verdict_core.WINDOW_TZ)
print((start + timedelta(hours=float(sys.argv[2]))).astimezone(timezone.utc).isoformat())
PY
}

window_ts_local() {
    python3 - "$ROOT" "$1" <<'PY'
import sys
sys.path.insert(0, sys.argv[1] + "/agents/shared")
from datetime import datetime, timedelta
import verdict_core
start = datetime.strptime(verdict_core.WINDOW_SINCE, "%Y-%m-%d").replace(tzinfo=verdict_core.WINDOW_TZ)
print((start + timedelta(hours=float(sys.argv[2]))).isoformat())
PY
}

make_case() {
    case_dir="$1"
    with_note="$2"
    home="$case_dir/home"
    boring="$case_dir/boring"

    # The Codex session folder is there (empty): a folder that is not there is not "no sessions",
    # it is not measured, and strict says so (the scenes below remove it on purpose).
    mkdir -p "$home/.codex/sessions"
    mkdir -p "$home/.claude" "$home/.cache/boring-distill/queue" "$boring/vault/wiki" "$boring/agents/codex" "$boring/agents/shared" "$boring/src/ohmyboring/adapters" "$boring/scripts"
    touch "$boring/agents/codex/collect-sessions.py"
    touch "$boring/agents/shared/agent_wiring.py"
    # The double-recording probe reads this ledger: forty prompts over the last hour, none twice.
    ledger_now="$(date +%s)"
    n=0
    while [ "$n" -lt 40 ]; do
        printf '{"ts": %s, "session_id": "s%s", "prompt_words": ["w%s"]}\n' "$((ledger_now - n * 60))" "$((n % 4))" "$n"
        n=$((n + 1))
    done >"$home/.cache/boring-distill/injections.jsonl"

    # The scripts hermes runs are a separate artifact from the checkout: merging a briefing
    # change does not copy it to ~/.hermes/scripts. Default the fixture to the deployed state
    # so the healthy path is exercised by every existing case.
    mkdir -p "$boring/agents/hermes" "$home/.hermes/scripts"
    for n in briefing.py slack_briefing.py; do
        printf 'current %s\n' "$n" >"$boring/agents/hermes/$n"
        case "${DOCTOR_HERMES_STATE:-match}" in
            drift) printf 'shipped twelve days ago %s\n' "$n" >"$home/.hermes/scripts/$n" ;;
            missing) rm -f "$home/.hermes/scripts/$n" ;;
            *) printf 'current %s\n' "$n" >"$home/.hermes/scripts/$n" ;;
        esac
    done
    # The plugins ship in the same checkout and are imported from ~/.hermes/plugins — the
    # same deployed-state fixture as the scripts above. boring-memory rides its own state
    # knob so drift on either plugin is reachable on its own.
    for plugin_name in boring-card boring-memory; do
        mkdir -p "$boring/agents/hermes/plugins/$plugin_name" "$home/.hermes/plugins/$plugin_name"
        for n in plugin.yaml __init__.py; do
            printf 'current plugin %s\n' "$n" >"$boring/agents/hermes/plugins/$plugin_name/$n"
            state="${DOCTOR_CARD_PLUGIN_STATE:-match}"
            [ "$plugin_name" = boring-memory ] && state="${DOCTOR_MEMORY_PLUGIN_STATE:-match}"
            case "$state" in
                drift) printf 'old plugin %s\n' "$n" >"$home/.hermes/plugins/$plugin_name/$n" ;;
                missing) rm -f "$home/.hermes/plugins/$plugin_name/$n" ;;
                *) printf 'current plugin %s\n' "$n" >"$home/.hermes/plugins/$plugin_name/$n" ;;
            esac
        done
    done
    [ "${DOCTOR_HERMES_STATE:-match}" = none ] && rm -rf "$home/.hermes"
    touch "$home/.cache/boring-distill/session.ts"
    mkdir -p "$home/.cache/oh-my-boring"
    if [ "${DOCTOR_SPOOL_ROWS:-0}" -gt 0 ] 2>/dev/null; then
        spool_ts="$(window_ts 9)"
        n=0
        while [ "$n" -lt "$DOCTOR_SPOOL_ROWS" ]; do
            printf '%s\n' "{\"event\":\"injection_uptake\",\"session_id\":\"spooled-session\",\"ts\":\"$spool_ts\"}" >>"$home/.cache/oh-my-boring/events.ndjson"
            n=$((n + 1))
        done
    fi
    [ "$with_note" = yes ] && touch "$boring/vault/wiki/wiki-0001.md"
    printf 'DRUDGE_TOKEN=local\n' >"$boring/.env"
    chmod 600 "$boring/.env"
    cat >"$boring/boring.json" <<'JSON'
{"llm":{"provider":"ollama","base_url":"http://localhost:11434/v1"}}
JSON
    # Real shape, not the flat list (a1) greps: (a1b) replays the SessionEnd command, so the
    # fixture must carry one in the repaired read-stdin-into-a-file-first form.
    cat >"$home/.claude/settings.json" <<'JSON'
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"f=$(mktemp); cat > \"$f\"; nohup sh -c 'python3 ~/oh-my-boring/hooks/distill-session.py < \"$0\"; rm -f \"$0\"' \"$f\" >/dev/null 2>&1 &"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"python3 ~/oh-my-boring/hooks/recall.py"}]}]}}
JSON
    # The host CLI is the real debug drudge behind a wrapper (scripts/lib/fake_host_cli.sh).
    # DOCTOR_HOST_CLI=none leaves it out, DOCTOR_HOST_CLI=old installs one without events/doctor-probe.
    case "${DOCTOR_HOST_CLI:-real}" in
        none) ;;
        old) install_old_host_cli "$boring" ;;
        *) install_host_cli "$boring" "${DOCTOR_HOST_CLI_SHA:-}" ;;
    esac
    cat >"$boring/scripts/verify-llm.sh" <<'SH'
#!/bin/sh
if [ "${DOCTOR_VERIFY_LLM_FAIL:-0}" = 1 ]; then
    echo "verify-llm failed by test"
    exit 1
fi
echo "verify-llm ok"
SH
    chmod +x "$boring/scripts/verify-llm.sh"
}

# doctor compares the engine's build_sha against `git -C "$BORING_HOME" rev-parse HEAD`, so a
# fixture that is not a repo can only ever reach the "cannot read HEAD" branch. This makes the
# case a one-commit repo and prints the sha the assertions compare against.
make_case_repo() {
    case_dir="$1"
    make_case "$case_dir" yes
    git init -q "$case_dir/boring"
    git -C "$case_dir/boring" \
        -c user.email=fixture@example.invalid -c user.name=fixture -c commit.gpgsign=false \
        commit -q --allow-empty -m "fixture head"
    git -C "$case_dir/boring" rev-parse HEAD
}

run_strict() {
    case_dir="$1"
    out="$2"
    # The engine reads of (d4c) need an engine that answers: the stub (an empty entries list for any
    # query) stands in, so a strict pass is not red for a dead engine. Scenes of their own override it.
    # BORING_HERMES_HOME points at a dir with no cron/jobs.json: the card check's 모름 warn must
    # not read the developer's real ~/.hermes morning-card record into a strict verdict.
    HOME="$case_dir/home" \
    DOCTOR_FAKE_LOOPING="${DOCTOR_FAKE_LOOPING:-}" \
    BORING_HOME="$case_dir/boring" \
    BORING_URL="http://127.0.0.1:7700" \
    BORING_EVENT_SINK_URL="${BORING_EVENT_SINK_URL:-http://127.0.0.1:$INGEST_STUB_PORT/events}" \
    BORING_EVENT_LOG="$case_dir/home/.cache/oh-my-boring/events.ndjson" \
    BORING_READINESS_NOTE_MAX_HOURS="${BORING_READINESS_NOTE_MAX_HOURS:-48}" \
    BORING_HERMES_HOME="${DOCTOR_TEST_HERMES_HOME:-$case_dir/hermes.absent}" \
    DOCTOR_AGENT_MOUNTS="${DOCTOR_AGENT_MOUNTS:-}" \
    DOCTOR_AGENT_INSPECT_FAIL="${DOCTOR_AGENT_INSPECT_FAIL:-0}" \
    DOCTOR_UV_CALLS="$case_dir/uv.calls" \
    BORING_EVENT_LOG="$case_dir/home/.cache/oh-my-boring/events.ndjson" \
    PATH="$TMP/fakebin:$PATH" \
    sh "${DOCTOR_SH:-$ROOT/scripts/doctor.sh}" --strict >"$out" 2>&1
}

# add_hook <case_dir> <command> appends a UserPromptSubmit hook to the fixture's settings (the
# SessionEnd command (a1b) replays stays).
add_hook() {
    "$REAL_PY" - "$1/home/.claude/settings.json" "$2" <<'PY'
import json, sys
path, cmd = sys.argv[1], sys.argv[2]
with open(path) as fh:
    doc = json.load(fh)
doc["hooks"]["UserPromptSubmit"].append({"hooks": [{"type": "command", "command": cmd}]})
with open(path, "w") as fh:
    json.dump(doc, fh)
PY
}

make_fake_path "$TMP/fakebin"

make_case "$TMP/pass" yes
if ! run_strict "$TMP/pass" "$TMP/pass.out"; then
    cat "$TMP/pass.out"
    echo "FAIL: strict doctor should pass when every readiness proof exists" >&2
    exit 1
fi
# The event row is written by the real drudge into the fixture's spool: read it back from there.
event_row() { # <case-dir> <status> — the doctor/readiness row with that status, if any
    grep -F '"component": "doctor"' "$1/home/.cache/oh-my-boring/events.ndjson" 2>/dev/null \
        | grep -F '"event": "readiness"' | grep -F "\"status\": \"$2\", \"strict\": 1" || true
}
[ -n "$(event_row "$TMP/pass" ok)" ] || {
    cat "$TMP/pass/home/.cache/oh-my-boring/events.ndjson" 2>/dev/null || true
    echo "FAIL: strict doctor pass event was not recorded" >&2
    exit 1
}
# (a1b) control: the strict pass above only proves the probe did not fail readiness; assert
# the ok line itself, or a check that never prints cannot be told from one that passes.
grep -q "✓ SessionEnd hook delivers its stdin to distill-session.py" "$TMP/pass.out" || {
    cat "$TMP/pass.out"
    echo "FAIL: the healthy case must say the SessionEnd payload is delivered" >&2
    exit 1
}
# (d5f) control: the healthy case prints both yardsticks with numerator and denominator.
grep -q "✓ graph A linked by a shared concept 80/100 notes (80.0%) · B concepts on one note 20/50 concepts (40.0%, lower is better)" "$TMP/pass.out" || {
    cat "$TMP/pass.out"
    echo "FAIL: the healthy case must print graph A and B with their denominators" >&2
    exit 1
}
# (d5g) control: fixed graph a-b-c / d-e / f → 1 of 6 notes without a concept, 1 of 4 concepts on
# one note, largest component 3 of 6 notes, 3 owner merges of 4 presses.
grep -qF "✓ graph 1 notes with no concept 1/6 (16.7%, lower is better) · 2 concepts on one note 1/4 (25.0%, same count as B, lower is better) · 3 notes in the largest connected component 3/6 (50.0%, higher is better)" "$TMP/pass.out" || {
    cat "$TMP/pass.out"
    echo "FAIL: the healthy case must print graph 1·2·3 with their denominators" >&2
    exit 1
}
grep -qF "✓ graph 4 concept merge approval 3/4 presses (75.0%," "$TMP/pass.out" || {
    cat "$TMP/pass.out"
    echo "FAIL: the healthy case must print graph 4 as merges over presses" >&2
    exit 1
}

make_case "$TMP/fail" no
if run_strict "$TMP/fail" "$TMP/fail.out"; then
    cat "$TMP/fail.out"
    echo "FAIL: strict doctor should fail without a distilled note" >&2
    exit 1
fi
case "$(cat "$TMP/fail.out")" in
  *"readiness: one or more doctor checks failed"*) ;;
  *)
    cat "$TMP/fail.out"
    echo "FAIL: strict doctor failure message missing" >&2
    exit 1
    ;;
esac
[ -n "$(event_row "$TMP/fail" failed)" ] || {
    cat "$TMP/fail/home/.cache/oh-my-boring/events.ndjson" 2>/dev/null || true
    echo "FAIL: strict doctor failure event was not recorded" >&2
    exit 1
}

make_case "$TMP/provider-fail" yes
if ( DOCTOR_VERIFY_LLM_FAIL=1 run_strict "$TMP/provider-fail" "$TMP/provider-fail.out" ); then
    cat "$TMP/provider-fail.out"
    echo "FAIL: strict doctor should fail when verify-llm fails" >&2
    exit 1
fi
case "$(cat "$TMP/provider-fail.out")" in
  *"LLM provider/model/embed contract failed"*) ;;
  *)
    cat "$TMP/provider-fail.out"
    echo "FAIL: strict doctor did not surface verify-llm failure" >&2
    exit 1
    ;;
esac

make_case "$TMP/stale-note" yes
old_note="$TMP/stale-note/boring/vault/wiki/wiki-0001.md"
old_epoch=$(( $(date +%s) - 7200 ))
python3 -c 'import os, sys; os.utime(sys.argv[1], (int(sys.argv[2]), int(sys.argv[2])))' "$old_note" "$old_epoch"
if ( BORING_READINESS_NOTE_MAX_HOURS=1 run_strict "$TMP/stale-note" "$TMP/stale-note.out" ); then
    cat "$TMP/stale-note.out"
    echo "FAIL: strict doctor should fail when newest note is stale" >&2
    exit 1
fi
case "$(cat "$TMP/stale-note.out")" in
  *"note_freshness age_s="*"newest note is stale"*) ;;
  *)
    cat "$TMP/stale-note.out"
    echo "FAIL: strict doctor did not report note freshness failure" >&2
    exit 1
    ;;
esac

# Ids pass four digits at wiki-10000: a text sort puts wiki-9999 last, so freshness read the
# old note and went red while wiki-10000 was minutes old.
make_case "$TMP/five-digit-id" yes
five_wiki="$TMP/five-digit-id/boring/vault/wiki"
touch "$five_wiki/wiki-9999.md" "$five_wiki/wiki-10000.md"
python3 -c 'import os, sys; os.utime(sys.argv[1], (int(sys.argv[2]), int(sys.argv[2])))' "$five_wiki/wiki-0001.md" "$old_epoch"
python3 -c 'import os, sys; os.utime(sys.argv[1], (int(sys.argv[2]), int(sys.argv[2])))' "$five_wiki/wiki-9999.md" "$old_epoch"
( BORING_READINESS_NOTE_MAX_HOURS=1 run_strict "$TMP/five-digit-id" "$TMP/five-digit-id.out" ) || true
case "$(cat "$TMP/five-digit-id.out")" in
  *"newest note is stale"*|*"path=$five_wiki/wiki-9999.md"*)
    cat "$TMP/five-digit-id.out"
    echo "FAIL: doctor picked wiki-9999 over wiki-10000 as the newest note" >&2
    exit 1
    ;;
  *"note_freshness age_s="*"path=$five_wiki/wiki-10000.md"*) ;;
  *)
    cat "$TMP/five-digit-id.out"
    echo "FAIL: doctor did not report note freshness for wiki-10000" >&2
    exit 1
    ;;
esac

# A vault past the argument limit: the live one has 19,280 notes, and an expanded glob handed to
# `ls` died with E2BIG and read as "no distilled notes". Long names reach the limit with 9,000
# files, on Linux (2 MiB) as well as macOS (1 MiB).
make_case "$TMP/many-notes" yes
many_wiki="$TMP/many-notes/boring/vault/wiki"
many_filler="$(printf '%0230d' 0)"
many_i=1
while [ "$many_i" -le 9000 ]; do
    : >"$many_wiki/wiki-$many_filler-wiki-$many_i.md"
    many_i=$((many_i + 1))
done
( BORING_READINESS_NOTE_MAX_HOURS=1 run_strict "$TMP/many-notes" "$TMP/many-notes.out" ) || true
grep -qF "path=$many_wiki/wiki-$many_filler-wiki-9000.md" "$TMP/many-notes.out" || {
    tail -n 20 "$TMP/many-notes.out"
    echo "FAIL: doctor did not find the newest note in a vault past the argument limit" >&2
    exit 1
}

# Control: a readable, empty folder is the real "no notes", not a failed read.
grep -qF "✗ no distilled notes in $TMP/fail/boring/vault/wiki/" "$TMP/fail.out" || {
    cat "$TMP/fail.out"
    echo "FAIL: an empty wiki folder must say there are no distilled notes" >&2
    exit 1
}

# A listing that failed read nothing, so it must not claim the folder is empty.
make_case "$TMP/unreadable-wiki" yes
rm -rf "$TMP/unreadable-wiki/boring/vault/wiki"
if ( run_strict "$TMP/unreadable-wiki" "$TMP/unreadable-wiki.out" ); then
    cat "$TMP/unreadable-wiki.out"
    echo "FAIL: strict doctor should fail when the note folder cannot be listed" >&2
    exit 1
fi
grep -qF "✗ cannot measure newest note — find:" "$TMP/unreadable-wiki.out" || {
    cat "$TMP/unreadable-wiki.out"
    echo "FAIL: a failed listing must be red with its reason" >&2
    exit 1
}
if grep -qF "no distilled notes" "$TMP/unreadable-wiki.out"; then
    cat "$TMP/unreadable-wiki.out"
    echo "FAIL: a failed listing must not read as an empty folder" >&2
    exit 1
fi

make_case "$TMP/stale-marker" yes
touch "$TMP/stale-marker/home/.cache/boring-distill/stale.pending"
old_marker_epoch=$(( $(date +%s) - 7200 ))
python3 -c 'import os, sys; os.utime(sys.argv[1], (int(sys.argv[2]), int(sys.argv[2])))' "$TMP/stale-marker/home/.cache/boring-distill/stale.pending" "$old_marker_epoch"
if ( BORING_READINESS_PENDING_TTL=60 run_strict "$TMP/stale-marker" "$TMP/stale-marker.out" ); then
    cat "$TMP/stale-marker.out"
    echo "FAIL: strict doctor should fail when pending marker is stale" >&2
    exit 1
fi
case "$(cat "$TMP/stale-marker.out")" in
  *"marker_health writable=1 stale_pending=1"*) ;;
  *)
    cat "$TMP/stale-marker.out"
    echo "FAIL: strict doctor did not report stale marker failure" >&2
    exit 1
    ;;
esac

# (d2b) dead markers vs the reviewed known-losses list (data/local/known-losses.tsv, gitignored:
# session id <TAB> note ref). Listed = informational line; unlisted = red.
write_known_losses() {
    mkdir -p "$1/boring/data/local"
    printf 'aaaaaaaa-0000-0000-0000-000000000001\tdecision-test-1\n' >"$1/boring/data/local/known-losses.tsv"
}

make_case "$TMP/dead-unlisted" yes
write_known_losses "$TMP/dead-unlisted"
touch "$TMP/dead-unlisted/home/.cache/boring-distill/bbbbbbbb-0000-0000-0000-000000000002.dead"
if run_strict "$TMP/dead-unlisted" "$TMP/dead-unlisted.out"; then
    cat "$TMP/dead-unlisted.out"
    echo "FAIL: an unlisted dead marker must turn strict doctor red" >&2
    exit 1
fi
case "$(cat "$TMP/dead-unlisted.out")" in
  *"✗ marker health failed"*) ;;
  *) cat "$TMP/dead-unlisted.out"; echo "FAIL: unlisted dead marker not reported as marker health failure" >&2; exit 1 ;;
esac

make_case "$TMP/dead-listed" yes
write_known_losses "$TMP/dead-listed"
touch "$TMP/dead-listed/home/.cache/boring-distill/aaaaaaaa-0000-0000-0000-000000000001.dead"
if ! run_strict "$TMP/dead-listed" "$TMP/dead-listed.out"; then
    cat "$TMP/dead-listed.out"
    echo "FAIL: a listed dead marker must not turn strict doctor red" >&2
    exit 1
fi
case "$(cat "$TMP/dead-listed.out")" in
  *"known losses 1 (decision-test-1)"*) ;;
  *) cat "$TMP/dead-listed.out"; echo "FAIL: listed dead marker not shown as 'known losses 1 (decision-test-1)'" >&2; exit 1 ;;
esac

# List file absent while a dead marker exists: a separate red line, not the "unlisted" one.
make_case "$TMP/dead-nolist" yes
touch "$TMP/dead-nolist/home/.cache/boring-distill/aaaaaaaa-0000-0000-0000-000000000001.dead"
if run_strict "$TMP/dead-nolist" "$TMP/dead-nolist.out"; then
    cat "$TMP/dead-nolist.out"
    echo "FAIL: a missing known-losses list must turn strict doctor red" >&2
    exit 1
fi
case "$(cat "$TMP/dead-nolist.out")" in
  *"✗ known-losses list missing — cannot measure dead markers"*"data/local/known-losses.tsv"*) ;;
  *) cat "$TMP/dead-nolist.out"; echo "FAIL: missing known-losses list not reported as cannot-measure" >&2; exit 1 ;;
esac

make_case "$TMP/dead-mixed" yes
write_known_losses "$TMP/dead-mixed"
touch "$TMP/dead-mixed/home/.cache/boring-distill/aaaaaaaa-0000-0000-0000-000000000001.dead"
touch "$TMP/dead-mixed/home/.cache/boring-distill/bbbbbbbb-0000-0000-0000-000000000002.dead"
if run_strict "$TMP/dead-mixed" "$TMP/dead-mixed.out"; then
    cat "$TMP/dead-mixed.out"
    echo "FAIL: a listed plus an unlisted dead marker must still be red" >&2
    exit 1
fi
case "$(cat "$TMP/dead-mixed.out")" in
  *"dead_letter=1 "*"✗ marker health failed"*|*"✗ marker health failed"*) ;;
  *) cat "$TMP/dead-mixed.out"; echo "FAIL: mixed case not reported red" >&2; exit 1 ;;
esac

make_case "$TMP/invalid-ttl" yes
if ( BORING_READINESS_PENDING_TTL=abc run_strict "$TMP/invalid-ttl" "$TMP/invalid-ttl.out" ); then
    cat "$TMP/invalid-ttl.out"
    echo "FAIL: strict doctor should fail on invalid marker TTL" >&2
    exit 1
fi
case "$(cat "$TMP/invalid-ttl.out")" in
  *"invalid pending marker TTL 'abc'"*) ;;
  *)
    cat "$TMP/invalid-ttl.out"
    echo "FAIL: strict doctor did not report invalid marker TTL" >&2
    exit 1
    ;;
esac

# (a2b) deploy drift. Merging is not deploying — ten merged PRs ran nowhere for two days once.
# The check only warns, so nothing but these assertions can tell it from a deleted block.
make_case "$TMP/build-sha-absent" yes
if ! run_strict "$TMP/build-sha-absent" "$TMP/build-sha-absent.out"; then
    cat "$TMP/build-sha-absent.out"
    echo "FAIL: a missing build_sha is a warning, not a strict failure" >&2
    exit 1
fi
case "$(cat "$TMP/build-sha-absent.out")" in
  *"engine reports no build_sha"*) ;;
  *)
    cat "$TMP/build-sha-absent.out"
    echo "FAIL: strict doctor did not report the missing build_sha" >&2
    exit 1
    ;;
esac

head_sha="$(make_case_repo "$TMP/build-sha-drift")"
# Drift fails readiness as of 2026-08-25. It was a warning, and the warning did not work:
# #221 sat merged-but-not-deployed and collected zero labels while readiness stayed green.
if ( DOCTOR_BUILD_SHA=deadbeefdeadbeefdeadbeefdeadbeefdeadbeef \
     run_strict "$TMP/build-sha-drift" "$TMP/build-sha-drift.out" ); then
    cat "$TMP/build-sha-drift.out"
    echo "FAIL: deploy drift must fail strict readiness, not merely warn" >&2
    exit 1
fi
case "$(cat "$TMP/build-sha-drift.out")" in
  *"DEPLOY DRIFT — engine runs deadbeef, checkout is at "*) ;;
  *)
    cat "$TMP/build-sha-drift.out"
    echo "FAIL: strict doctor did not report deploy drift" >&2
    exit 1
    ;;
esac
case "$(cat "$TMP/build-sha-drift.out")" in
  *"runs the checked-out commit"*)
    cat "$TMP/build-sha-drift.out"
    echo "FAIL: drifted engine was reported as running the checkout" >&2
    exit 1
    ;;
esac

matched_sha="$(make_case_repo "$TMP/build-sha-match")"
if ! ( DOCTOR_BUILD_SHA="$matched_sha" \
       run_strict "$TMP/build-sha-match" "$TMP/build-sha-match.out" ); then
    cat "$TMP/build-sha-match.out"
    echo "FAIL: strict doctor should pass when the engine runs the checkout" >&2
    exit 1
fi
case "$(cat "$TMP/build-sha-match.out")" in
  *"engine runs the checked-out commit ($(printf '%.8s' "$matched_sha"))"*) ;;
  *)
    cat "$TMP/build-sha-match.out"
    echo "FAIL: strict doctor did not confirm the engine runs the checkout" >&2
    exit 1
    ;;
esac
case "$(cat "$TMP/build-sha-match.out")" in
  *"DEPLOY DRIFT"*)
    cat "$TMP/build-sha-match.out"
    echo "FAIL: matching shas were reported as drift" >&2
    exit 1
    ;;
esac

# A docs-only commit under drudge/ after the built sha is not drift, for the image or the host CLI.
docs_sha="$(make_case_repo "$TMP/build-sha-docs")"
mkdir -p "$TMP/build-sha-docs/boring/drudge"
printf 'fixture docs\n' >"$TMP/build-sha-docs/boring/drudge/CLAUDE.md"
git -C "$TMP/build-sha-docs/boring" \
    -c user.email=fixture@example.invalid -c user.name=fixture -c commit.gpgsign=false \
    add drudge/CLAUDE.md
git -C "$TMP/build-sha-docs/boring" \
    -c user.email=fixture@example.invalid -c user.name=fixture -c commit.gpgsign=false \
    commit -q -m "docs only"
install_host_cli "$TMP/build-sha-docs/boring" "$docs_sha"
if ! ( DOCTOR_BUILD_SHA="$docs_sha" \
       run_strict "$TMP/build-sha-docs" "$TMP/build-sha-docs.out" ); then
    cat "$TMP/build-sha-docs.out"
    echo "FAIL: strict doctor should pass when later commits touch only drudge docs" >&2
    exit 1
fi
case "$(cat "$TMP/build-sha-docs.out")" in
  *"engine matches the checkout for drudge/"*"host CLI matches the checkout for drudge/"*) ;;
  *)
    cat "$TMP/build-sha-docs.out"
    echo "FAIL: a docs-only commit after the built sha was reported as drift" >&2
    exit 1
    ;;
esac
case "$(cat "$TMP/build-sha-docs.out")" in
  *"DEPLOY DRIFT"*)
    cat "$TMP/build-sha-docs.out"
    echo "FAIL: a docs-only commit after the built sha was reported as drift" >&2
    exit 1
    ;;
esac

# Control: a commit touching drudge/src/ is a build input — the drift line must fail.
rust_sha="$(make_case_repo "$TMP/build-sha-rust")"
mkdir -p "$TMP/build-sha-rust/boring/drudge/src"
printf 'fn fixture() {}\n' >"$TMP/build-sha-rust/boring/drudge/src/fixture.rs"
git -C "$TMP/build-sha-rust/boring" \
    -c user.email=fixture@example.invalid -c user.name=fixture -c commit.gpgsign=false \
    add drudge/src/fixture.rs
git -C "$TMP/build-sha-rust/boring" \
    -c user.email=fixture@example.invalid -c user.name=fixture -c commit.gpgsign=false \
    commit -q -m "rust change"
if ( DOCTOR_BUILD_SHA="$rust_sha" \
     run_strict "$TMP/build-sha-rust" "$TMP/build-sha-rust.out" ); then
    cat "$TMP/build-sha-rust.out"
    echo "FAIL: a drudge/src change after the built sha must fail strict readiness" >&2
    exit 1
fi
case "$(cat "$TMP/build-sha-rust.out")" in
  *"DEPLOY DRIFT — engine runs "*) ;;
  *)
    cat "$TMP/build-sha-rust.out"
    echo "FAIL: strict doctor did not report drift for a drudge/src change" >&2
    exit 1
    ;;
esac

# The Dockerfile is a build input too.
dockerfile_sha="$(make_case_repo "$TMP/build-sha-dockerfile")"
mkdir -p "$TMP/build-sha-dockerfile/boring/drudge"
printf 'FROM scratch\n' >"$TMP/build-sha-dockerfile/boring/drudge/Dockerfile"
git -C "$TMP/build-sha-dockerfile/boring" \
    -c user.email=fixture@example.invalid -c user.name=fixture -c commit.gpgsign=false \
    add drudge/Dockerfile
git -C "$TMP/build-sha-dockerfile/boring" \
    -c user.email=fixture@example.invalid -c user.name=fixture -c commit.gpgsign=false \
    commit -q -m "dockerfile change"
if ( DOCTOR_BUILD_SHA="$dockerfile_sha" \
     run_strict "$TMP/build-sha-dockerfile" "$TMP/build-sha-dockerfile.out" ); then
    cat "$TMP/build-sha-dockerfile.out"
    echo "FAIL: a drudge/Dockerfile change after the built sha must fail strict readiness" >&2
    exit 1
fi

# The fixture's own fakes are checked here, because a fake that answers an unmodelled call with
# exit 0 makes every future check built on it vacuous — that is #217's defect, and it was living
# in the fake curl until 2026-08-25. Nothing else in this file exercises an unmodelled call, so
# without this assertion the guard would be unprovable.
if "$TMP/fakebin/curl" -sf http://127.0.0.1:7700/some-endpoint-the-fake-does-not-model >/dev/null 2>&1; then
    echo "FAIL: fake curl answers unmodelled calls successfully — checks built on it are vacuous" >&2
    exit 1
fi

if "$TMP/fakebin/docker" compose logs boring-drudge >/dev/null 2>&1; then
    echo "FAIL: fake docker answers unmodelled calls successfully — checks built on it are vacuous" >&2
    exit 1
fi

# (a1) hook wiring. install.sh may register the tilde form, which the shell expands at run time
# but which a grep for the expanded path never matches — doctor called working hooks missing.
# Both cases carry a real-shape SessionEnd command so (a1b)'s probe has something to replay.
make_case "$TMP/hooks-tilde" yes
cat >"$TMP/hooks-tilde/home/.claude/settings.json" <<'JSON'
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"f=$(mktemp); cat > \"$f\"; nohup sh -c 'python3 ~/oh-my-boring/hooks/distill-session.py < \"$0\"; rm -f \"$0\"' \"$f\" >/dev/null 2>&1 &"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"python3 ~/oh-my-boring/hooks/recall.py"}]}]}}
JSON
if ! run_strict "$TMP/hooks-tilde" "$TMP/hooks-tilde.out"; then
    cat "$TMP/hooks-tilde.out"
    echo "FAIL: tilde-form hook paths are wired and must not be called missing" >&2
    exit 1
fi
case "$(cat "$TMP/hooks-tilde.out")" in
  *"Claude Code hooks wired in"*) ;;
  *)
    cat "$TMP/hooks-tilde.out"
    echo "FAIL: strict doctor did not recognise tilde-form hook wiring" >&2
    exit 1
    ;;
esac

# recall is registered as `drudge hook recall` once the port installs it; (a1) must call that wired.
make_case "$TMP/hooks-drudge" yes
mkdir -p "$TMP/hooks-drudge/hookbin"
printf '#!/bin/sh\nexit 0\n' >"$TMP/hooks-drudge/hookbin/drudge"
chmod +x "$TMP/hooks-drudge/hookbin/drudge"
cat >"$TMP/hooks-drudge/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"f=\$(mktemp); cat > \\"\$f\\"; nohup sh -c 'python3 ~/oh-my-boring/hooks/distill-session.py < \\"\$0\\"; rm -f \\"\$0\\"' \\"\$f\\" >/dev/null 2>&1 &"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"$TMP/hooks-drudge/hookbin/drudge hook recall"}]}]}}
JSON
if ! run_strict "$TMP/hooks-drudge" "$TMP/hooks-drudge.out"; then
    cat "$TMP/hooks-drudge.out"
    echo "FAIL: a recall hook registered as 'drudge hook recall' is wired and must not be called missing" >&2
    exit 1
fi
case "$(cat "$TMP/hooks-drudge.out")" in
  *"Claude Code hooks wired in"*) ;;
  *)
    cat "$TMP/hooks-drudge.out"
    echo "FAIL: strict doctor did not recognise the drudge hook wiring" >&2
    exit 1
    ;;
esac

# The same registration with the binary gone: wired on paper, exit 127 on every prompt. Red.
make_case "$TMP/hooks-drudge-nobin" yes
cat >"$TMP/hooks-drudge-nobin/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"f=\$(mktemp); cat > \\"\$f\\"; nohup sh -c 'python3 ~/oh-my-boring/hooks/distill-session.py < \\"\$0\\"; rm -f \\"\$0\\"' \\"\$f\\" >/dev/null 2>&1 &"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"$TMP/hooks-drudge-nobin/hookbin/drudge hook recall"}]}]}}
JSON
if run_strict "$TMP/hooks-drudge-nobin" "$TMP/hooks-drudge-nobin.out"; then
    cat "$TMP/hooks-drudge-nobin.out"
    echo "FAIL: a registered drudge hook with no binary must fail strict doctor" >&2
    exit 1
fi
case "$(cat "$TMP/hooks-drudge-nobin.out")" in
  *"registered hook binary"*"missing or not executable"*) ;;
  *)
    cat "$TMP/hooks-drudge-nobin.out"
    echo "FAIL: strict doctor did not name the missing hook binary" >&2
    exit 1
    ;;
esac

# Control for the one below: the same SessionStart registration with a binary that runs is wired and
# green. Without it, a doctor that cannot strip ` hook session-start` off the registered path would
# call every working registration missing, and the red case below could not tell that from a find.
make_case "$TMP/hooks-start-ok" yes
mkdir -p "$TMP/hooks-start-ok/hookbin"
printf '#!/bin/sh\nexit 0\n' >"$TMP/hooks-start-ok/hookbin/drudge"
chmod +x "$TMP/hooks-start-ok/hookbin/drudge"
cat >"$TMP/hooks-start-ok/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"f=\$(mktemp); cat > \\"\$f\\"; nohup sh -c 'python3 ~/oh-my-boring/hooks/distill-session.py < \\"\$0\\"; rm -f \\"\$0\\"' \\"\$f\\" >/dev/null 2>&1 &"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"python3 ~/oh-my-boring/hooks/recall.py"}]}],"SessionStart":[{"hooks":[{"type":"command","command":"$TMP/hooks-start-ok/hookbin/drudge hook session-start","async":true}]}]}}
JSON
if ! run_strict "$TMP/hooks-start-ok" "$TMP/hooks-start-ok.out"; then
    cat "$TMP/hooks-start-ok.out"
    echo "FAIL: a session-start hook registered as 'drudge hook session-start' with a running binary must pass strict doctor" >&2
    exit 1
fi
case "$(cat "$TMP/hooks-start-ok.out")" in
  *"registered hook binary"*"missing or not executable"*)
    cat "$TMP/hooks-start-ok.out"
    echo "FAIL: strict doctor called a working session-start registration missing" >&2
    exit 1
    ;;
esac
echo "ok - a working \`drudge hook session-start\` registration is not called missing"

# The SessionStart hook registered as `drudge hook session-start` with its binary gone is the same
# red: it exits 127 at every session start, and only the registered binary names it.
make_case "$TMP/hooks-start-nobin" yes
cat >"$TMP/hooks-start-nobin/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"f=\$(mktemp); cat > \\"\$f\\"; nohup sh -c 'python3 ~/oh-my-boring/hooks/distill-session.py < \\"\$0\\"; rm -f \\"\$0\\"' \\"\$f\\" >/dev/null 2>&1 &"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"python3 ~/oh-my-boring/hooks/recall.py"}]}],"SessionStart":[{"hooks":[{"type":"command","command":"$TMP/hooks-start-nobin/hookbin/drudge hook session-start","async":true}]}]}}
JSON
if run_strict "$TMP/hooks-start-nobin" "$TMP/hooks-start-nobin.out"; then
    cat "$TMP/hooks-start-nobin.out"
    echo "FAIL: a registered session-start hook with no binary must fail strict doctor" >&2
    exit 1
fi
case "$(cat "$TMP/hooks-start-nobin.out")" in
  *"registered hook binary"*"missing or not executable"*) ;;
  *)
    cat "$TMP/hooks-start-nobin.out"
    echo "FAIL: strict doctor did not name the missing session-start binary" >&2
    exit 1
    ;;
esac

make_case "$TMP/hooks-partial" yes
cat >"$TMP/hooks-partial/home/.claude/settings.json" <<'JSON'
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"f=$(mktemp); cat > \"$f\"; nohup sh -c 'python3 ~/oh-my-boring/hooks/distill-session.py < \"$0\"; rm -f \"$0\"' \"$f\" >/dev/null 2>&1 &"}]}]}}
JSON
if run_strict "$TMP/hooks-partial" "$TMP/hooks-partial.out"; then
    cat "$TMP/hooks-partial.out"
    echo "FAIL: strict doctor should fail when only one hook is wired" >&2
    exit 1
fi
case "$(cat "$TMP/hooks-partial.out")" in
  *"Claude Code hooks missing in"*) ;;
  *)
    cat "$TMP/hooks-partial.out"
    echo "FAIL: strict doctor did not report the half-wired hooks" >&2
    exit 1
    ;;
esac

# (a1b) The registered command can be present and still dead: a command backgrounded with `&`
# gets /dev/null as stdin, which is how the real hook ran for months — registered, firing,
# receiving nothing, with >/dev/null swallowing the error. The check must go red on that exact
# old form, stay green on the repaired form (every case above exercises it), and treat a
# missing SessionEnd entry as a failure rather than a silent pass.
( make_case "$TMP/sessionend-drops-stdin" yes
  cat >"$TMP/sessionend-drops-stdin/home/.claude/settings.json" <<'JSON'
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"DISTILL_COMPANY_CWD=marketboro nohup python3 ~/oh-my-boring/hooks/distill-session.py >/dev/null 2>&1 &"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"python3 ~/oh-my-boring/hooks/recall.py"}]}]}}
JSON
  if run_strict "$TMP/sessionend-drops-stdin" "$TMP/sessionend-drops-stdin.out"; then
      cat "$TMP/sessionend-drops-stdin.out"
      echo "FAIL: the backgrounded-stdin mutant must fail strict doctor" >&2
      exit 1
  fi
  grep -q "✗ SessionEnd hook drops its stdin" "$TMP/sessionend-drops-stdin.out" || {
      cat "$TMP/sessionend-drops-stdin.out"
      echo "FAIL: the dropped-stdin mutant must be named, not merely counted" >&2
      exit 1
  }
  echo "ok - a SessionEnd command that backgrounds stdin away fails readiness" )

# (a1b) with the hook registered as `<binary> hook distill`: the binary is swapped for a POSIX-sh
# sentinel (no Python runs), and the binary is asked whether it knows the hook at all.
( make_case "$TMP/distill-drudge" yes
  mkdir -p "$TMP/distill-drudge/hookbin"
  printf '#!/bin/sh\nexit 0\n' >"$TMP/distill-drudge/hookbin/drudge"
  chmod +x "$TMP/distill-drudge/hookbin/drudge"
  cat >"$TMP/distill-drudge/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"$TMP/distill-drudge/hookbin/drudge hook distill","timeout":130,"async":true}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"$TMP/distill-drudge/hookbin/drudge hook recall"}]}]}}
JSON
  run_strict "$TMP/distill-drudge" "$TMP/distill-drudge.out" || {
      cat "$TMP/distill-drudge.out"
      echo "FAIL: a SessionEnd hook registered as 'drudge hook distill' that delivers stdin must pass" >&2
      exit 1
  }
  grep -qF "✓ SessionEnd hook delivers its stdin to drudge hook distill" "$TMP/distill-drudge.out" || {
      cat "$TMP/distill-drudge.out"
      echo "FAIL: the drudge-registered SessionEnd hook was not probed" >&2
      exit 1
  }
  [ ! -s "$TMP/distill-drudge/uv.calls" ] || ! grep -q "sentinel" "$TMP/distill-drudge/uv.calls" || {
      echo "FAIL: the drudge-registered probe ran a Python sentinel" >&2
      exit 1
  }
  echo "ok - a drudge-registered SessionEnd hook is probed with a shell sentinel" )

# (a1b) the same registration with the binary path in quotes (`"<binary>" hook distill`, in the file
# as \"): doctor still finds the command, asks the binary and probes it, as for the bare path.
( make_case "$TMP/distill-drudge-quoted" yes
  mkdir -p "$TMP/distill-drudge-quoted/hookbin"
  printf '#!/bin/sh\nexit 0\n' >"$TMP/distill-drudge-quoted/hookbin/drudge"
  chmod +x "$TMP/distill-drudge-quoted/hookbin/drudge"
  cat >"$TMP/distill-drudge-quoted/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"\"$TMP/distill-drudge-quoted/hookbin/drudge\" hook distill","timeout":130,"async":true}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"\"$TMP/distill-drudge-quoted/hookbin/drudge\" hook recall"}]}]}}
JSON
  run_strict "$TMP/distill-drudge-quoted" "$TMP/distill-drudge-quoted.out" || {
      cat "$TMP/distill-drudge-quoted.out"
      echo "FAIL: a SessionEnd hook registered as '\"drudge\" hook distill' that delivers stdin must pass" >&2
      exit 1
  }
  grep -qF "✓ SessionEnd hook delivers its stdin to drudge hook distill" "$TMP/distill-drudge-quoted.out" || {
      cat "$TMP/distill-drudge-quoted.out"
      echo "FAIL: the quoted drudge registration was not probed" >&2
      exit 1
  }
  echo "ok - a drudge hook registered with a quoted binary path is probed like the bare one" )

( make_case "$TMP/distill-drudge-quoted-old" yes
  mkdir -p "$TMP/distill-drudge-quoted-old/hookbin"
  printf '#!/bin/sh\n[ "${2:-}" = distill ] && exit 2\nexit 0\n' >"$TMP/distill-drudge-quoted-old/hookbin/drudge"
  chmod +x "$TMP/distill-drudge-quoted-old/hookbin/drudge"
  cat >"$TMP/distill-drudge-quoted-old/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"\"$TMP/distill-drudge-quoted-old/hookbin/drudge\" hook distill"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"\"$TMP/distill-drudge-quoted-old/hookbin/drudge\" hook recall"}]}]}}
JSON
  if run_strict "$TMP/distill-drudge-quoted-old" "$TMP/distill-drudge-quoted-old.out"; then
      cat "$TMP/distill-drudge-quoted-old.out"
      echo "FAIL: a quoted registered binary that does not know 'hook distill' must fail strict doctor" >&2
      exit 1
  fi
  grep -qF 'does not know `hook distill`' "$TMP/distill-drudge-quoted-old.out" || {
      cat "$TMP/distill-drudge-quoted-old.out"
      echo "FAIL: the quoted binary that predates 'hook distill' must be named" >&2
      exit 1
  }
  echo "ok - a quoted binary that does not know 'hook distill' fails readiness" )

# (a1) reads the registered binary's path out of settings.json whole: single quotes, double quotes
# (`\"` in the file) and a space inside the quotes. It read `'/p/drudge' hook distill` as `'/p/drudge`
# (a false "missing") and cut a spaced path at its first space.
for variant in single single-space double-space; do
  ( case_dir="$TMP/a1-quoting-$variant"
    make_case "$case_dir" yes
    case "$variant" in *-space) bindir="$case_dir/hook bin" ;; *) bindir="$case_dir/hookbin" ;; esac
    mkdir -p "$bindir"
    printf '#!/bin/sh\nexit 0\n' >"$bindir/drudge"
    chmod +x "$bindir/drudge"
    case "$variant" in
      single*) q="'$bindir/drudge'" ;;
      *) q="\\\"$bindir/drudge\\\"" ;;
    esac
    cat >"$case_dir/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"$q hook distill","timeout":130,"async":true}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"$q hook recall"}]}]}}
JSON
    # Strict pass is asserted for the unspaced path only: the hook-paths probe (a separate reader,
    # `drudge doctor-probe hook-paths`) splits a command at spaces and still names a spaced path
    # missing. That is not this loop's; the spaced cases assert what this loop says.
    run_strict "$case_dir" "$case_dir.out" || case "$variant" in
        *-space) : ;;
        *)
            cat "$case_dir.out"
            echo "FAIL: ($variant) a registered binary that runs must pass strict doctor" >&2
            exit 1
            ;;
    esac
    grep -qF "✓ Claude Code hooks wired" "$case_dir.out" || {
        cat "$case_dir.out"
        echo "FAIL: ($variant) the registration was not read as wired" >&2
        exit 1
    }
    if grep -qF 'registered hook binary' "$case_dir.out"; then
        cat "$case_dir.out"
        echo "FAIL: ($variant) a registered binary that runs was reported missing" >&2
        exit 1
    fi
    # control: the same registration with the binary gone is still caught, and the whole path named.
    rm "$bindir/drudge"
    if run_strict "$case_dir" "$case_dir.gone.out"; then
        cat "$case_dir.gone.out"
        echo "FAIL: ($variant) a registered binary that is gone must fail strict doctor" >&2
        exit 1
    fi
    grep -qF "registered hook binary $bindir/drudge is missing" "$case_dir.gone.out" || {
        cat "$case_dir.gone.out"
        echo "FAIL: ($variant) the missing binary must be named with its whole path" >&2
        exit 1
    }
    echo "ok - a registered binary path in $variant quoting is read whole" )
done

( make_case "$TMP/distill-drudge-old" yes
  mkdir -p "$TMP/distill-drudge-old/hookbin"
  printf '#!/bin/sh\n[ "${2:-}" = distill ] && exit 2\nexit 0\n' >"$TMP/distill-drudge-old/hookbin/drudge"
  chmod +x "$TMP/distill-drudge-old/hookbin/drudge"
  cat >"$TMP/distill-drudge-old/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"$TMP/distill-drudge-old/hookbin/drudge hook distill"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"$TMP/distill-drudge-old/hookbin/drudge hook recall"}]}]}}
JSON
  if run_strict "$TMP/distill-drudge-old" "$TMP/distill-drudge-old.out"; then
      cat "$TMP/distill-drudge-old.out"
      echo "FAIL: a registered binary that does not know 'hook distill' must fail strict doctor" >&2
      exit 1
  fi
  grep -qF 'does not know `hook distill`' "$TMP/distill-drudge-old.out" || {
      cat "$TMP/distill-drudge-old.out"
      echo "FAIL: the binary that predates 'hook distill' must be named" >&2
      exit 1
  }
  event_row "$TMP/distill-drudge-old" failed | grep -qF '"failed_hookprobe": 1' || {
      echo "FAIL: the doctor event does not carry failed_hookprobe=1 for a binary that does not know the hook" >&2
      exit 1
  }
  echo "ok - a binary that does not know 'hook distill' fails readiness with failed_hookprobe" )

( make_case "$TMP/distill-drudge-bg" yes
  mkdir -p "$TMP/distill-drudge-bg/hookbin"
  printf '#!/bin/sh\nexit 0\n' >"$TMP/distill-drudge-bg/hookbin/drudge"
  chmod +x "$TMP/distill-drudge-bg/hookbin/drudge"
  cat >"$TMP/distill-drudge-bg/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"$TMP/distill-drudge-bg/hookbin/drudge hook distill >/dev/null 2>&1 &"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"$TMP/distill-drudge-bg/hookbin/drudge hook recall"}]}]}}
JSON
  if run_strict "$TMP/distill-drudge-bg" "$TMP/distill-drudge-bg.out"; then
      cat "$TMP/distill-drudge-bg.out"
      echo "FAIL: a drudge hook backgrounded away from its stdin must fail strict doctor" >&2
      exit 1
  fi
  grep -qF "✗ SessionEnd hook drops its stdin" "$TMP/distill-drudge-bg.out" || {
      cat "$TMP/distill-drudge-bg.out"
      echo "FAIL: the dropped stdin of a drudge registration must be named" >&2
      exit 1
  }
  echo "ok - a drudge hook that backgrounds stdin away fails readiness" )

( make_case "$TMP/sessionend-absent" yes
  cat >"$TMP/sessionend-absent/home/.claude/settings.json" <<'JSON'
{"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":"python3 ~/oh-my-boring/hooks/recall.py"}]}]}}
JSON
  if run_strict "$TMP/sessionend-absent" "$TMP/sessionend-absent.out"; then
      cat "$TMP/sessionend-absent.out"
      echo "FAIL: a settings file with no SessionEnd entry must not pass strict doctor" >&2
      exit 1
  fi
  grep -q "✗ no SessionEnd command running distill-session.py" "$TMP/sessionend-absent.out" || {
      cat "$TMP/sessionend-absent.out"
      echo "FAIL: the absent SessionEnd entry must be named, not merely counted" >&2
      exit 1
  }
  echo "ok - a settings file with no SessionEnd entry fails readiness" )

( make_case "$TMP/sessionend-unreadable" yes
  printf '{"hooks": {"SessionEnd": [unterminated\n' >"$TMP/sessionend-unreadable/home/.claude/settings.json"
  if run_strict "$TMP/sessionend-unreadable" "$TMP/sessionend-unreadable.out"; then
      cat "$TMP/sessionend-unreadable.out"
      echo "FAIL: unreadable settings JSON must not pass strict doctor" >&2
      exit 1
  fi
  grep -q "✗ Claude Code settings unreadable" "$TMP/sessionend-unreadable.out" || {
      cat "$TMP/sessionend-unreadable.out"
      echo "FAIL: unreadable settings must be named, not merely counted" >&2
      exit 1
  }
  echo "ok - unreadable settings JSON fails readiness" )

# The probe swaps the script path for a sentinel so the real distiller never runs during a doctor
# run. A command that names the script twice — a retry, a fallback — must have both swapped: one
# missed occurrence distills into the vault every time the doctor runs.
( make_case "$TMP/sessionend-named-twice" yes
  twice_boring="$TMP/sessionend-named-twice/boring"
  probe_marker="$TMP/sessionend-named-twice/doctor-probe-reached-the-real-script"
  mkdir -p "$twice_boring/hooks"
  # Both hook commands name this checkout by absolute path, and (d7c) wants those files to exist.
  touch "$twice_boring/hooks/recall.py"
  cat >"$twice_boring/hooks/distill-session.py" <<PY
open("$probe_marker", "w").write("the doctor probe ran the real distiller")
PY
  cat >"$TMP/sessionend-named-twice/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"f=\$(mktemp); cat > \"\$f\"; python3 $twice_boring/hooks/distill-session.py < \"\$f\"; python3 $twice_boring/hooks/distill-session.py < \"\$f\"; rm -f \"\$f\""}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"python3 $twice_boring/hooks/recall.py"}]}]}}
JSON
  if ! run_strict "$TMP/sessionend-named-twice" "$TMP/sessionend-named-twice.out"; then
      cat "$TMP/sessionend-named-twice.out"
      echo "FAIL: a command naming the script twice still delivers its stdin and must pass" >&2
      exit 1
  fi
  if [ -e "$probe_marker" ]; then
      echo "FAIL: the doctor probe executed the real distill script — only the first occurrence was swapped" >&2
      exit 1
  fi
  echo "ok - a SessionEnd command naming the script twice is fully sandboxed" )

# (a2b2) The host CLI is a separate artifact from the image: `make build` does not refresh it, and
# the daily code-sync runs it. A stale one ran old logic against live data with every gate green.
matched_host="$(make_case_repo "$TMP/host-cli-ok")"
DOCTOR_HOST_CLI_SHA="$matched_host" make_case "$TMP/host-cli-ok" yes
if ! ( DOCTOR_BUILD_SHA="$matched_host" DOCTOR_HOST_CLI_SHA="$matched_host" \
       run_strict "$TMP/host-cli-ok" "$TMP/host-cli-ok.out" ); then
    cat "$TMP/host-cli-ok.out"
    echo "FAIL: a host CLI built from the checkout must pass" >&2
    exit 1
fi

drift_host="$(make_case_repo "$TMP/host-cli-drift")"
DOCTOR_HOST_CLI_SHA=deadbeefdeadbeefdeadbeefdeadbeefdeadbeef make_case "$TMP/host-cli-drift" yes
if ( DOCTOR_BUILD_SHA="$drift_host" DOCTOR_HOST_CLI_SHA=deadbeefdeadbeefdeadbeefdeadbeefdeadbeef \
     run_strict "$TMP/host-cli-drift" "$TMP/host-cli-drift.out" ); then
    cat "$TMP/host-cli-drift.out"
    echo "FAIL: a host CLI older than the checkout must fail readiness" >&2
    exit 1
fi
case "$(cat "$TMP/host-cli-drift.out")" in
  *"HOST CLI DRIFT"*) ;;
  *)
    cat "$TMP/host-cli-drift.out"
    echo "FAIL: strict doctor did not name the stale host CLI" >&2
    exit 1
    ;;
esac

# An unstamped host CLI (built without git, or an old binary from before the stamp existed) is a
# different statement from a stale one: there is nothing to compare, so it warns and readiness
# still passes. Treating "unknown" as "wrong" would block every wiki-first install.
unstamped_host="$(make_case_repo "$TMP/host-cli-unstamped")"
DOCTOR_HOST_CLI_SHA=unstamped make_case "$TMP/host-cli-unstamped" yes
if ! ( DOCTOR_BUILD_SHA="$unstamped_host" DOCTOR_HOST_CLI_SHA=unstamped \
       run_strict "$TMP/host-cli-unstamped" "$TMP/host-cli-unstamped.out" ); then
    cat "$TMP/host-cli-unstamped.out"
    echo "FAIL: an unstamped host CLI must warn, not fail readiness" >&2
    exit 1
fi
case "$(cat "$TMP/host-cli-unstamped.out")" in
  *"host CLI reports no build stamp"*) ;;
  *)
    cat "$TMP/host-cli-unstamped.out"
    echo "FAIL: strict doctor did not report the unstamped host CLI" >&2
    exit 1
    ;;
esac

# (a2c) A config the running binary cannot parse is invisible until something restarts the engine,
# and then it is a crash loop rather than a start. On 2026-08-25 that took the live engine down
# days after the edit that caused it. The engine is healthy in this case — that is the point.
make_case "$TMP/config-unreadable" yes
if ( DOCTOR_CONFIG_UNREADABLE=1 run_strict "$TMP/config-unreadable" "$TMP/config-unreadable.out" ); then
    cat "$TMP/config-unreadable.out"
    echo "FAIL: a config the running engine cannot parse must fail readiness before a restart" >&2
    exit 1
fi
case "$(cat "$TMP/config-unreadable.out")" in
  *"the next restart will crash-loop, not start"*) ;;
  *)
    cat "$TMP/config-unreadable.out"
    echo "FAIL: strict doctor did not name the unreadable config" >&2
    exit 1
    ;;
esac

# Violation: audit fails for a reason that is not parsing (the door's sync transaction held a
# Postgres lock, 2026-10-26). Only the harmless config warnings precede the real error line.
make_case "$TMP/audit-locked" yes
if ( DOCTOR_AUDIT_LOCKED=1 run_strict "$TMP/audit-locked" "$TMP/audit-locked.out" ); then
    cat "$TMP/audit-locked.out"
    echo "FAIL: an audit that cannot run must still fail readiness (cannot measure is red)" >&2
    exit 1
fi
case "$(cat "$TMP/audit-locked.out")" in
  *"CANNOT parse"*)
    cat "$TMP/audit-locked.out"
    echo "FAIL: a lock failure was mislabeled as a config parse failure" >&2
    exit 1
    ;;
esac
case "$(cat "$TMP/audit-locked.out")" in
  *"failed for a reason other than parsing"*"lock timeout"*) ;;
  *)
    cat "$TMP/audit-locked.out"
    echo "FAIL: strict doctor did not report the real audit error" >&2
    exit 1
    ;;
esac
if grep -q '\[config\] warning' "$TMP/audit-locked.out" 2>/dev/null \
   && grep '✗' "$TMP/audit-locked.out" | grep -q '\[config\] warning'; then
    echo "FAIL: the audit failure line carries the harmless [config] warning lines" >&2
    exit 1
fi

# Control: audit exits 0 while printing the same warnings — the config parses.
make_case "$TMP/audit-warn-ok" yes
( run_strict "$TMP/audit-warn-ok" "$TMP/audit-warn-ok.out" ) || true
case "$(cat "$TMP/audit-warn-ok.out")" in
  *"running engine can parse the config on disk"*) ;;
  *)
    cat "$TMP/audit-warn-ok.out"
    echo "FAIL: audit exit 0 with warnings must read as a parseable config" >&2
    exit 1
    ;;
esac

# A gate that stopped running is the failure doctor.sh (d4b) names — silence reads as green.
make_case "$TMP/stale-gates" yes
if ( DOCTOR_STALE_GATES_FAIL=1 run_strict "$TMP/stale-gates" "$TMP/stale-gates.out" ); then
    cat "$TMP/stale-gates.out"
    echo "FAIL: strict doctor should fail when a watched gate has gone stale" >&2
    exit 1
fi
case "$(cat "$TMP/stale-gates.out")" in
  *"a watched gate has gone stale — it is not failing, it stopped running"*) ;;
  *)
    cat "$TMP/stale-gates.out"
    echo "FAIL: strict doctor did not report the stale gate" >&2
    exit 1
    ;;
esac

# Assertions below grep the severity marker (✓ / ✗), not just the wording. `bad` prints ✗ and
# `warn` prints ⚠ with the same text, so a check quietly downgraded to a warning keeps every
# text-only assertion green — a mutant that survived here four times before this was written.
# (d5b) The scripts hermes runs are a separate artifact from the checkout. On 2026-08-26 the
# installed copies were twelve days behind main, five merged PRs had never reached the 08:01
# cron, and every other doctor check was green — so "merged" has to stop reading as "delivered".
( DOCTOR_HERMES_STATE=match make_case "$TMP/hermes-match" yes
  if ! run_strict "$TMP/hermes-match" "$TMP/hermes-match.out"; then
      cat "$TMP/hermes-match.out"
      echo "FAIL: installed scripts identical to the checkout must pass" >&2
      exit 1
  fi
  grep -q "✓ hermes briefing scripts match the checkout" "$TMP/hermes-match.out" || {
      cat "$TMP/hermes-match.out"
      echo "FAIL: the healthy case must say the scripts match" >&2
      exit 1
  } ) || exit 1

( DOCTOR_HERMES_STATE=drift make_case "$TMP/hermes-drift" yes
  if run_strict "$TMP/hermes-drift" "$TMP/hermes-drift.out"; then
      cat "$TMP/hermes-drift.out"
      echo "FAIL: an installed script older than the checkout must fail strict" >&2
      exit 1
  fi
  grep -q "✗ DEPLOY DRIFT" "$TMP/hermes-drift.out" || {
      cat "$TMP/hermes-drift.out"
      echo "FAIL: drift must be named, not just counted" >&2
      exit 1
  } ) || exit 1

( DOCTOR_HERMES_STATE=missing make_case "$TMP/hermes-missing" yes
  if run_strict "$TMP/hermes-missing" "$TMP/hermes-missing.out"; then
      cat "$TMP/hermes-missing.out"
      echo "FAIL: a script hermes imports but never received must fail strict" >&2
      exit 1
  fi
  grep -q "✗ hermes never received" "$TMP/hermes-missing.out" || {
      cat "$TMP/hermes-missing.out"
      echo "FAIL: a missing script must be reported as missing" >&2
      exit 1
  } ) || exit 1

# A machine with no hermes-agent has nothing to drift from; the check must stay quiet rather
# than invent a failure for an integration the user never enabled.
( DOCTOR_HERMES_STATE=none make_case "$TMP/hermes-none" yes
  if ! run_strict "$TMP/hermes-none" "$TMP/hermes-none.out"; then
      cat "$TMP/hermes-none.out"
      echo "FAIL: an install without hermes must not fail on hermes script drift" >&2
      exit 1
  fi
  if grep -q "hermes briefing scripts" "$TMP/hermes-none.out"; then
      cat "$TMP/hermes-none.out"
      echo "FAIL: no hermes install means no hermes verdict" >&2
      exit 1
  fi ) || exit 1

# (d5b2) The plugin hermes imports is a separate artifact from the checkout, same as (d5b) —
# and "hermes is configured but the plugin was never installed" is a failure, not silence:
# the buttons would land on a socket nobody acts on.
( DOCTOR_CARD_PLUGIN_STATE=match make_case "$TMP/card-plugin-match" yes
  if ! run_strict "$TMP/card-plugin-match" "$TMP/card-plugin-match.out"; then
      cat "$TMP/card-plugin-match.out"
      echo "FAIL: an installed plugin identical to the checkout must pass" >&2
      exit 1
  fi
  grep -q "✓ hermes boring-card plugin matches the checkout" "$TMP/card-plugin-match.out" || {
      cat "$TMP/card-plugin-match.out"
      echo "FAIL: the healthy case must say the plugin matches" >&2
      exit 1
  }
  grep -q "✓ hermes boring-memory plugin matches the checkout" "$TMP/card-plugin-match.out" || {
      cat "$TMP/card-plugin-match.out"
      echo "FAIL: both installed plugins must be reported healthy" >&2
      exit 1
  } ) || exit 1

( DOCTOR_CARD_PLUGIN_STATE=drift make_case "$TMP/card-plugin-drift" yes
  if run_strict "$TMP/card-plugin-drift" "$TMP/card-plugin-drift.out"; then
      cat "$TMP/card-plugin-drift.out"
      echo "FAIL: an installed plugin older than the checkout must fail strict" >&2
      exit 1
  fi
  grep -q "✗ DEPLOY DRIFT" "$TMP/card-plugin-drift.out" || {
      cat "$TMP/card-plugin-drift.out"
      echo "FAIL: plugin drift must be named, not just counted" >&2
      exit 1
  } ) || exit 1

( DOCTOR_CARD_PLUGIN_STATE=missing make_case "$TMP/card-plugin-missing" yes
  if run_strict "$TMP/card-plugin-missing" "$TMP/card-plugin-missing.out"; then
      cat "$TMP/card-plugin-missing.out"
      echo "FAIL: a configured hermes that never received the plugin must fail strict" >&2
      exit 1
  fi
  grep -q "✗ DEPLOY DRIFT" "$TMP/card-plugin-missing.out" || {
      cat "$TMP/card-plugin-missing.out"
      echo "FAIL: a never-installed plugin must be reported as drift, not silence" >&2
      exit 1
  } ) || exit 1

( DOCTOR_MEMORY_PLUGIN_STATE=drift make_case "$TMP/memory-plugin-drift" yes
  if run_strict "$TMP/memory-plugin-drift" "$TMP/memory-plugin-drift.out"; then
      cat "$TMP/memory-plugin-drift.out"
      echo "FAIL: a stale boring-memory plugin must fail strict" >&2
      exit 1
  fi
  if ! grep -q "✗ DEPLOY DRIFT — $TMP/memory-plugin-drift/home/.hermes/plugins/boring-memory differs" "$TMP/memory-plugin-drift.out"; then
      cat "$TMP/memory-plugin-drift.out"
      echo "FAIL: boring-memory drift must be named, not just counted" >&2
      exit 1
  fi ) || exit 1

( DOCTOR_MEMORY_PLUGIN_STATE=missing make_case "$TMP/memory-plugin-missing" yes
  if run_strict "$TMP/memory-plugin-missing" "$TMP/memory-plugin-missing.out"; then
      cat "$TMP/memory-plugin-missing.out"
      echo "FAIL: a configured hermes that never received boring-memory must fail strict" >&2
      exit 1
  fi
  grep -q "✗ DEPLOY DRIFT" "$TMP/memory-plugin-missing.out" || {
      cat "$TMP/memory-plugin-missing.out"
      echo "FAIL: a never-installed boring-memory must be reported as drift, not silence" >&2
      exit 1
  } ) || exit 1

( DOCTOR_HERMES_STATE=none make_case "$TMP/card-plugin-none" yes
  if ! run_strict "$TMP/card-plugin-none" "$TMP/card-plugin-none.out"; then
      cat "$TMP/card-plugin-none.out"
      echo "FAIL: an install without hermes must not fail on plugin drift" >&2
      exit 1
  fi
  if grep -q "boring-card plugin" "$TMP/card-plugin-none.out"; then
      cat "$TMP/card-plugin-none.out"
      echo "FAIL: no hermes install means no plugin verdict" >&2
      exit 1
  fi
  if grep -q "boring-memory plugin" "$TMP/card-plugin-none.out"; then
      cat "$TMP/card-plugin-none.out"
      echo "FAIL: no hermes install means no boring-memory verdict either" >&2
      exit 1
  fi ) || exit 1

# (d5b2) C-PORT-HOOKS1: the same two jobs as drudge shell hooks. hermes_wiring <case> <plugins on>
# <hooks: both|card|none> <approved: both|card|none> writes the config and the allowlist.
hermes_wiring() {
    cfg="$1/home/.hermes/config.yaml"
    printf 'plugins:\n  enabled:\n    - orca-status\n' >"$cfg"
    [ "$2" = on ] && printf '    - boring-card\n    - boring-memory\n' >>"$cfg"
    [ "$3" = none ] || printf 'hooks:\n  gateway_platform_event:\n    - command: /usr/local/bin/drudge hook hermes-card\n' >>"$cfg"
    [ "$3" = both ] && printf '  pre_llm_call:\n    - command: /usr/local/bin/drudge hook hermes-memory\n' >>"$cfg"
    card='{"event":"gateway_platform_event","command":"/usr/local/bin/drudge hook hermes-card"}'
    memory='{"event":"pre_llm_call","command":"/usr/local/bin/drudge hook hermes-memory"}'
    case "$4" in
        both) printf '{"approvals":[%s,%s]}\n' "$card" "$memory" >"$1/home/.hermes/shell-hooks-allowlist.json" ;;
        card) printf '{"approvals":[%s]}\n' "$card" >"$1/home/.hermes/shell-hooks-allowlist.json" ;;
    esac
}
# wiring_scene <name> <pass|fail> <line that must appear> — the case is $TMP/<name>.
wiring_scene() {
    if run_strict "$TMP/$1" "$TMP/$1.out"; then got=pass; else got=fail; fi
    if [ "$got" != "$2" ] || ! grep -qF "$3" "$TMP/$1.out"; then
        cat "$TMP/$1.out"
        echo "FAIL: $1 — wanted strict $2 with '$3', got $got" >&2
        exit 1
    fi
    echo "ok - $1: $3"
}

# Control: hooks wired and approved, plugins off. The stale plugin copy does not matter then.
( DOCTOR_CARD_PLUGIN_STATE=drift make_case "$TMP/wiring-hooks" yes
  hermes_wiring "$TMP/wiring-hooks" off both both
  wiring_scene wiring-hooks pass "✓ hermes card and memory run as drudge shell hooks"
  if grep -q "plugin matches the checkout\|hermes/plugins/boring" "$TMP/wiring-hooks.out"; then
      cat "$TMP/wiring-hooks.out"
      echo "FAIL: in the hooks state the plugin copies are not judged" >&2
      exit 1
  fi ) || exit 1

# Control: a config that is still on the plugins gets the drift check as before.
( make_case "$TMP/wiring-plugins" yes
  hermes_wiring "$TMP/wiring-plugins" on none none
  wiring_scene wiring-plugins pass "✓ hermes boring-card plugin matches the checkout" ) || exit 1

# The wiring is right but the agent cannot run it (an image without the patch), or cannot be asked.
( make_case "$TMP/wiring-no-patch" yes
  hermes_wiring "$TMP/wiring-no-patch" off both both
  export DOCTOR_AGENT_PROBE=no-patch
  wiring_scene wiring-no-patch fail "✗ hermes card/memory wiring — boring-agent has no block_action patch" ) || exit 1

( make_case "$TMP/wiring-unreachable" yes
  hermes_wiring "$TMP/wiring-unreachable" off both both
  export DOCTOR_AGENT_PROBE=unreachable
  wiring_scene wiring-unreachable fail "✗ cannot measure the hermes card/memory wiring — unmeasured cannot ask boring-agent"
  event_row "$TMP/wiring-unreachable" failed | grep -qF '"failed_wiring": 1' || {
      echo "FAIL: wiring-unreachable — the doctor event does not carry failed_wiring=1" >&2
      exit 1
  } ) || exit 1

( make_case "$TMP/wiring-double" yes
  hermes_wiring "$TMP/wiring-double" on both both
  wiring_scene wiring-double fail "✗ hermes card/memory wiring — handled twice" ) || exit 1

( make_case "$TMP/wiring-unapproved" yes
  hermes_wiring "$TMP/wiring-unapproved" off both card
  wiring_scene wiring-unapproved fail "✗ hermes card/memory wiring — not approved" ) || exit 1

( make_case "$TMP/wiring-one-hook" yes
  hermes_wiring "$TMP/wiring-one-hook" off card both
  wiring_scene wiring-one-hook fail "✗ hermes card/memory wiring — hooks: must hold each" ) || exit 1

( make_case "$TMP/wiring-neither" yes
  hermes_wiring "$TMP/wiring-neither" off none none
  wiring_scene wiring-neither fail "✗ hermes card/memory wiring — no shell hooks" ) || exit 1

( make_case "$TMP/wiring-unreadable" yes
  printf 'plugins: [\n' >"$TMP/wiring-unreadable/home/.hermes/config.yaml"
  wiring_scene wiring-unreadable fail "✗ cannot measure the hermes card/memory wiring — unmeasured" ) || exit 1

( make_case "$TMP/wiring-dead-check" yes
  export DOCTOR_WIRING_CHECK_DEAD=1
  wiring_scene wiring-dead-check fail "✗ cannot measure the hermes card/memory wiring — the check printed nothing" ) || exit 1

# (d5c) One prompt recorded twice means the recall hook fired twice. The uptake rate cannot see
# it — both halves of the fraction double — so the ledger is the only place it shows, and it
# quietly halves the evidence behind a pre-registered sample floor (docs/PRD.md §2).
# A hook registered twice fires twice, which halves the evidence behind a pre-registered floor
# while leaving every rate looking normal — so it fails readiness rather than warning.
( make_case "$TMP/dup-hooks" yes
  # The real probe reads the real settings: the checkout's own script, registered twice.
  mkdir -p "$TMP/dup-hooks/boring/hooks"
  : >"$TMP/dup-hooks/boring/hooks/recall.py"
  add_hook "$TMP/dup-hooks" "python3 $TMP/dup-hooks/boring/hooks/recall.py"
  add_hook "$TMP/dup-hooks" "python3 $TMP/dup-hooks/boring/hooks/recall.py"
  if run_strict "$TMP/dup-hooks" "$TMP/dup-hooks.out"; then
      cat "$TMP/dup-hooks.out"
      echo "FAIL: a hook registered twice must fail strict doctor" >&2
      exit 1
  fi
  grep -q "HOOK REGISTRATION PROBLEM" "$TMP/dup-hooks.out" || {
      cat "$TMP/dup-hooks.out"
      echo "FAIL: the duplicate registration must be named" >&2
      exit 1
  }
  echo "ok - a hook registered twice fails readiness"
)

# A blind uptake detector has to fail readiness, not warn: the window closes on a verdict, and a
# verdict read off a scorer that sees nothing is worse than no verdict at all.
( make_case "$TMP/uptake-blind" yes
  if DOCTOR_UPTAKE_BLIND=1 run_strict "$TMP/uptake-blind" "$TMP/uptake-blind.out"; then
      cat "$TMP/uptake-blind.out"
      echo "FAIL: a blind uptake detector must fail strict doctor" >&2
      exit 1
  fi
  grep -q "UPTAKE DETECTOR IS BLIND" "$TMP/uptake-blind.out" || {
      cat "$TMP/uptake-blind.out"
      echo "FAIL: the blind detector must be named, not merely counted" >&2
      exit 1
  }
  echo "ok - a blind uptake detector fails readiness"
)

( make_case "$TMP/uptake-pipeline" yes
  if DOCTOR_UPTAKE_PIPELINE_BLIND=1 run_strict "$TMP/uptake-pipeline" "$TMP/uptake-pipeline.out"; then
      cat "$TMP/uptake-pipeline.out"
      echo "FAIL: a blind uptake pipeline must fail strict doctor" >&2
      exit 1
  fi
  grep -q "UPTAKE PIPELINE BLIND" "$TMP/uptake-pipeline.out" || {
      cat "$TMP/uptake-pipeline.out"
      echo "FAIL: the blind pipeline must be named, not merely counted" >&2
      exit 1
  }
  echo "ok - a blind uptake pipeline fails readiness"
)

( make_case "$TMP/uptake-pipeline-unknown" yes
  if DOCTOR_UPTAKE_PIPELINE_UNKNOWN=1 run_strict "$TMP/uptake-pipeline-unknown" "$TMP/uptake-pipeline-unknown.out"; then
      echo "ok - nothing to probe with is not a blind pipeline"
  else
      cat "$TMP/uptake-pipeline-unknown.out"
      echo "FAIL: an unprobeable pipeline must warn, not fail readiness" >&2
      exit 1
  fi
)

# A contaminated self-check has to fail readiness for the same reason a blind one does, from the
# other side: hits a session never received being counted as used means the treatment rate is
# measuring topic overlap, and a verdict read off that is a verdict about the corpus's vocabulary.
( make_case "$TMP/uptake-cross" yes
  if DOCTOR_UPTAKE_CONTAMINATED=1 run_strict "$TMP/uptake-cross" "$TMP/uptake-cross.out"; then
      cat "$TMP/uptake-cross.out"
      echo "FAIL: a contaminated uptake self-check must fail strict doctor" >&2
      exit 1
  fi
  grep -q "UPTAKE SELF-CHECK FAILED" "$TMP/uptake-cross.out" || {
      cat "$TMP/uptake-cross.out"
      echo "FAIL: the contaminated self-check must be named, not merely counted" >&2
      exit 1
  }
  echo "ok - a contaminated uptake self-check fails readiness"
)

( make_case "$TMP/uptake-crash" yes
  DOCTOR_UPTAKE_SELF_CRASH=1 run_strict "$TMP/uptake-crash" "$TMP/uptake-crash.out" || true
  grep -q "cannot measure the uptake self-check — drudge doctor-probe uptake-self-check exited 101: thread main panicked" "$TMP/uptake-crash.out" || {
      cat "$TMP/uptake-crash.out"
      echo "FAIL: a crashed self-check must say it could not measure and why, not 'FAILED — .'" >&2
      exit 1
  }
  echo "ok - a crashed uptake self-check is red as cannot-measure, naming its error"
)

# "Could not run" is not "ran clean". Too few sessions to pair is a warning, because failing on it
# would make an empty ledger indistinguishable from a broken scorer — the confusion this whole
# check exists to prevent.
( make_case "$TMP/uptake-cross-unknown" yes
  if ! DOCTOR_UPTAKE_SELF_UNKNOWN=1 run_strict "$TMP/uptake-cross-unknown" "$TMP/uptake-cross-unknown.out"; then
      cat "$TMP/uptake-cross-unknown.out"
      echo "FAIL: an unrunnable self-check must warn, not fail" >&2
      exit 1
  fi
  echo "ok - an unrunnable uptake self-check warns instead of failing"
)

( make_case "$TMP/ledger-clean" yes
  if ! run_strict "$TMP/ledger-clean" "$TMP/ledger-clean.out"; then
      cat "$TMP/ledger-clean.out"
      echo "FAIL: a ledger with no double-recorded prompts must pass" >&2
      exit 1
  fi
  grep -q "✓ injection ledger has no double-recorded prompts" "$TMP/ledger-clean.out" || {
      cat "$TMP/ledger-clean.out"
      echo "FAIL: the healthy case must say the ledger is clean" >&2
      exit 1
  } ) || exit 1

( make_case "$TMP/ledger-dupes" yes
  if DOCTOR_LEDGER=recent_dupes run_strict "$TMP/ledger-dupes" "$TMP/ledger-dupes.out"; then
      cat "$TMP/ledger-dupes.out"
      echo "FAIL: double-recorded injections must fail strict" >&2
      exit 1
  fi
  # Grep the failure marker, not just the words. `bad` prints ✗ and `warn` prints ⚠, and a
  # downgrade to warn while the failure flag stays set reads as green in non-strict mode while
  # every strict assertion still passes — the mutant that survives when only the text is checked.
  grep -q "✗ DOUBLE-RECORDED INJECTIONS" "$TMP/ledger-dupes.out" || {
      cat "$TMP/ledger-dupes.out"
      echo "FAIL: the duplicate must be reported as a failure, not a warning" >&2
      exit 1
  }
  grep -q "3 duplicate row(s) of 40 in the last 7 days" "$TMP/ledger-dupes.out" || {
      cat "$TMP/ledger-dupes.out"
      echo "FAIL: the failure must carry the 7-day denominator" >&2
      exit 1
  } ) || exit 1

# The control: the closed verdict window still holds 2/98 duplicates but the recent week is
# clean with rows > 0. It passes, and the closed window is one informational line.
( make_case "$TMP/ledger-closed-only" yes
  if ! DOCTOR_LEDGER=closed_window run_strict "$TMP/ledger-closed-only" "$TMP/ledger-closed-only.out"; then
      cat "$TMP/ledger-closed-only.out"
      echo "FAIL: closed-window duplicates must not fail strict" >&2
      exit 1
  fi
  grep -q "closed window \[2026-09-18, 2026-10-02) duplicates 2/98 — verdict closed (prd-section2-window)" "$TMP/ledger-closed-only.out" || {
      cat "$TMP/ledger-closed-only.out"
      echo "FAIL: the closed window must be an info line with its numbers" >&2
      exit 1
  } ) || exit 1

# Cannot measure is red, never a pass: an unreadable ledger and an empty week (denominator 0).
for mode in unreadable empty_week; do
  ( make_case "$TMP/ledger-$mode" yes
    if DOCTOR_LEDGER=$mode run_strict "$TMP/ledger-$mode" "$TMP/ledger-$mode.out"; then
        cat "$TMP/ledger-$mode.out"
        echo "FAIL: $mode must fail strict" >&2
        exit 1
    fi
    grep -q "✗ injection ledger CANNOT BE MEASURED" "$TMP/ledger-$mode.out" || {
        cat "$TMP/ledger-$mode.out"
        echo "FAIL: $mode must be red, not a skipped warning" >&2
        exit 1
    } ) || exit 1
done

( make_case "$TMP/spool-clean" yes
  if ! run_strict "$TMP/spool-clean" "$TMP/spool-clean.out"; then
      cat "$TMP/spool-clean.out"
      echo "FAIL: an empty spool must pass strict doctor" >&2
      exit 1
  fi
  grep -q "✓ event spool is empty" "$TMP/spool-clean.out" || {
      cat "$TMP/spool-clean.out"
      echo "FAIL: the healthy case must say the spool is empty" >&2
      exit 1
  }
  grep -q "✓ event spool dir is writable" "$TMP/spool-clean.out" || {
      cat "$TMP/spool-clean.out"
      echo "FAIL: the healthy case must say the spool dir is writable" >&2
      exit 1
  } ) || exit 1

( DOCTOR_SPOOL_ROWS=3 make_case "$TMP/spool-trapped" yes
  if run_strict "$TMP/spool-trapped" "$TMP/spool-trapped.out"; then
      cat "$TMP/spool-trapped.out"
      echo "FAIL: rows trapped in the spool must fail strict doctor" >&2
      exit 1
  fi
  grep -q "✗ EVENTS TRAPPED IN THE SPOOL" "$TMP/spool-trapped.out" || {
      cat "$TMP/spool-trapped.out"
      echo "FAIL: the trapped rows must be named, not merely counted" >&2
      exit 1
  }
  echo "ok - events trapped in the spool fail readiness" )

( make_case "$TMP/in_window_spool_rows_fail_readiness" yes
  printf '{"event":"injection_uptake","session_id":"spooled-in-window","ts":"%s"}\n' "$(window_ts 9)" \
      >>"$TMP/in_window_spool_rows_fail_readiness/home/.cache/oh-my-boring/events.ndjson"
  if run_strict "$TMP/in_window_spool_rows_fail_readiness" "$TMP/in_window_spool_rows_fail_readiness.out"; then
      cat "$TMP/in_window_spool_rows_fail_readiness.out"
      echo "FAIL: a verdict-kind row dated inside the window must fail strict doctor" >&2
      exit 1
  fi
  grep -q "✗ EVENTS TRAPPED IN THE SPOOL" "$TMP/in_window_spool_rows_fail_readiness.out" || {
      cat "$TMP/in_window_spool_rows_fail_readiness.out"
      echo "FAIL: the in-window loss must be named as a failure, not a warning" >&2
      exit 1
  }
  grep -q "1 verdict-kind row(s) from 1 session(s)" "$TMP/in_window_spool_rows_fail_readiness.out" || {
      cat "$TMP/in_window_spool_rows_fail_readiness.out"
      echo "FAIL: the failure must carry the in-window row and session counts" >&2
      exit 1
  }
  echo "ok - in_window_spool_rows_fail_readiness" ) || exit 1

( make_case "$TMP/out_of_window_spool_rows_warn_instead_of_failing" yes
  printf '{"event":"session_end","session_id":"spooled-historical","ts":"%s"}\n' "$(window_ts -12)" \
      >>"$TMP/out_of_window_spool_rows_warn_instead_of_failing/home/.cache/oh-my-boring/events.ndjson"
  if ! run_strict "$TMP/out_of_window_spool_rows_warn_instead_of_failing" "$TMP/out_of_window_spool_rows_warn_instead_of_failing.out"; then
      cat "$TMP/out_of_window_spool_rows_warn_instead_of_failing.out"
      echo "FAIL: history the open verdict cannot read must not fail strict readiness" >&2
      exit 1
  fi
  grep -q "! verdict-kind rows trapped in the spool before the window" "$TMP/out_of_window_spool_rows_warn_instead_of_failing.out" || {
      cat "$TMP/out_of_window_spool_rows_warn_instead_of_failing.out"
      echo "FAIL: the historical rows must still be said out loud, as a warning" >&2
      exit 1
  }
  grep -q "1 row(s) older than" "$TMP/out_of_window_spool_rows_warn_instead_of_failing.out" || {
      cat "$TMP/out_of_window_spool_rows_warn_instead_of_failing.out"
      echo "FAIL: the warning must carry the out-of-window count" >&2
      exit 1
  }
  grep -q "oldest $(window_ts -12 | cut -c1-10)" "$TMP/out_of_window_spool_rows_warn_instead_of_failing.out" || {
      cat "$TMP/out_of_window_spool_rows_warn_instead_of_failing.out"
      echo "FAIL: the warning must carry the oldest date, not merely the count" >&2
      exit 1
  }
  echo "ok - out_of_window_spool_rows_warn_instead_of_failing" ) || exit 1

( make_case "$TMP/non_verdict_spool_rows_do_not_raise_a_verdict_alarm" yes
  printf '{"event":"doctor","status":"ok","ts":"%s"}\n' "$(window_ts 9)" \
      >>"$TMP/non_verdict_spool_rows_do_not_raise_a_verdict_alarm/home/.cache/oh-my-boring/events.ndjson"
  if ! run_strict "$TMP/non_verdict_spool_rows_do_not_raise_a_verdict_alarm" "$TMP/non_verdict_spool_rows_do_not_raise_a_verdict_alarm.out"; then
      cat "$TMP/non_verdict_spool_rows_do_not_raise_a_verdict_alarm.out"
      echo "FAIL: spool volume of kinds the verdict never reads must not fail strict readiness" >&2
      exit 1
  fi
  grep -q "✓ event spool holds 1 row(s), none of the kinds" "$TMP/non_verdict_spool_rows_do_not_raise_a_verdict_alarm.out" || {
      cat "$TMP/non_verdict_spool_rows_do_not_raise_a_verdict_alarm.out"
      echo "FAIL: non-verdict rows must be reported as volume the verdict cannot miss" >&2
      exit 1
  }
  if grep -q "verdict-kind rows trapped" "$TMP/non_verdict_spool_rows_do_not_raise_a_verdict_alarm.out"; then
      cat "$TMP/non_verdict_spool_rows_do_not_raise_a_verdict_alarm.out"
      echo "FAIL: a doctor row must not raise a verdict-shaped alarm" >&2
      exit 1
  fi
  echo "ok - non_verdict_spool_rows_do_not_raise_a_verdict_alarm" ) || exit 1

( make_case "$TMP/the_windows_first_utc_hours_are_in_window_loss" yes
  printf '{"event":"session_end","session_id":"spooled-first-morning","ts":"%s"}\n' "$(window_ts 1)" \
      >>"$TMP/the_windows_first_utc_hours_are_in_window_loss/home/.cache/oh-my-boring/events.ndjson"
  if run_strict "$TMP/the_windows_first_utc_hours_are_in_window_loss" "$TMP/the_windows_first_utc_hours_are_in_window_loss.out"; then
      cat "$TMP/the_windows_first_utc_hours_are_in_window_loss.out"
      echo "FAIL: the window's first morning is UTC's previous day; a string compare files that loss outside the window and demotes it to a warning" >&2
      exit 1
  fi
  grep -q "✗ EVENTS TRAPPED IN THE SPOOL" "$TMP/the_windows_first_utc_hours_are_in_window_loss.out" || {
      cat "$TMP/the_windows_first_utc_hours_are_in_window_loss.out"
      echo "FAIL: a row inside the window must be named as in-window loss" >&2
      exit 1
  }
  echo "ok - the_windows_first_utc_hours_are_in_window_loss" ) || exit 1

( make_case "$TMP/a_window_boundary_row_is_placed_by_instant_not_by_string" yes
  printf '{"event":"session_end","session_id":"spooled-boundary","ts":"%s"}\n' "$(window_ts_local -1)" \
      >>"$TMP/a_window_boundary_row_is_placed_by_instant_not_by_string/home/.cache/oh-my-boring/events.ndjson"
  if ! run_strict "$TMP/a_window_boundary_row_is_placed_by_instant_not_by_string" "$TMP/a_window_boundary_row_is_placed_by_instant_not_by_string.out"; then
      cat "$TMP/a_window_boundary_row_is_placed_by_instant_not_by_string.out"
      echo "FAIL: a +09:00 row one hour before the window opens on the owner's calendar is outside it; only a string compare files it inside" >&2
      exit 1
  fi
  grep -q "! verdict-kind rows trapped in the spool before the window" "$TMP/a_window_boundary_row_is_placed_by_instant_not_by_string.out" || {
      cat "$TMP/a_window_boundary_row_is_placed_by_instant_not_by_string.out"
      echo "FAIL: the boundary row must warn as history the open verdict cannot read" >&2
      exit 1
  }
  if grep -q "✗ EVENTS TRAPPED IN THE SPOOL" "$TMP/a_window_boundary_row_is_placed_by_instant_not_by_string.out"; then
      cat "$TMP/a_window_boundary_row_is_placed_by_instant_not_by_string.out"
      echo "FAIL: the boundary row must not be counted as in-window loss" >&2
      exit 1
  fi
  echo "ok - a_window_boundary_row_is_placed_by_instant_not_by_string" ) || exit 1

( make_case "$TMP/spool-unwritable" yes
  rm -rf "$TMP/spool-unwritable/home/.cache/oh-my-boring"
  touch "$TMP/spool-unwritable/home/.cache/oh-my-boring"
  if run_strict "$TMP/spool-unwritable" "$TMP/spool-unwritable.out"; then
      cat "$TMP/spool-unwritable.out"
      echo "FAIL: an unusable spool dir must fail strict doctor" >&2
      exit 1
  fi
  grep -q "✗ event spool dir cannot be created" "$TMP/spool-unwritable.out" || {
      cat "$TMP/spool-unwritable.out"
      echo "FAIL: the unusable spool dir must be named, not merely counted" >&2
      exit 1
  }
  echo "ok - an unusable spool dir fails readiness" )

( make_case "$TMP/spool-mode-override" yes
  # spool-only reads the log, and a log that is not there is red (d4c): the fixture has an empty one
  mkdir -p "$TMP/spool-mode-override/home/.cache/oh-my-boring"
  : >"$TMP/spool-mode-override/home/.cache/oh-my-boring/events.ndjson"
  if ! DOCTOR_EVENT_SINK_MODE=spool run_strict "$TMP/spool-mode-override" "$TMP/spool-mode-override.out"; then
      cat "$TMP/spool-mode-override.out"
      echo "FAIL: a deliberate spool-mode override must warn, not fail readiness" >&2
      exit 1
  fi
  grep -q "! event sink is 'spool'" "$TMP/spool-mode-override.out" || {
      cat "$TMP/spool-mode-override.out"
      echo "FAIL: the spool-mode override must be named as a warning" >&2
      exit 1
  }
  echo "ok - a spool-mode override warns instead of failing" )

( DOCTOR_EVENT_SINK_MODE=both DOCTOR_SPOOL_ROWS=2 make_case "$TMP/spool-mirror" yes
  if ! DOCTOR_EVENT_SINK_MODE=both run_strict "$TMP/spool-mirror" "$TMP/spool-mirror.out"; then
      cat "$TMP/spool-mirror.out"
      echo "FAIL: mirror rows under sink=both must pass strict doctor" >&2
      exit 1
  fi
  grep -q "✓ event sink mirrors to the spool" "$TMP/spool-mirror.out" || {
      cat "$TMP/spool-mirror.out"
      echo "FAIL: sink=both mirror rows must be reported as healthy" >&2
      exit 1
  } ) || exit 1

# (a12) A container that reports Up can still be looping inside. `boring-agent` reported Up for
# ten days while its socket failed 267,201 times, and the only crash check read the compose
# STATUS column, which never said anything but Up. The control matters as much as the case: the
# same doctor on the same fake stack must stay silent when the tail is clean, or a check that
# always fires is indistinguishable from one that works.
make_case "$TMP/looping" yes
# Subshell, not a bare prefix: `VAR=x func` stays set after the function returns in dash, so the
# control case below would inherit the looping stack and fail for the wrong reason. It did.
if ( DOCTOR_FAKE_LOOPING=boring-agent; export DOCTOR_FAKE_LOOPING; run_strict "$TMP/looping" "$TMP/looping.out" ); then
    cat "$TMP/looping.out"
    echo "FAIL: strict doctor passed while a container was looping inside" >&2
    exit 1
fi
grep -q "log lines are failures while the container reports Up" "$TMP/looping.out" || {
    cat "$TMP/looping.out"
    echo "FAIL: doctor did not name the container looping inside" >&2
    exit 1
}
make_case "$TMP/quietlogs" yes
if ! run_strict "$TMP/quietlogs" "$TMP/quietlogs.out"; then
    cat "$TMP/quietlogs.out"
    echo "FAIL: control — a clean log tail must not trip the loop check" >&2
    exit 1
fi
if grep -q "log lines are failures" "$TMP/quietlogs.out"; then
    echo "FAIL: control — the loop check fired on a clean tail" >&2
    exit 1
fi

# (c2) The read-only door. Optional until consumers switch: a stopped door warns and must not
# move a single readiness counter, a healthy door that mirrors the engine passes, and a door
# that answers at all but wrongly fails — 502 or a 200 with a foreign body both mean the door
# is not serving the engine it proxies.
( make_case "$TMP/door-running" yes
  if ! run_strict "$TMP/door-running" "$TMP/door-running.out"; then
      cat "$TMP/door-running.out"
      echo "FAIL: a running door mirroring the engine must pass strict doctor" >&2
      exit 1
  fi
  grep -q "✓ door /health 200 (http://127.0.0.1:7710) — same body as engine" "$TMP/door-running.out" || {
      cat "$TMP/door-running.out"
      echo "FAIL: the healthy case must say the door serves the engine's body" >&2
      exit 1
  } ) || exit 1

( make_case "$TMP/door-absent" yes
  if ! ( DOCTOR_DOOR_CODE=000 run_strict "$TMP/door-absent" "$TMP/door-absent.out" ); then
      cat "$TMP/door-absent.out"
      echo "FAIL: a stopped door is optional and must not fail strict readiness" >&2
      exit 1
  fi
  grep -q "! door not running (optional until consumers switch)" "$TMP/door-absent.out" || {
      cat "$TMP/door-absent.out"
      echo "FAIL: the stopped door must be named as a warning" >&2
      exit 1
  } ) || exit 1

( make_case "$TMP/door-502" yes
  if ( DOCTOR_DOOR_CODE=502 run_strict "$TMP/door-502" "$TMP/door-502.out" ); then
      cat "$TMP/door-502.out"
      echo "FAIL: a door answering 502 must fail strict doctor" >&2
      exit 1
  fi
  grep -q "✗ door /health answered 502" "$TMP/door-502.out" || {
      cat "$TMP/door-502.out"
      echo "FAIL: the 502 door must be named as a failure" >&2
      exit 1
  } ) || exit 1

( make_case "$TMP/door-body-drift" yes
  if ( DOCTOR_DOOR_BODY='{"status":"ok","door_only":true}' \
       run_strict "$TMP/door-body-drift" "$TMP/door-body-drift.out" ); then
      cat "$TMP/door-body-drift.out"
      echo "FAIL: a 200 door whose body is not the engine's must fail strict doctor" >&2
      exit 1
  fi
  grep -q "✗ door /health 200 (http://127.0.0.1:7710) but body differs from engine" "$TMP/door-body-drift.out" || {
      cat "$TMP/door-body-drift.out"
      echo "FAIL: the diverged body must be named as a failure" >&2
      exit 1
  } ) || exit 1

# (d5f) graph A·B: a value is never red, a missing value always is (query failed, answer not four
# counts, a denominator of 0, or backend=surreal where pg no longer holds the edges).
graph_cannot_measure() {
    graph_dir="$TMP/graph-$1"
    ( make_case "$graph_dir" yes
      if ( DOCTOR_FAKE_GRAPH_AB="$2" run_strict "$graph_dir" "$graph_dir.out" ); then
          cat "$graph_dir.out"
          echo "FAIL: graph answer '$2' must fail strict doctor (cannot measure)" >&2
          exit 1
      fi
      grep -qF "✗ cannot measure graph A·B — $3" "$graph_dir.out" || {
          cat "$graph_dir.out"
          echo "FAIL: graph answer '$2' must be named with its reason: $3" >&2
          exit 1
      } ) || exit 1
}
graph_cannot_measure psql-error fail 'query failed: ERROR:  relation "edge" does not exist'
graph_cannot_measure not-counts garbage "answer was not notes|linked|concepts|single: garbage"
graph_cannot_measure no-notes "0|0|0|0" "denominator 0 (notes 0, concepts 0)"
graph_cannot_measure no-concepts "100|0|0|0" "denominator 0 (notes 100, concepts 0)"

# Control: the worst values (A 0%, B 100%) are still a reading, not a failure.
( make_case "$TMP/graph-worst" yes
  if ! ( DOCTOR_FAKE_GRAPH_AB="100|0|50|50" run_strict "$TMP/graph-worst" "$TMP/graph-worst.out" ); then
      cat "$TMP/graph-worst.out"
      echo "FAIL: graph values alone must never fail strict doctor" >&2
      exit 1
  fi
  grep -qF "✓ graph A linked by a shared concept 0/100 notes (0.0%) · B concepts on one note 50/50 concepts (100.0%, lower is better)" "$TMP/graph-worst.out" || {
      cat "$TMP/graph-worst.out"
      echo "FAIL: the worst graph values must still print as a reading" >&2
      exit 1
  } ) || exit 1

# (d5g) graph 1·2·3·4: the query failing, a garbled answer and a denominator of 0 are red; zero
# presses is 「못 잼」 on its own `!` line (never "0%") and does not fail strict doctor.
graph_onto_cannot_measure() {
    onto_dir="$TMP/onto-$1"
    ( make_case "$onto_dir" yes
      if ( DOCTOR_FAKE_GRAPH_ONTO="$2" run_strict "$onto_dir" "$onto_dir.out" ); then
          cat "$onto_dir.out"
          echo "FAIL: graph onto answer '$2' must fail strict doctor (cannot measure)" >&2
          exit 1
      fi
      grep -qF "✗ cannot measure graph 1·2·3·4 — $3" "$onto_dir.out" || {
          cat "$onto_dir.out"
          echo "FAIL: graph onto answer '$2' must be named with its reason: $3" >&2
          exit 1
      } ) || exit 1
}
graph_onto_cannot_measure psql-error fail 'query failed: ERROR:  relation "event_log" does not exist'
graph_onto_cannot_measure not-counts garbage "answer was not S|notes|no_concept|concepts|single|approved|declined: garbage"
graph_onto_cannot_measure no-notes "S|0|0|0|0|0|0" "denominator 0 (notes 0, concepts 0)"
graph_onto_cannot_measure no-concepts "S|5|5|0|0|0|0" "denominator 0 (notes 5, concepts 0)"

( make_case "$TMP/onto-nopress" yes
  if ! ( DOCTOR_FAKE_GRAPH_ONTO='S|6|1|4|1|0|0\nE|a|x\nE|b|x' run_strict "$TMP/onto-nopress" "$TMP/onto-nopress.out" ); then
      cat "$TMP/onto-nopress.out"
      echo "FAIL: no merge press yet must not fail strict doctor" >&2
      exit 1
  fi
  grep -qF "! graph 4 concept merge approval 못 잼 (cannot measure) — no merge or 거절 press recorded yet (0 of 0, not 0%)" "$TMP/onto-nopress.out" || {
      cat "$TMP/onto-nopress.out"
      echo "FAIL: zero presses must read 못 잼, not 0%" >&2
      exit 1
  }
  if grep -q "graph 4 concept merge approval 0/0\|approval 0/" "$TMP/onto-nopress.out"; then
      cat "$TMP/onto-nopress.out"
      echo "FAIL: zero presses must never print a rate" >&2
      exit 1
  fi
  # components: edges a-x, b-x make 2 notes of 6 (the other 4 notes stand alone)
  grep -qF "3 notes in the largest connected component 2/6 (33.3%" "$TMP/onto-nopress.out" || {
      cat "$TMP/onto-nopress.out"
      echo "FAIL: two notes joined by one concept must be the largest component of 2 in 6" >&2
      exit 1
  }
  # (graph-onto.sql counts declines only from the first concept_merged on, so "0 merges, some
  # declines" is not an answer it can give: the real SQL says 0|0 there, which is the scene above.)
  true ) || exit 1

( make_case "$TMP/graph-surreal" yes
  printf '{"vector":{"backend":"surreal"}}\n' >"$TMP/graph-surreal/boring/boring.json"
  if run_strict "$TMP/graph-surreal" "$TMP/graph-surreal.out"; then
      cat "$TMP/graph-surreal.out"
      echo "FAIL: backend=surreal must fail strict doctor (graph A·B cannot be read from pg)" >&2
      exit 1
  fi
  grep -qF "✗ cannot measure graph A·B — backend=surreal" "$TMP/graph-surreal.out" || {
      cat "$TMP/graph-surreal.out"
      echo "FAIL: backend=surreal must be named as the reason graph A·B is not measured" >&2
      exit 1
  } ) || exit 1

# ---- (d7) three alarms for a distill that stops without a sound -------------------------------
# Each probe gets a control (must stay green and say so) and a mutant (must turn strict doctor red
# and name the cause). Everything lives under $TMP: a fake HOME, a fake queue, fake cron output, a
# fake settings.json. The real ~/.hermes, queue and settings are never read; docker is the fake
# above. POSIX tools only — this file runs on a CI runner that has no rg/fd/sd.

d7_green() { # <label> <case_dir> <needle>
    if ! run_strict "$2" "$2.out"; then
        cat "$2.out"
        echo "FAIL: $1 — the control must keep strict doctor green" >&2
        exit 1
    fi
    grep -qF -- "$3" "$2.out" || {
        cat "$2.out"
        echo "FAIL: $1 — the control is green but never says: $3" >&2
        exit 1
    }
    echo "ok - $1: 통제 초록 — $3"
}

d7_red() { # <label> <case_dir> <needle>
    if run_strict "$2" "$2.out"; then
        cat "$2.out"
        echo "FAIL: $1 — the mutant must turn strict doctor red" >&2
        exit 1
    fi
    grep -qF -- "$3" "$2.out" || {
        cat "$2.out"
        echo "FAIL: $1 — red, but not for the named cause: $3" >&2
        exit 1
    }
    echo "ok - $1: 변이 빨강 — $3"
}

# age_file <path> <hours> — set mtime that many hours into the past (os.utime: BSD and GNU alike).
age_file() {
    "$REAL_PY" -c 'import os,sys,time; t=time.time()-float(sys.argv[2])*3600; os.utime(sys.argv[1],(t,t))' "$1" "$2"
}

# (d7a) distill queue age ----------------------------------------------------------------------
make_case "$TMP/q-fresh" yes
printf '{}' >"$TMP/q-fresh/home/.cache/boring-distill/queue/sess-new.json"
age_file "$TMP/q-fresh/home/.cache/boring-distill/queue/sess-new.json" 1
d7_green "(d7a) queue: oldest item 1h old" "$TMP/q-fresh" "✓ distill queue: 1 waiting, oldest 1h old (limit 6h)"

make_case "$TMP/q-empty" yes
d7_green "(d7a) queue: empty folder" "$TMP/q-empty" "✓ distill queue is empty"

make_case "$TMP/q-old" yes
printf '{}' >"$TMP/q-old/home/.cache/boring-distill/queue/sess-new.json"
printf '{}' >"$TMP/q-old/home/.cache/boring-distill/queue/sess-stuck.json"
age_file "$TMP/q-old/home/.cache/boring-distill/queue/sess-new.json" 1
age_file "$TMP/q-old/home/.cache/boring-distill/queue/sess-stuck.json" 7
d7_red "(d7a) queue: oldest of 2 items is 7h old" "$TMP/q-old" "✗ distill queue is stalled — the oldest of 2 waiting items is 7h old (limit 6h): sess-stuck.json"

make_case "$TMP/q-gone" yes
rmdir "$TMP/q-gone/home/.cache/boring-distill/queue"
d7_red "(d7a) queue: folder missing is not an empty queue" "$TMP/q-gone" "✗ cannot measure the distill queue"

make_case "$TMP/q-file" yes
rmdir "$TMP/q-file/home/.cache/boring-distill/queue"
printf 'x' >"$TMP/q-file/home/.cache/boring-distill/queue"
d7_red "(d7a) queue: a file where the folder belongs" "$TMP/q-file" "✗ cannot measure the distill queue"

# (d7b) hermes job, last three runs all failed ---------------------------------------------------
# job_run <hermes_home> <job_id> <hours_ago> <failed|ok> — one output file, named like the real ones.
job_run() {
    out_dir="$1/cron/output/$2"
    mkdir -p "$out_dir"
    run_file="$out_dir/run-$3h-$4.md"
    if [ "$4" = failed ]; then
        printf '# Cron Job: nightly\n\n**Status:** script failed\n\nScript exited with code 1\nstderr:\nTraceback (most recent call last):\n  File "x.py", line 1, in <module>\nImportError: cannot import name budget\n' >"$run_file"
    else
        printf '# Cron Job: nightly\n\n**Status:** silent (empty output)\n' >"$run_file"
    fi
    age_file "$run_file" "$3"
}
make_hermes() { # <hermes_home> — jobs.json with one enabled and one disabled job
    mkdir -p "$1/cron/output"
    printf '%s' '{"jobs":[{"id":"j1","name":"nightly","enabled":true},{"id":"j2","name":"parked","enabled":false}]}' >"$1/cron/jobs.json"
}

# Control: newest run is fine and five older ones failed. A rule that counts failed files (or reads
# the oldest three) goes red here; the output folder holds a fixed count, so only mtime says "latest".
make_case "$TMP/c-recovered" yes
make_hermes "$TMP/c-recovered/hermes"
for h in 20 19 18 17 16; do job_run "$TMP/c-recovered/hermes" j1 "$h" failed; done
job_run "$TMP/c-recovered/hermes" j1 1 ok
( DOCTOR_TEST_HERMES_HOME="$TMP/c-recovered/hermes" \
  d7_green "(d7b) cron: five old failures, newest run ok" "$TMP/c-recovered" "✓ hermes jobs: 0 of 1 judged (of 1 enabled) failed its last 3 runs" ) || exit 1

# Control: a parked (disabled) job with three failures says nothing.
make_case "$TMP/c-parked" yes
make_hermes "$TMP/c-parked/hermes"
job_run "$TMP/c-parked/hermes" j1 5 ok
for h in 3 2 1; do job_run "$TMP/c-parked/hermes" j2 "$h" failed; done
( DOCTOR_TEST_HERMES_HOME="$TMP/c-parked/hermes" \
  d7_green "(d7b) cron: disabled job with three failures" "$TMP/c-parked" "✓ hermes jobs: 0 of 0 judged (of 1 enabled) failed its last 3 runs" ) || exit 1

# Control: two failures are a bad minute, not a verdict (fewer than three runs cannot judge).
make_case "$TMP/c-two" yes
make_hermes "$TMP/c-two/hermes"
for h in 2 1; do job_run "$TMP/c-two/hermes" j1 "$h" failed; done
( DOCTOR_TEST_HERMES_HOME="$TMP/c-two/hermes" \
  d7_green "(d7b) cron: only two runs, both failed" "$TMP/c-two" "✓ hermes jobs: 0 of 0 judged (of 1 enabled) failed its last 3 runs" ) || exit 1

# Mutant: the newest three failed, older ones were fine. Names the job and its first error line.
make_case "$TMP/c-stuck" yes
make_hermes "$TMP/c-stuck/hermes"
for h in 30 29; do job_run "$TMP/c-stuck/hermes" j1 "$h" ok; done
for h in 3 2 1; do job_run "$TMP/c-stuck/hermes" j1 "$h" failed; done
( DOCTOR_TEST_HERMES_HOME="$TMP/c-stuck/hermes" \
  d7_red "(d7b) cron: newest three runs all failed" "$TMP/c-stuck" "✗ hermes job stopped — last 3 runs all 'script failed': nightly (j1): ImportError: cannot import name budget" ) || exit 1

# Mutant: jobs.json that is not JSON is no reading, not an empty job list.
make_case "$TMP/c-unreadable" yes
make_hermes "$TMP/c-unreadable/hermes"
printf 'not json' >"$TMP/c-unreadable/hermes/cron/jobs.json"
( DOCTOR_TEST_HERMES_HOME="$TMP/c-unreadable/hermes" \
  d7_red "(d7b) cron: jobs.json unreadable" "$TMP/c-unreadable" "✗ cannot measure hermes jobs" ) || exit 1

# Control: a hermes home that has no job record at all is 모름, the same reading the morning-card
# check gives it (test_doctor_card.sh case e) — it says so instead of printing a ✓.
make_case "$TMP/c-norecord" yes
mkdir -p "$TMP/c-norecord/hermes/cron"
( DOCTOR_TEST_HERMES_HOME="$TMP/c-norecord/hermes" \
  d7_green "(d7b) cron: hermes home without jobs.json" "$TMP/c-norecord" "! hermes job failures: 모름 — no job record at" ) || exit 1

# (d7c) shared paths that point at a worktree ----------------------------------------------------
# (a) boring-agent bind mounts
make_case "$TMP/s-ok" yes
mkdir -p "$TMP/s-ok/trunk/.git" "$TMP/s-ok/data"
printf 'x' >"$TMP/s-ok/data/f"
( DOCTOR_AGENT_MOUNTS="$TMP/s-ok/trunk
$TMP/s-ok/data" d7_green "(d7c) mounts: a clone (.git folder) and a filled folder" "$TMP/s-ok" "✓ shared paths: boring-agent mounts (2 bind) are real, filled, non-worktree folders" ) || exit 1
# The clone above is the control for the next two: a .git FILE is a worktree, a .git folder is not.
# Its tree is empty except .git, which `ls -A` lists, so "empty folder" cannot be what keeps it green.

make_case "$TMP/s-under" yes
mkdir -p "$TMP/s-under/repo/.claude/worktrees/feat-x"
printf 'x' >"$TMP/s-under/repo/.claude/worktrees/feat-x/f"
( DOCTOR_AGENT_MOUNTS="$TMP/s-under/repo/.claude/worktrees/feat-x" \
  d7_red "(d7c) mounts: under .claude/worktrees" "$TMP/s-under" "✗ boring-agent mount sits under .claude/worktrees (deleted with its branch): $TMP/s-under/repo/.claude/worktrees/feat-x" ) || exit 1

make_case "$TMP/s-wt" yes
mkdir -p "$TMP/s-wt/linked"
printf 'gitdir: /somewhere/.git/worktrees/linked\n' >"$TMP/s-wt/linked/.git"
( DOCTOR_AGENT_MOUNTS="$TMP/s-wt/linked" \
  d7_red "(d7c) mounts: a git worktree (.git is a file)" "$TMP/s-wt" "✗ boring-agent mount is a git worktree (its .git is a file): $TMP/s-wt/linked" ) || exit 1

make_case "$TMP/s-gone" yes
( DOCTOR_AGENT_MOUNTS="$TMP/s-gone/deleted-worktree" \
  d7_red "(d7c) mounts: folder does not exist" "$TMP/s-gone" "✗ boring-agent mount does not exist on this host: $TMP/s-gone/deleted-worktree" ) || exit 1

make_case "$TMP/s-empty" yes
mkdir -p "$TMP/s-empty/hollow"
( DOCTOR_AGENT_MOUNTS="$TMP/s-empty/hollow" \
  d7_red "(d7c) mounts: empty folder" "$TMP/s-empty" "✗ boring-agent mount is an empty folder: $TMP/s-empty/hollow" ) || exit 1

make_case "$TMP/s-nodocker" yes
( DOCTOR_AGENT_INSPECT_FAIL=1 \
  d7_red "(d7c) mounts: docker inspect fails is no reading" "$TMP/s-nodocker" "✗ cannot measure boring-agent mounts — docker inspect boring-agent failed" ) || exit 1

# (b) hook commands in settings.json: absolute paths only (add_hook is defined with the helpers above).
make_case "$TMP/h-ok" yes
printf '#!/bin/sh\n' >"$TMP/h-ok/real-hook.sh"
add_hook "$TMP/h-ok" "$TMP/h-ok/real-hook.sh --flag >/dev/null"
d7_green "(d7c) hooks: an absolute path that exists" "$TMP/h-ok" "✓ Claude hook commands: 1 absolute path(s), none under .claude/worktrees or missing"

make_case "$TMP/h-guarded" yes
add_hook "$TMP/h-guarded" "S=$TMP/h-guarded/optional-shim.py; if [ -r \$S ]; then exec python3 \$S; else exec true; fi"
d7_green "(d7c) hooks: a missing path the command itself tests for" "$TMP/h-guarded" "! Claude hook command names $TMP/h-guarded/optional-shim.py, which does not exist — the command tests for it and falls back, so it still runs"

make_case "$TMP/h-worktree" yes
mkdir -p "$TMP/h-worktree/repo/.claude/worktrees/old"
printf '#!/bin/sh\n' >"$TMP/h-worktree/repo/.claude/worktrees/old/hook.sh"
add_hook "$TMP/h-worktree" "$TMP/h-worktree/repo/.claude/worktrees/old/hook.sh"
d7_red "(d7c) hooks: a path under .claude/worktrees, even one that still exists" "$TMP/h-worktree" "✗ Claude hook command names a path under .claude/worktrees: $TMP/h-worktree/repo/.claude/worktrees/old/hook.sh"

make_case "$TMP/h-missing" yes
add_hook "$TMP/h-missing" "$TMP/h-missing/deleted-hook.sh"
d7_red "(d7c) hooks: an unguarded path that does not exist" "$TMP/h-missing" "✗ Claude hook command names a file that does not exist: $TMP/h-missing/deleted-hook.sh"

make_case "$TMP/h-unreadable" yes
printf 'not json' >"$TMP/h-unreadable/home/.claude/settings.json"
d7_red "(d7c) hooks: settings.json unreadable is no reading" "$TMP/h-unreadable" "✗ cannot measure hook paths"

# ---- C-PORT-S7: the event probes and the inline snippets are answered by the drudge binary. ----

# One strict run makes exactly the Python calls the contract lists as remaining, and no others.
# The (a1b) sentinel runs through the registered hook command in a sandbox, not through doctor's
# own `uv run`; with the SessionEnd hook registered as `drudge hook distill` it is a POSIX-sh
# script and no Python at all, and the Codex status is `drudge collect codex --status`, so the list
# holds the two questions put to the installer: its script list and (d5b2)'s wiring verdict.
cat >"$TMP/remaining_python.txt" <<'LIST'
agent_wiring.py --check-hermes-wiring
agent_wiring.py --list-hermes-scripts
LIST
# The scene needs every moved snippet to run: a hermes home with an enabled morning-card job and
# today's output file (card-job, card-judge), and an enabled job with three output files
# (cron-failures judges it). Without it those three print "모름" and never execute.
# SessionEnd and UserPromptSubmit registered the way the installer writes them once the binary
# knows `hook distill`: `<binary> hook <name>`, the binary a stub that answers every `hook …` with 0.
make_drudge_registration() { # <case-dir>
    mkdir -p "$1/hookbin"
    printf '#!/bin/sh\nexit 0\n' >"$1/hookbin/drudge"
    chmod +x "$1/hookbin/drudge"
    cat >"$1/home/.claude/settings.json" <<JSON
{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"$1/hookbin/drudge hook distill","timeout":130,"async":true}]}],"PreCompact":[{"hooks":[{"type":"command","command":"$1/hookbin/drudge hook distill","timeout":130,"async":true}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"$1/hookbin/drudge hook recall"}]}]}}
JSON
}
make_rp_hermes() { # <hermes-dir>
    card_id=f1f703aac9b2ec3f
    night_id=cc33a556631a
    mkdir -p "$1/cron/output/$card_id" "$1/cron/output/$night_id"
    printf '{"jobs":[{"id":"%s","name":"morning-card","enabled":true},{"id":"%s","name":"nightly","enabled":true}]}\n' \
        "$card_id" "$night_id" >"$1/cron/jobs.json"
    printf '[run-morning-card] ok exit=0 posted_ts=1790550084.910269\n' \
        >"$1/cron/output/$card_id/$(date +%Y-%m-%d_%H-%M-%S).md"
    for n in 1 2 3; do
        printf '# Cron Job: nightly\n\n**Status:** ok\n' >"$1/cron/output/$night_id/2026-12-01_00-00-0$n.md"
    done
}
rp_executed() { # <out> — the three hermes-side moved snippets really ran
    # The last line is the Codex status the host CLI printed: the call ran, and it read the stubbed
    # launchd/crontab as a loaded worker.
    for want in "✓ morning card: posted at" "✓ hermes jobs: 0 of 1 judged (of 2 enabled)" "[codex-status] host_worker found=true loaded=true"; do
        grep -qF "$want" "$1" || {
            cat "$1"
            echo "FAIL: the remaining-python scene did not execute its snippets — '$want' missing" >&2
            exit 1
        }
    done
}
make_case "$TMP/rp" yes
make_rp_hermes "$TMP/rp/hermes"
make_drudge_registration "$TMP/rp"
( DOCTOR_TEST_HERMES_HOME="$TMP/rp/hermes" run_strict "$TMP/rp" "$TMP/rp.out" ) || {
    cat "$TMP/rp.out"
    echo "FAIL: the remaining-python scene must itself be a passing strict run" >&2
    exit 1
}
rp_executed "$TMP/rp.out"
LC_ALL=C sort "$TMP/rp/uv.calls" >"$TMP/rp.calls.sorted"
if ! diff "$TMP/remaining_python.txt" "$TMP/rp.calls.sorted"; then
    echo "FAIL: strict doctor's uv/python calls differ from the contract's remaining_python (diff above: < expected, > ran)" >&2
    exit 1
fi
echo "ok - strict doctor runs exactly the 2 remaining python calls, with every snippet executed"

# Violation: each call moved this slice (and one from the last) put back to Python must show up in
# that list, so the assertion can go red for every one of them.
mkdir -p "$TMP/mut"
ln -sfn "$ROOT/scripts/lib" "$TMP/mut/lib"
back_to_python() { # <name> <doctor.sh text that is the drudge call> <the Python call that replaces it>
    sed "s|$2|$3|" "$ROOT/scripts/doctor.sh" >"$TMP/mut/doctor.sh"
    cmp -s "$ROOT/scripts/doctor.sh" "$TMP/mut/doctor.sh" && {
        echo "FAIL: the $1-back-to-Python mutant did not apply" >&2
        exit 1
    }
    make_case "$TMP/rp-mut-$1" yes
    make_drudge_registration "$TMP/rp-mut-$1"
    ( DOCTOR_TEST_HERMES_HOME="$TMP/rp/hermes" DOCTOR_SH="$TMP/mut/doctor.sh" run_strict "$TMP/rp-mut-$1" "$TMP/rp-mut-$1.out" ) || true
    LC_ALL=C sort "$TMP/rp-mut-$1/uv.calls" >"$TMP/rp-mut-$1.calls.sorted"
    if diff "$TMP/remaining_python.txt" "$TMP/rp-mut-$1.calls.sorted" >/dev/null; then
        echo "FAIL: a $1 call moved back to Python still matched the remaining_python list" >&2
        exit 1
    fi
    echo "ok - moving $1 back to Python breaks the remaining_python assertion"
}
back_to_python stale-gates \
    '"\$DRUDGE_BIN" events stale-gates 2>&1' \
    'uv run --locked --project "$BORING_HOME" python "$BORING_HOME/src/ohmyboring/adapters/events.py" --stale-gates 2>\&1'
back_to_python verdict-spool-loss \
    '"\$DRUDGE_BIN" events verdict-spool-loss 2>/dev/null' \
    'uv run --locked --project "$BORING_HOME" python "$BORING_HOME/src/ohmyboring/adapters/events.py" --verdict-spool-loss 2>/dev/null'
back_to_python duplicate-injections \
    '"\$DRUDGE_BIN" doctor-probe duplicate-injections 2>/dev/null' \
    'uv run --locked --project "$BORING_HOME" python "$BORING_HOME/agents/shared/uptake_core.py" --duplicate-injections 2>/dev/null'
back_to_python sentinel \
    'HOME="\$sandbox" sh -c "\$probe_cmd"' \
    'HOME="$sandbox" sh -c "python3 $sentinel"'
back_to_python uptake-sensitivity \
    '"\$DRUDGE_BIN" doctor-probe uptake-sensitivity 2>/dev/null' \
    'uv run --locked --project "$BORING_HOME" python "$BORING_HOME/agents/shared/uptake_core.py" --sensitivity-probe 2>/dev/null'
back_to_python uptake-self-check \
    '"\$DRUDGE_BIN" doctor-probe uptake-self-check 2>&1' \
    'uv run --locked --project "$BORING_HOME" python "$BORING_HOME/agents/shared/uptake_core.py" --self-check 2>\&1'
back_to_python uptake-pipeline \
    '"\$DRUDGE_BIN" doctor-probe uptake-pipeline 2>/dev/null' \
    'uv run --locked --project "$BORING_HOME" python "$BORING_HOME/agents/shared/uptake_core.py" --pipeline-probe 2>/dev/null'
back_to_python hook-registrations \
    '"\$DRUDGE_BIN" doctor-probe hook-registrations --boring-home "\$BORING_HOME" 2>&1' \
    'uv run --locked --project "$BORING_HOME" python "$wiring" --check-registrations --boring-home "$BORING_HOME" 2>\&1'
back_to_python midpoint \
    '"\$DRUDGE_BIN" doctor-probe midpoint 2>&1' \
    'uv run --locked --project "$BORING_HOME" python "$BORING_HOME/scripts/uptake-verdict.py" --midpoint 2>\&1'
back_to_python codex-status \
    '"\$DRUDGE_BIN" collect codex \$codex_args' \
    'uv run --locked --project "$BORING_HOME" python "$BORING_HOME/agents/codex/collect-sessions.py" $codex_args'
back_to_python ingest-queue \
    '"\$DRUDGE_BIN" doctor-probe ingest-queue --url "\$ingest_url" --hours "\$ingest_window_h" 2>/dev/null' \
    'uv run --locked --project "$BORING_HOME" python "$BORING_HOME/ingest.py" "$ingest_url" 2>/dev/null'

# Not measurable is red, once, with the reason — never a silent Python fallback.
not_measurable() { # <label> <case-dir> <expected reason fragment> <once|any> [failed_* flag the doctor event must carry]
    grep -q "✗ readiness: one or more doctor checks failed" "$2.out" || {
        cat "$2.out"
        echo "FAIL: $1 — strict doctor must be red" >&2
        exit 1
    }
    grep -qF "$3" "$2.out" || {
        cat "$2.out"
        echo "FAIL: $1 — the reason '$3' is not in the output" >&2
        exit 1
    }
    n="$(grep -cF "cannot measure the event, hook, card and job probes" "$2.out" || true)"
    case "$4" in
        once) [ "$n" = 1 ] || { cat "$2.out"; echo "FAIL: $1 — the no-binary line must appear once, saw $n" >&2; exit 1; } ;;
    esac
    [ ! -s "$2/uv.calls" ] || ! grep -qE "^(events.py --(stale-gates|sink-mode|record|recent|verdict)|uptake_core.py --(duplicate-injections|sensitivity-probe|self-check|pipeline-probe)|uptake-verdict.py|agent_wiring.py --check-registrations)" "$2/uv.calls" || {
        echo "FAIL: $1 — doctor fell back to Python for a probe that moved" >&2
        exit 1
    }
    # Red alone is not enough: the flag is what --fix, the doctor event and the briefing read, and a
    # check that goes red without raising its own flag hides behind whichever other one is raised.
    # A run with no host CLI cannot write the event, so those scenes pass no flag.
    if [ -n "${5:-}" ]; then
        event_row "$2" failed | grep -qF "\"$5\": 1" || {
            cat "$2/home/.cache/oh-my-boring/events.ndjson" 2>/dev/null || true
            echo "FAIL: $1 — the doctor event does not carry $5=1" >&2
            exit 1
        }
    fi
    echo "ok - $1"
}

( DOCTOR_HOST_CLI=none make_case "$TMP/nm-none" yes )
( run_strict "$TMP/nm-none" "$TMP/nm-none.out" ) && { cat "$TMP/nm-none.out"; echo "FAIL: strict doctor passed with no host CLI" >&2; exit 1; }
not_measurable "no host CLI binary is red, once, naming cargo build" "$TMP/nm-none" "host CLI not built: cargo build --release" once

( DOCTOR_HOST_CLI=old make_case "$TMP/nm-old" yes )
( run_strict "$TMP/nm-old" "$TMP/nm-old.out" ) && { cat "$TMP/nm-old.out"; echo "FAIL: strict doctor passed with an old host CLI" >&2; exit 1; }
not_measurable "a host CLI that predates the subcommands is red, once" "$TMP/nm-old" "host CLI too old" once

make_case "$TMP/nm-abnormal" yes
write_host_cli "$TMP/nm-abnormal/boring/drudge/target/release/drudge" '[ "${1:-}" = events ] && [ "${2:-}" = stale-gates ] && { echo "boom" >&2; exit 3; }'
( run_strict "$TMP/nm-abnormal" "$TMP/nm-abnormal.out" ) && { cat "$TMP/nm-abnormal.out"; echo "FAIL: strict doctor passed with an abnormal stale-gates exit" >&2; exit 1; }
not_measurable "an abnormal exit of one probe is red with its reason" "$TMP/nm-abnormal" "cannot measure watched gates — drudge events stale-gates exited 3" any failed_resolution

# rc 1 is the old snippet's uncaught exception and keeps its reading; a crash (101 = Rust panic)
# must not fall through to that reading as 모름.
for crash in "events sink-mode" "doctor-probe card-job" "doctor-probe card-judge" "events verdict-spool-loss" "doctor-probe duplicate-injections" "doctor-probe hook-registrations" "doctor-probe midpoint" "doctor-probe uptake-sensitivity" "doctor-probe uptake-self-check" "doctor-probe uptake-pipeline" "doctor-probe ingest-queue"; do
    c="$TMP/nm-crash-${crash#* }"
    case "$crash" in
        "events sink-mode"|"events verdict-spool-loss") flag=failed_eventlog ;;
        "doctor-probe card-job"|"doctor-probe card-judge") flag=failed_card ;;
        "doctor-probe midpoint") flag=failed_midpoint ;;
        "doctor-probe ingest-queue") flag=failed_queue ;;
        *) flag=failed_hooks ;;
    esac
    make_case "$c" yes
    # Keep the passing fixture's version/vector-check answers, so the crash is the only red.
    write_host_cli "$c/boring/drudge/target/release/drudge" "[ \"\${1:-} \${2:-}\" = \"$crash\" ] && exit 101
case \"\${1:-}\" in
  version) exit 0 ;;
  vector-check) echo \"backend=pgvector — 해당 없음 (boring.json does not ask for surreal)\"; exit 0 ;;
esac"
    ( DOCTOR_TEST_HERMES_HOME="$TMP/rp/hermes" run_strict "$c" "$c.out" ) && { cat "$c.out"; echo "FAIL: strict doctor passed with $crash exiting 101" >&2; exit 1; }
    not_measurable "a crash of $crash is red with its reason" "$c" "drudge $crash exited 101" any "$flag"
done

# The control for the four probes this slice moved: the same crash, run through doctor with the
# probe's exit code thrown away (how the old Python calls were read), must NOT print that reason —
# otherwise the assertion above would pass on code that never looked at the code.
ignore_rc() { # <crash> <variable that holds the probe's exit code>
    c="$TMP/nm-crash-${1#* }"
    sed "s|^\( *\)$2=\$?\$|\1$2=0|" "$ROOT/scripts/doctor.sh" >"$TMP/mut/doctor.sh"
    cmp -s "$ROOT/scripts/doctor.sh" "$TMP/mut/doctor.sh" && {
        echo "FAIL: the $2-ignored mutant did not apply" >&2
        exit 1
    }
    ( DOCTOR_TEST_HERMES_HOME="$TMP/rp/hermes" DOCTOR_SH="$TMP/mut/doctor.sh" run_strict "$c" "$c.ctl.out" ) || true
    if grep -qF "drudge $1 exited 101" "$c.ctl.out"; then
        cat "$c.ctl.out"
        echo "FAIL: with $2 thrown away the reason for $1 still appeared — the crash assertion does not depend on the code" >&2
        exit 1
    fi
    echo "ok - control: with $2 ignored, a crash of $1 does not give its reason"
}
ignore_rc "events verdict-spool-loss" spool_loss_rc
ignore_rc "doctor-probe duplicate-injections" dup_rc
ignore_rc "doctor-probe hook-registrations" reg_rc
ignore_rc "doctor-probe midpoint" midpoint_rc
ignore_rc "doctor-probe uptake-sensitivity" sens_rc
ignore_rc "doctor-probe uptake-self-check" check_rc
ignore_rc "doctor-probe uptake-pipeline" pipe_rc

# Exit 2 is what clap answers an unknown subcommand with, so no probe can promise it: a host CLI that
# predates the uptake probes must be red as "cannot measure", never read as blind or as a pass.
for old in uptake-sensitivity uptake-self-check uptake-pipeline; do
    c="$TMP/nm-rc2-$old"
    make_case "$c" yes
    write_host_cli "$c/boring/drudge/target/release/drudge" "[ \"\${1:-} \${2:-}\" = \"doctor-probe $old\" ] && exit 2
case \"\${1:-}\" in
  version) exit 0 ;;
  vector-check) echo \"backend=pgvector — 해당 없음 (boring.json does not ask for surreal)\"; exit 0 ;;
esac"
    ( DOCTOR_TEST_HERMES_HOME="$TMP/rp/hermes" run_strict "$c" "$c.out" ) && { cat "$c.out"; echo "FAIL: strict doctor passed with $old exiting 2" >&2; exit 1; }
    not_measurable "an exit 2 of $old is red as cannot-measure" "$c" "drudge doctor-probe $old exited 2" any failed_hooks
done

# The Codex status moved to `drudge collect codex --status`: a host CLI that predates `collect` is
# red as cannot-measure (never a skipped check), and a status that says "not ready" is red with its
# own flag, whatever else is green.
make_case "$TMP/nm-collect-old" yes
write_host_cli "$TMP/nm-collect-old/boring/drudge/target/release/drudge" '[ "${1:-}" = collect ] && { echo "error: unrecognized subcommand collect" >&2; exit 2; }
case "${1:-}" in
  version) exit 0 ;;
  vector-check) echo "backend=pgvector — 해당 없음 (boring.json does not ask for surreal)"; exit 0 ;;
esac'
( DOCTOR_TEST_HERMES_HOME="$TMP/rp/hermes" run_strict "$TMP/nm-collect-old" "$TMP/nm-collect-old.out" ) && { cat "$TMP/nm-collect-old.out"; echo "FAIL: strict doctor passed with a host CLI that has no collect subcommand" >&2; exit 1; }
not_measurable "a host CLI without the collect subcommand is red, not a skipped check" "$TMP/nm-collect-old" "cannot measure Codex session ingestion — host CLI too old" any failed_codex
make_case "$TMP/codex-no-worker" yes
( DOCTOR_HOST_WORKER_RC=1 DOCTOR_TEST_HERMES_HOME="$TMP/rp/hermes" run_strict "$TMP/codex-no-worker" "$TMP/codex-no-worker.out" ) && { cat "$TMP/codex-no-worker.out"; echo "FAIL: strict doctor passed with no Codex ingestion scheduler loaded" >&2; exit 1; }
grep -qF "[codex-status] readiness_issue no codex ingestion scheduler active" "$TMP/codex-no-worker.out" || {
    cat "$TMP/codex-no-worker.out"
    echo "FAIL: the Codex status did not say that no scheduler is active" >&2
    exit 1
}
not_measurable "a Codex status that is not ready is red with its own flag" "$TMP/codex-no-worker" "Codex session ingestion status failed" any failed_codex

# What failed is said, not "too old": a CLI that cannot even print `collect codex --help` for another
# reason (a missing library, say) is red with its own exit code and first line.
make_case "$TMP/nm-collect-broken" yes
write_host_cli "$TMP/nm-collect-broken/boring/drudge/target/release/drudge" '[ "${1:-}" = collect ] && { echo "dyld: Library not loaded: libssl.dylib" >&2; exit 3; }
case "${1:-}" in
  version) exit 0 ;;
  vector-check) echo "backend=pgvector — 해당 없음 (boring.json does not ask for surreal)"; exit 0 ;;
esac'
( DOCTOR_TEST_HERMES_HOME="$TMP/rp/hermes" run_strict "$TMP/nm-collect-broken" "$TMP/nm-collect-broken.out" ) && { cat "$TMP/nm-collect-broken.out"; echo "FAIL: strict doctor passed with a host CLI whose collect --help fails" >&2; exit 1; }
not_measurable "a collect --help that fails for another reason says what failed" "$TMP/nm-collect-broken" "collect codex --help' exited 3: dyld: Library not loaded: libssl.dylib" any failed_codex
! grep -qF "host CLI too old" "$TMP/nm-collect-broken.out" || { cat "$TMP/nm-collect-broken.out"; echo "FAIL: a broken collect --help was reported as too old" >&2; exit 1; }

# A Codex session folder that is not there is not measured: strict is red and names the folder. The
# control is the same fixture with the folder present, which is green on this check.
make_case "$TMP/codex-no-folder" yes
rmdir "$TMP/codex-no-folder/home/.codex/sessions"
( DOCTOR_TEST_HERMES_HOME="$TMP/rp/hermes" run_strict "$TMP/codex-no-folder" "$TMP/codex-no-folder.out" ) && { cat "$TMP/codex-no-folder.out"; echo "FAIL: strict doctor passed with no Codex session folder" >&2; exit 1; }
grep -qF "[codex-status] readiness_issue codex session folder not measured:" "$TMP/codex-no-folder.out" || {
    cat "$TMP/codex-no-folder.out"
    echo "FAIL: the Codex status did not say that the session folder was not measured" >&2
    exit 1
}
grep -F "codex session folder not measured" "$TMP/codex-no-folder.out" | grep -qF "$TMP/codex-no-folder/home/.codex/sessions" || {
    cat "$TMP/codex-no-folder.out"
    echo "FAIL: the Codex status did not name the folder" >&2
    exit 1
}
not_measurable "a missing Codex session folder is red with its own flag" "$TMP/codex-no-folder" "Codex session ingestion status failed" any failed_codex
# A machine without Codex (no ~/.codex at all) has nothing to measure: green with an info line, even
# with no ingestion scheduler loaded. ~/.codex present and its sessions folder gone is the red case above.
make_case "$TMP/codex-not-applicable" yes
rmdir "$TMP/codex-not-applicable/home/.codex/sessions" "$TMP/codex-not-applicable/home/.codex"
( DOCTOR_HOST_WORKER_RC=1 DOCTOR_TEST_HERMES_HOME="$TMP/rp/hermes" run_strict "$TMP/codex-not-applicable" "$TMP/codex-not-applicable.out" ) || { cat "$TMP/codex-not-applicable.out"; echo "FAIL: strict doctor was red on a machine without Codex" >&2; exit 1; }
grep -qF "[codex-status] not_applicable" "$TMP/codex-not-applicable.out" || {
    cat "$TMP/codex-not-applicable.out"
    echo "FAIL: a machine without Codex did not say not_applicable" >&2
    exit 1
}
! grep -qF "readiness_issue" "$TMP/codex-not-applicable.out" || { cat "$TMP/codex-not-applicable.out"; echo "FAIL: a machine without Codex raised a readiness issue" >&2; exit 1; }
echo "ok - a machine without ~/.codex is not applicable, not red"
make_case "$TMP/codex-folder-control" yes
( DOCTOR_TEST_HERMES_HOME="$TMP/rp/hermes" run_strict "$TMP/codex-folder-control" "$TMP/codex-folder-control.out" ) || { cat "$TMP/codex-folder-control.out"; echo "FAIL: strict doctor was red with the Codex session folder present" >&2; exit 1; }
! grep -qF "codex session folder not measured" "$TMP/codex-folder-control.out" || { cat "$TMP/codex-folder-control.out"; echo "FAIL: the control said the folder was not measured" >&2; exit 1; }
echo "ok - a present Codex session folder is measured and green"

# Every no-host-CLI branch raises the flag of the check it speaks for: each note_no_drudge is
# followed, within two lines, by a failed_* assignment (or shared_bad, which becomes failed_shared). A run with no binary cannot write the
# doctor event, so the flag cannot be read from one; the branch is read at the source.
unflagged_note_sites() { # <file>
    awk '{ line[NR] = $0 }
         END { for (i = 1; i <= NR; i++) {
             if (line[i] !~ /note_no_drudge/ || line[i] ~ /^note_no_drudge\(\)/ || line[i] ~ /^[ \t]*#/) continue
             ok = 0
             for (j = i; j <= i + 2; j++) if (line[j] ~ /(failed_[a-z]+|shared_bad)=1/) ok = 1
             if (!ok) print i ": " line[i]
         } }' "$1"
}
unflagged="$(unflagged_note_sites "$ROOT/scripts/doctor.sh")"
[ -z "$unflagged" ] || {
    echo "FAIL: note_no_drudge without a failed_* flag nearby:" >&2
    echo "$unflagged" >&2
    exit 1
}
printf '    note_no_drudge\n    sink_mode="UNMEASURED"\n    other_line\n' >"$TMP/unflagged.sample"
[ -n "$(unflagged_note_sites "$TMP/unflagged.sample")" ] || {
    echo "FAIL: the flag-site check cannot see a note_no_drudge with no flag" >&2
    exit 1
}
echo "ok - every no-host-CLI branch raises its flag, and the check can see one that does not"

# W6: the strict `failures` string and the doctor event carry the same flags, and a midpoint
# shortfall reaches both. The string is not printed, so the two lists are compared at the source.
sed -n 's/^    failures="\(.*\)"$/\1/p' "$ROOT/scripts/doctor.sh" | grep -o 'failed_[a-z]*' | LC_ALL=C sort >"$TMP/flags.string"
grep -o -- '--field "failed_[a-z]*' "$ROOT/scripts/doctor.sh" | sed 's/--field "//' | LC_ALL=C sort >"$TMP/flags.event"
if ! diff "$TMP/flags.string" "$TMP/flags.event"; then
    echo "FAIL: the strict failures flags and the doctor event's failed_* fields differ (< failures, > event)" >&2
    exit 1
fi
echo "ok - the strict failures flags equal the doctor event's failed_* fields ($(wc -l <"$TMP/flags.event" | tr -d ' ') flags)"
make_case "$TMP/midpoint" yes
( DOCTOR_MIDPOINT_RC=3 run_strict "$TMP/midpoint" "$TMP/midpoint.out" ) && { echo "FAIL: a midpoint shortfall must fail strict" >&2; exit 1; }
[ -n "$(event_row "$TMP/midpoint" failed | grep '"failed_midpoint": 1')" ] || {
    cat "$TMP/midpoint/home/.cache/oh-my-boring/events.ndjson" 2>/dev/null || true
    echo "FAIL: the doctor event did not carry failed_midpoint=1" >&2
    exit 1
}
echo "ok - a midpoint shortfall is in the doctor event as failed_midpoint=1"

# Exit 2 has two owners: the probe's own "engine unreachable" (a warning) and the argument parser
# of a host CLI that has doctor-probe but not midpoint (not measured, so red).
make_case "$TMP/nm-mp-old" yes
write_host_cli "$TMP/nm-mp-old/boring/drudge/target/release/drudge" '[ "${1:-} ${2:-}" = "doctor-probe midpoint" ] && { echo "error: unrecognized subcommand midpoint" >&2; exit 2; }
case "${1:-}" in
  version) exit 0 ;;
  vector-check) echo "backend=pgvector — 해당 없음 (boring.json does not ask for surreal)"; exit 0 ;;
esac'
( run_strict "$TMP/nm-mp-old" "$TMP/nm-mp-old.out" ) && { cat "$TMP/nm-mp-old.out"; echo "FAIL: strict doctor passed with a host CLI that has no midpoint probe" >&2; exit 1; }
not_measurable "a host CLI without the midpoint probe is red, not a warning" "$TMP/nm-mp-old" "cannot measure the midpoint — host CLI too old" any failed_midpoint
make_case "$TMP/mp-down" yes
( DOCTOR_MIDPOINT_RC=2 run_strict "$TMP/mp-down" "$TMP/mp-down.out" ) || { cat "$TMP/mp-down.out"; echo "FAIL: an unreachable engine at the midpoint is a warning, not a failure" >&2; exit 1; }
grep -qF "! midpoint check could not run — [uptake-verdict] fake engine unreachable" "$TMP/mp-down.out" || {
    cat "$TMP/mp-down.out"
    echo "FAIL: the midpoint warning does not carry the probe's reason" >&2
    exit 1
}
echo "ok - control: the midpoint probe's own exit 2 stays a warning with its reason"

echo "doctor strict gate tests passed"
