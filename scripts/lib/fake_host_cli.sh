# Shared by the test_doctor*.sh suites: the host CLI doctor runs is the REAL debug drudge, wrapped.
# The wrapper answers only what a fixture has to pin (`version`, `vector-check`, via the head
# script the caller passes) and hands every other subcommand to the real binary, so the event
# probes and doctor-probe are exercised, not imitated. It also points the event sink at a dead
# port and the spool under the fixture HOME, so no test row can reach a live engine.

# real_drudge: the binary the wrapper delegates to; stops the suite when it was never built.
real_drudge() {
    bin="${DOCTOR_REAL_DRUDGE:-$ROOT/drudge/target/debug/drudge}"
    if [ ! -x "$bin" ]; then
        echo "FAIL: $bin is not built — run 'cargo build' in drudge/ first (guard.sh builds it before this suite)" >&2
        exit 1
    fi
    printf '%s' "$bin"
}

# The one network call of the gate probe (`drudge events stale-gates`) is `gh api` for the newest
# finished ci.yml runs and the eval-gate job of one; the wrapper puts this fake first on PATH so a
# suite can never reach the developer's real gh. DOCTOR_STALE_GATES_FAIL=1 makes the last success
# 35 days old, DOCTOR_GH_FAIL=1 makes gh itself fail; any other call is unmodelled and fails loudly.
write_fake_gh() {
    mkdir -p "$(dirname "$1")"
    cat >"$1" <<'SH'
#!/bin/sh
if [ "${DOCTOR_GH_FAIL:-0}" = 1 ]; then
    echo "gh: simulated failure" >&2
    exit 4
fi
case "${1:-} ${2:-}" in
  "api repos/{owner}/{repo}/actions/workflows/ci.yml/runs?"*)
    printf '{"workflow_runs":[{"id":4242}]}'
    exit 0
    ;;
  "api repos/{owner}/{repo}/actions/runs/4242/jobs")
    age_days=1
    [ "${DOCTOR_STALE_GATES_FAIL:-0}" = 1 ] && age_days=35
    t=$(( $(date +%s) - age_days * 86400 ))
    done_at="$(date -u -r "$t" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -d "@$t" +%Y-%m-%dT%H:%M:%SZ)"
    printf '{"jobs":[{"name":"eval-gate","conclusion":"success","completed_at":"%s"}]}' "$done_at"
    exit 0
    ;;
esac
echo "fake gh: unmodelled call: $*" >&2
exit 7
SH
    chmod +x "$1"
}

# doctor-probe uptake-sensitivity | uptake-pipeline | uptake-self-check — the three scorer checks'
# blind, contaminated, crashed and unknown answers, picked by DOCTOR_UPTAKE_* (unset: the real probe
# reads the fixture's own ledger).
# Two answers a POSIX fixture cannot produce from files, scripted by env after a head script's own
# lines (so a crash scene's `exit 101` still comes first):
#   doctor-probe midpoint — the engine's event feed is not here; DOCTOR_MIDPOINT_RC picks the exit
#     code (default 5, outside the gate's window, silent by contract; 3 is a shortfall).
#   doctor-probe duplicate-injections — only while DOCTOR_LEDGER names a canned ledger; unset, the
#     real probe reads the fixture's own ledger file.
# Anything else falls through to the real binary.
CANNED_PROBES='case "${1:-} ${2:-}" in
  "doctor-probe midpoint")
    [ "${3:-}" = --help ] && exit 0
    [ "${DOCTOR_MIDPOINT_RC:-5}" = 3 ] && echo "[midpoint] fake shortfall"
    [ "${DOCTOR_MIDPOINT_RC:-5}" = 2 ] && echo "[uptake-verdict] fake engine unreachable"
    exit "${DOCTOR_MIDPOINT_RC:-5}" ;;
  "doctor-probe uptake-sensitivity")
    [ "${DOCTOR_UPTAKE_BLIND:-0}" = 1 ] && {
      echo "uptake_sensitivity=blind rows=12 reason=a phrase was handed back and not counted"
      exit 1
    } ;;
  "doctor-probe uptake-pipeline")
    [ "${DOCTOR_UPTAKE_PIPELINE_BLIND:-0}" = 1 ] && {
      echo "uptake_pipeline_probe=blind reason=a.jsonl read back with no turn markers at all"
      exit 1
    }
    [ "${DOCTOR_UPTAKE_PIPELINE_UNKNOWN:-0}" = 1 ] && {
      echo "uptake_pipeline_probe=unknown reason=no_ledger_session_has_a_transcript"
      exit 0
    } ;;
  "doctor-probe uptake-self-check")
    [ "${DOCTOR_UPTAKE_CONTAMINATED:-0}" = 1 ] && {
      echo "uptake_self_check=contaminated cross=40/100 rate=0.4000 treatment=45/100"
      exit 1
    }
    [ "${DOCTOR_UPTAKE_SELF_CRASH:-0}" = 1 ] && {
      echo "thread main panicked at uptake_probe.rs: simulated" >&2
      exit 101
    }
    [ "${DOCTOR_UPTAKE_SELF_UNKNOWN:-0}" = 1 ] && {
      echo "uptake_self_check=unknown cross=0/0 reason=too_few_sessions_or_transcripts"
      exit 0
    } ;;
  "doctor-probe duplicate-injections")
    tail="in_window_duplicates=2 in_window_rows=98 in_window_sessions=1 out_of_window_duplicates=0 out_of_window_rows=0 oldest_out=- since=2026-09-18 until=2026-10-02"
    case "${DOCTOR_LEDGER:-}" in
      recent_dupes) echo "injection_ledger readable=1 recent_days=7 recent_duplicates=3 recent_rows=40 recent_sessions=1 $tail"; exit 1 ;;
      unreadable) echo "injection_ledger readable=0 recent_days=7 recent_duplicates=0 recent_rows=0 recent_sessions=0 $tail"; exit 1 ;;
      empty_week) echo "injection_ledger readable=1 recent_days=7 recent_duplicates=0 recent_rows=0 recent_sessions=0 $tail"; exit 1 ;;
      closed_window) echo "injection_ledger readable=1 recent_days=7 recent_duplicates=0 recent_rows=40 recent_sessions=0 $tail"; exit 0 ;;
    esac ;;
