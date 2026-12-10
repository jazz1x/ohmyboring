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

# write_host_cli <dest> <head-script-body>
write_host_cli() {
    dest="$1"
    head_body="$2"
    real="$(real_drudge)"
    mkdir -p "$(dirname "$dest")"
    write_fake_gh "$(dirname "$dest")/ghbin/gh"
    {
        printf '#!/bin/sh\n'
        printf 'PATH="%s/ghbin:$PATH"; export PATH\n' "$(cd "$(dirname "$dest")" && pwd)"
        printf '%s\n' "$head_body"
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