esac'

# The Codex ingestion status (`drudge collect codex --status`) asks launchd (macOS) or the user
# crontab (Linux) whether the host worker is there, and records a `collector_status` event. A
# fixture must answer both the same on every machine: the worker is loaded unless
# DOCTOR_HOST_WORKER_RC is non-zero, and the event goes to a log of its own, not to the spool the
# spool checks count. Only the `collect` subcommand gets this; every other call is untouched.
write_fake_host_worker() { # <dir>
    mkdir -p "$1"
    cat >"$1/launchctl" <<'SH'
#!/bin/sh
exit "${DOCTOR_HOST_WORKER_RC:-0}"
SH
    cat >"$1/crontab" <<'SH'
#!/bin/sh
[ "${DOCTOR_HOST_WORKER_RC:-0}" = 0 ] || exit 1
printf '*/20 * * * * run # com.ohmyboring.codex-ingest\n'
SH
    chmod +x "$1/launchctl" "$1/crontab"
}

# write_host_cli <dest> <head-script-body>
write_host_cli() {
    dest="$1"
    head_body="$2"
    real="$(real_drudge)"
    mkdir -p "$(dirname "$dest")"
    write_fake_gh "$(dirname "$dest")/ghbin/gh"
    write_fake_host_worker "$(dirname "$dest")/workerbin"
    {
        printf '#!/bin/sh\n'
        printf 'PATH="%s/ghbin:$PATH"; export PATH\n' "$(cd "$(dirname "$dest")" && pwd)"
        printf '%s\n' "$head_body"
        printf '%s\n' 'if [ "${1:-}" = collect ]; then'
        printf '    here="%s"\n' "$(cd "$(dirname "$dest")" && pwd)"
        printf '%s\n' '    PATH="$here/workerbin:$PATH"; export PATH'
        printf '%s\n' '    BORING_EVENT_LOG="$here/collect-events.ndjson"; export BORING_EVENT_LOG'
        printf '%s\n' '    if [ "${DOCTOR_HOST_WORKER_RC:-0}" = 0 ]; then'
        printf '%s\n' '        mkdir -p "$HOME/Library/LaunchAgents"'
        printf '%s\n' '        : >"$HOME/Library/LaunchAgents/com.ohmyboring.codex-ingest.plist"'
        printf '%s\n' '    fi'
        printf '%s\n' 'fi'
        printf '%s\n' "$CANNED_PROBES"
        printf '%s\n' ': "${BORING_EVENT_SINK_URL:=http://127.0.0.1:1/events}"'
        printf '%s\n' 'export BORING_EVENT_SINK_URL'
        # guard.sh exports an isolated log that would swallow the fixture spool's rows.
        printf '%s\n' 'unset BORING_EVENT_ISOLATED_LOG'
        printf '%s\n' '[ -z "${DOCTOR_EVENT_SINK_MODE:-}" ] || export BORING_EVENT_SINK="$DOCTOR_EVENT_SINK_MODE"'
        printf 'exec "%s" "$@"\n' "$real"
    } >"$dest"
    chmod +x "$dest"
}

# install_host_cli <boring> [build-sha]: no sha means the binary reports no stamp.
install_host_cli() {
    boring_dir="$1"
    sha="${2:-}"
    write_host_cli "$boring_dir/drudge/target/release/drudge" "case \"\${1:-}\" in
  version) [ -z \"$sha\" ] || echo \"$sha\"; exit 0 ;;
  vector-check) echo \"backend=pgvector — 해당 없음 (boring.json does not ask for surreal)\"; exit 0 ;;
esac"
}

# install_old_host_cli <boring>: a binary from before the events/doctor-probe subcommands.
install_old_host_cli() {
    mkdir -p "$1/drudge/target/release"
    cat >"$1/drudge/target/release/drudge" <<'SH'
#!/bin/sh
case "${1:-}" in
  version) echo "unstamped"; exit 0 ;;
  vector-check) echo "backend=pgvector — 해당 없음"; exit 0 ;;
esac
echo "error: unrecognized subcommand '${1:-}'" >&2
exit 2
SH
    chmod +x "$1/drudge/target/release/drudge"
}
