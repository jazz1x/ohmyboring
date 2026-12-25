#!/bin/sh
# Diagnose the self-augmentation write-door. The distill SessionEnd hook runs async
# and logs failures to stderr, but a down stack or bad BORING_URL can still drop sessions.
# This surfaces that signal: a clear OK/✗ per dependency plus proof the write-door is
# actually firing (newest distilled note + newest SessionEnd hook marker).
#   make doctor   or   ./scripts/doctor.sh
#
# Mostly read-only: probes /health, provider/model shape, compose status, mtimes,
# and Codex queue/worker status. The marker-dir check writes and removes one
# owner-only sentinel file so strict readiness can prove queue state is writable,
# and the (a1b) SessionEnd probe writes and removes one scratch dir from mktemp.
# Default mode exits non-zero only when drudge is down; the other lines are advisory so the
# user sees the WHOLE picture in one run, not just the first failure. Use --strict for the
# release/briefing readiness gate: every failed dependency/check makes the command fail.
# --brief prints one short screen of where things are (heads, engine build/sync, container
# creation times, env names, enabled hermes jobs' newest result, latest trunk CI) and exits
# before any check runs — read-only, no sentinel, no doctor event (make status).
# POSIX sh (dash) has no pipefail → every check reports its own result explicitly.
set -u

# Defaults mirror the hook (distill-session.py): BORING_URL + the marker dir, so the diagnostic
# inspects exactly what the hook writes to. BORING_HOME defaults to the checkout this script
# lives in, so a clone outside ~/oh-my-boring needs no override.
BORING_URL="${BORING_URL:-http://127.0.0.1:7700}"
OLLAMA_HOST="${OLLAMA_HOST:-http://127.0.0.1:11434}"
BORING_HOME="${BORING_HOME:-$(cd "$(dirname "$0")/.." && pwd)}"
MARK_DIR="${HOME}/.cache/boring-distill"
# (d0b) How much of a container's log tail to read, and how many failures in it mean the process
# is looping rather than having had a bad minute.
#
# The tail, not a time window. `docker logs --since` returns nothing for these containers — not
# an error, an empty result, at every duration tried including 48h, while `--tail` returns the
# same lines fine. A check built on `--since` would have counted zero failures forever and read
# as health; that is how the loop below went unnoticed in the first place.
#
# Measured 2026-09-21 with the loop running: the last 200 lines held 46 failures in the looping
# container and 0 in both healthy ones.
LOG_TAIL_LINES="${BORING_LOG_TAIL_LINES:-200}"
LOG_FAILURE_MAX="${BORING_LOG_FAILURE_MAX:-20}"

# What the engine image and the host `cargo build` read; other drudge/ files cannot stale them.
DRUDGE_BUILD_INPUTS="drudge/Dockerfile drudge/rust-toolchain.toml drudge/Cargo.toml drudge/Cargo.lock drudge/build.rs drudge/src/"

# Unquoted on purpose: the list must split into separate pathspecs.
drudge_input_changes() {
    # shellcheck disable=SC2086
    git -C "$BORING_HOME" diff --name-only "$1" HEAD -- $DRUDGE_BUILD_INPUTS 2>/dev/null
}

# host.docker.internal resolves only inside containers; from the host it must be localhost,
# or this host-side reachability check fails even when Ollama is healthy. dash has no
# ${VAR/a/b} substitution, so rewrite via sed (same approach as scripts/ensure-ollama.sh).
OLLAMA_HOST=$(printf '%s' "$OLLAMA_HOST" | sed 's#host\.docker\.internal#localhost#')

# --fix mode: attempt safe auto-repair for mechanical problems, then re-run read-only.
FIX=0
STRICT=0
for arg in "$@"; do
    case "$arg" in
        --fix) FIX=1 ;;
        --strict) STRICT=1 ;;
        --brief) BRIEF=1 ;;
    esac
done

# A probe that cannot answer prints its reason, never an empty or zero value.
brief_summary() {
    trunk_ref="refs/heads/${BORING_TRUNK:-feat/migration-python}"
    heads="$(git -C "$BORING_HOME" ls-remote origin "$trunk_ref" refs/heads/main 2>/dev/null)"
    trunk="$(printf '%s\n' "$heads" | awk -v r="$trunk_ref" '$2==r {print substr($1,1,8)}')"
    main="$(printf '%s\n' "$heads" | awk '$2=="refs/heads/main" {print substr($1,1,8)}')"
    echo "heads   trunk ${trunk:-unavailable (git ls-remote)} · main ${main:-unavailable (git ls-remote)}"

    # Same build_sha read as the (a2b) drift check below.
    health="$(curl -sf -m5 "$BORING_URL/health" 2>/dev/null)"
    if [ -z "$health" ]; then
        echo "engine  unavailable ($BORING_URL/health did not answer)"
    else
        field() { printf '%s' "$health" | sed -n "s/.*\"$1\":\"\{0,1\}\([^\",}]*\).*/\1/p"; }
        echo "engine  build_sha $(field build_sha | cut -c1-8) · sync $(field sync) · corpus $(field corpus_count) · db_healthy $(field db_healthy)"
    fi

    for c in boring-drudge boring-agent; do
        line="$(docker inspect -f '{{.State.Status}} created {{.Created}}' "$c" 2>/dev/null)"
        printf '%-7s %s\n' "${c#boring-}" "${line:-unavailable (docker inspect $c)}"
    done

    # Names only — `cut` drops every value before it leaves the container.
    for c in boring-agent; do
        names="$(docker exec "$c" sh -c 'env | cut -d= -f1' 2>/dev/null)"
        if [ -z "$names" ]; then
            echo "env     $c unavailable (docker exec)"
            continue
        fi
        have=""; missing=""
        for n in OLLAMA_HOST BORING_CARD_ROOT BORING_DOOR_URL BORING_URL BORING_OWNER_TOKEN SECRETARY_OWNER_ID; do
            if printf '%s\n' "$names" | grep -qx "$n"; then have="$have $n"; else missing="$missing $n"; fi
        done
        echo "env     $c has:${have:- none} · missing:${missing:- none}"
    done

    # Enabled jobs only. As in the morning-card check below: the output dir is rotated, so the
    # newest file by name is the run; the result is the line in it, not the mtime.
    hermes_home="${BORING_HERMES_HOME:-$HOME/.hermes}"
    jobs="$(jq -r '(.jobs // .)[] | select(.enabled) | [.id, .name, (.last_status // "none")] | @tsv' \
        "$hermes_home/cron/jobs.json" 2>/dev/null)"
    [ -n "$jobs" ] || echo "cron    unavailable ($hermes_home/cron/jobs.json unreadable or jq missing)"
    printf '%s\n' "$jobs" | while IFS="$(printf '\t')" read -r id name status; do
        [ -n "$id" ] || continue
        newest="$(ls "$hermes_home/cron/output/$id" 2>/dev/null | sort | tail -1)"
        if [ -z "$newest" ]; then
            result="unavailable (no output file)"
        else
            # Card jobs print "ok exit=N" or "FAILED …"; other jobs print neither.
            result="$(grep -m1 -oE 'ok exit=[0-9]+|FAILED.{0,60}' "$hermes_home/cron/output/$id/$newest" 2>/dev/null)"
            result="${newest%.md} ${result:-(no ok/FAILED line)}"
        fi
        printf 'cron    %-20s %s · %s\n' "$name" "$status" "$result"
    done

    ci="$(cd "$BORING_HOME" && gh run list --branch "${trunk_ref#refs/heads/}" --limit 1 \
        --json databaseId,headSha,status,conclusion \
        -q '.[0] | "\(.databaseId) \(.headSha[0:8]) \(.status) \(.conclusion)"' 2>/dev/null)"
    echo "ci      ${ci:-unavailable (gh run list)}"
}
if [ "${BRIEF:-0}" -eq 1 ]; then
    brief_summary
    exit 0
fi
# Shared /health readiness judge (db_healthy), so every gate asks the same question.
DOCTOR_LIB_DIR="$(cd "$(dirname "$0")/lib" && pwd)"
# shellcheck source=lib/drudge_health_readiness.sh
. "$DOCTOR_LIB_DIR/drudge_health_readiness.sh"

doctor_run_id="doctor-$(date +%Y%m%dT%H%M%S)-$$"
doctor_started_at="$(date +%s)"

# Track which checks failed so --fix knows what to repair.
failed_env=0
failed_hooks=0
failed_hookprobe=0
failed_engine=0
failed_ollama=0
failed_containers=0
looping_services=""   # services whose log tail is mostly failures; --fix restarts these alone
failed_note=0
failed_marker=0
failed_midpoint=0
failed_codex=0
failed_resolution=0
failed_freshness=0
failed_maintenance=0
failed_card=0
failed_eventlog=0
failed_graph=0
failed_queue=0        # (d7a)–(d7c): stalls to be fixed by a person; --fix repairs none of them
failed_cron=0
failed_shared=0
failed_wiring=0       # (d5b2) the card/memory wiring could not be read; --fix cannot make it readable

ok()   { echo "✓ $1"; }
bad()  { echo "✗ $1"; }
# Non-fatal: something worth acting on that does not mean the write door is shut.
warn() { echo "! $1"; }

# The host CLI answers the event probes and the pieces that used to be inline Python (events,
# doctor-probe). No binary, or one that predates them, means every one of those checks cannot
# measure: that is said once, here, and each blocked check raises its own flag.
DRUDGE_BIN="$BORING_HOME/drudge/target/release/drudge"
drudge_why=""
if [ ! -x "$DRUDGE_BIN" ]; then
    drudge_why="host CLI not built: cargo build --release --manifest-path $BORING_HOME/drudge/Cargo.toml ($DRUDGE_BIN is missing)"
elif ! "$DRUDGE_BIN" events --help >/dev/null 2>&1 || ! "$DRUDGE_BIN" doctor-probe --help >/dev/null 2>&1; then
    drudge_why="host CLI too old: $DRUDGE_BIN has no events/doctor-probe subcommand — cargo build --release --manifest-path $BORING_HOME/drudge/Cargo.toml"
fi
drudge_noted=0
# Prints the reason once per run; every caller then sets its own failed_* flag.
note_no_drudge() {
    [ "$drudge_noted" -eq 1 ] && return 0
    drudge_noted=1
    bad "cannot measure the event, hook, card and job probes — $drudge_why"
}

log_doctor_event() {
    status="$1"
    event_name="doctor"
    [ "$STRICT" -eq 1 ] && event_name="readiness"
    duration_s="$(($(date +%s) - doctor_started_at))"
    if [ -z "$drudge_why" ]; then
        if ! "$DRUDGE_BIN" events record doctor "$event_name" "$status" \
            --field "run_id=$doctor_run_id" \
            --field "strict=$STRICT" \
            --field "duration_s=$duration_s" \
            --field "failed_env=$failed_env" \
            --field "failed_hooks=$failed_hooks" \
            --field "failed_hookprobe=$failed_hookprobe" \
            --field "failed_engine=$failed_engine" \
            --field "failed_ollama=$failed_ollama" \
            --field "failed_containers=$failed_containers" \
            --field "failed_note=$failed_note" \
            --field "failed_marker=$failed_marker" \
            --field "failed_codex=$failed_codex" \
            --field "failed_resolution=$failed_resolution" \
            --field "failed_freshness=$failed_freshness" \
            --field "failed_midpoint=$failed_midpoint" \
            --field "failed_maintenance=$failed_maintenance" \
            --field "failed_card=$failed_card" \
            --field "failed_eventlog=$failed_eventlog" \
            --field "failed_graph=$failed_graph" \
            --field "failed_queue=$failed_queue" \
            --field "failed_cron=$failed_cron" \
            --field "failed_shared=$failed_shared" \
            --field "failed_wiring=$failed_wiring" \
            --field "drudge_down=$drudge_down"; then
            echo "⚠ doctor event log write failed" >&2
        fi
    else
        echo "⚠ doctor event log write failed — $drudge_why" >&2
    fi
}

# Safe auto-repair helpers. Dangerous ops (reset/restore) are intentionally absent.
fix_env() {
    echo "  → fixing .env permissions: chmod 600 $BORING_HOME/.env"
    chmod 600 "$BORING_HOME/.env"
}

fix_hooks() {
    echo "  → fixing agent hooks: uv run --locked --project "$BORING_HOME" python $BORING_HOME/agents/shared/agent_wiring.py --install --boring-home $BORING_HOME"
    uv run --locked --project "$BORING_HOME" python "$BORING_HOME/agents/shared/agent_wiring.py" --install --boring-home "$BORING_HOME"
}

fix_engine() {
    echo "  → fixing engine: make up in $BORING_HOME"
    (cd "$BORING_HOME" && make up >/tmp/omb-doctor-fix-engine.log 2>&1)
}

fix_ollama() {
    echo "  → fixing Ollama: $BORING_HOME/scripts/ensure-ollama.sh"
    "$BORING_HOME/scripts/ensure-ollama.sh"
}

fix_containers() {
    # A service looping inside a container that reports Up is restarted on its own. Bouncing the
    # whole stack for it would drop the engine — and with it every hook that fires while it is
    # down — to cure a Slack socket. The loop seen 2026-09-21 was exactly that: hermes' Slack
    # adapter reconnecting on a client session it had already closed, forever, while the engine
    # beside it was healthy.
    if [ -n "${looping_services:-}" ]; then
        for svc in $looping_services; do
            echo "  → restarting $svc: it was looping inside while reporting Up"
            (cd "$BORING_HOME" && "$docker_bin" compose restart "$svc" >>/tmp/omb-doctor-fix-containers.log 2>&1)
        done
        return 0
    fi
    echo "  → fixing containers: make down && make up in $BORING_HOME"
    (cd "$BORING_HOME" && make down >/tmp/omb-doctor-fix-containers.log 2>&1 && make up >>/tmp/omb-doctor-fix-containers.log 2>&1)
}

# Human-readable mtime of a file, portable across GNU coreutils and BSD/macOS stat.
# Display only (no epoch math), so neither `date -d @` (GNU) nor `date -r` (BSD) is needed.
mtime_human() {
    stat -c '%y' "$1" 2>/dev/null && return 0   # GNU coreutils
    stat -f '%Sm' "$1" 2>/dev/null && return 0  # BSD / macOS
    echo "unknown"
}

# Newest file matching a glob, or empty. `ls -t` (POSIX) avoids non-portable find -printf;
# the glob is passed unquoted so the shell expands it.
newest() {
    # shellcheck disable=SC2086
    ls -t $1 2>/dev/null | head -n 1
}

# Last-written note, by id rather than by mtime. The scheduler rewrites `relates_to` into notes
# that already exist (`graph→obsidian: updated 8 wiki relates_to`), so mtime says a note was
# touched, not that a session was distilled: on 2026-09-15 the newest mtime was wiki-0120, an old
# note, while the write door had not opened since 09-12. Ids only ever go up, and only a
# distillation mints one. Sort on the number after the last "wiki-": a text sort put wiki-9999
# after wiki-10000. Reads paths on stdin: the vault passed the argument limit at 19,280 notes, so
# the listing comes from find and never travels as arguments.
newest_minted() {
    awk -F'wiki-' '{ print $NF "\t" $0 }' | sort -n | tail -n 1 | cut -f 2-
}

days_since() {
    then_epoch=$(mtime_epoch "$1") || return 1
    [ -n "$then_epoch" ] || return 1
    echo $(( ( $(date +%s) - then_epoch ) / 86400 ))
}

# Reads a newest-first listing of the marker dir on stdin, for the same argument limit as above.
newest_session_marker() {
    awk -v dir="$MARK_DIR" '/\.ts$/ && !/^codex-/ { print dir "/" $0; exit }'
}

mtime_epoch() {
    stat -c '%Y' "$1" 2>/dev/null && return 0   # GNU coreutils
    stat -f '%m' "$1" 2>/dev/null && return 0   # BSD / macOS
    echo 0
}

int_seconds() {
    raw="$1"
    case "$raw" in
      ''|*[!0-9]*)
        return 1
        ;;
    esac
    if [ "$raw" -gt 0 ] 2>/dev/null; then
        printf '%s\n' "$raw"
        return 0
    fi
    return 1
}

is_ignored_marker() {
    marker_name="${1##*/}"
    case "$marker_name" in
      codex-rollout-*) return 0 ;;
    esac
    return 1
}

resolve_docker() {
    if [ -n "${DOCKER_BIN:-}" ] && [ -x "$DOCKER_BIN" ]; then
        printf '%s\n' "$DOCKER_BIN"
        return 0
    fi
    if command -v docker >/dev/null 2>&1; then
        command -v docker
        return 0
    fi
    for candidate in /opt/homebrew/bin/docker /usr/local/bin/docker /Applications/Docker.app/Contents/Resources/bin/docker; do
        if [ -x "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    return 1
}

drudge_down=0

# (a0) .env permissions — secrets live here.
if [ -f "$BORING_HOME/.env" ]; then
    perms=$(stat -c '%a' "$BORING_HOME/.env" 2>/dev/null || stat -f '%Lp' "$BORING_HOME/.env" 2>/dev/null)
    case "$perms" in
      600) ok ".env permissions are $perms" ;;
      *) bad ".env permissions are $perms — should be 600 (run: chmod 600 $BORING_HOME/.env)"; failed_env=1 ;;
    esac
fi

# (a1) Claude Code hooks — the async write-door into ~/.claude/settings.json.
settings="${DOCTOR_CLAUDE_SETTINGS:-$HOME/.claude/settings.json}"
if [ -f "$settings" ]; then
    # Match on `hooks/<script>.py`, not on a full path. install.sh may register the tilde
    # form (`~/oh-my-boring/hooks/...`), which the shell expands at run time but which a
    # literal grep for the expanded path never matches — the hooks fire while doctor calls
    # them missing. A false ✗ here is worse than no check: it teaches the reader to skip
    # doctor, and this one shipped that way while both hooks were working.
    # Deliberately not anchored on the install directory name either: it is `oh-my-boring`
    # on this host, a symlink target elsewhere, and `boring` in the doctor test fixture.
    # recall is registered as `<home>/drudge/target/release/drudge hook recall`; the Python script
    # form is what installs made before the port left behind, and it still runs.
    # A path in quotes closes them between `drudge` and `hook` (in the file as `\"`), so up to two
    # non-word characters may sit there.
    if grep -qE 'hooks/distill-session\.py|drudge[^[:alnum:][:space:]]{0,2}[[:space:]]+hook[[:space:]]+distill' "$settings" && grep -qE 'hooks/recall\.py|drudge[^[:alnum:][:space:]]{0,2}[[:space:]]+hook[[:space:]]+recall' "$settings"; then
        ok "Claude Code hooks wired in $settings"
        # A registered `drudge hook` whose binary is missing exits 127 on every prompt while the
        # registration still reads as wired — so the registered binary itself has to run.
        # The path is read whole in three spellings, as the JSON file holds them: bare, in single
        # quotes, and in double quotes (`\"…\"` in the file). A quoted path may hold spaces, so the
        # list goes through `read` one line a path (word splitting cut `'/p/drudge'` to `'/p/drudge`).
        sq="'"
        reg_re="(\\\\\"[^\"\\\\]*/drudge\\\\\"|${sq}[^${sq}]*/drudge${sq}|[^\" ${sq}\\\\]*/drudge)[[:space:]]+hook (recall|rules|distill|session-start)"
        registered_list=$(grep -oE "$reg_re" "$settings" | sed -E -e 's/^\\"(.*)\\"[[:space:]]+hook .*$/\1/' -e "s/^${sq}(.*)${sq}[[:space:]]+hook .*\$/\\1/" -e 's/[[:space:]]+hook (recall|rules|distill|session-start)$//' | sort -u)
        while IFS= read -r registered; do
            [ -n "$registered" ] || continue
            drudge_hook_bin="$registered"
            case "$drudge_hook_bin" in "~/"*) drudge_hook_bin="$HOME/${drudge_hook_bin#\~/}" ;; esac
            if [ ! -x "$drudge_hook_bin" ]; then
                bad "registered hook binary $registered is missing or not executable — every prompt runs it and gets exit 127 (build: cargo build --release --manifest-path \"$BORING_HOME/drudge/Cargo.toml\")"
                failed_hooks=1
            fi
        done <<EOF
$registered_list
EOF
    else
        bad "Claude Code hooks missing in $settings — run install.sh"; failed_hooks=1
    fi
else
    bad "Claude Code settings not found at $settings — run install.sh"; failed_hooks=1
fi

# (a1b) The SessionEnd command must deliver its stdin to the script it runs: a command
# backgrounded with `&` reads /dev/null, and that is how this hook ran for months on no payload.
hook_cmd=""
probe_rc=0
if [ -z "$drudge_why" ]; then
    hook_cmd=$("$DRUDGE_BIN" doctor-probe session-end-command "$settings" 2>/dev/null)
    probe_rc=$?
fi
if [ -n "$drudge_why" ]; then
    note_no_drudge
    failed_hookprobe=1
elif [ "$probe_rc" -eq 2 ]; then
    bad "Claude Code settings unreadable at $settings — cannot prove the SessionEnd hook receives its payload"
    failed_hookprobe=1
elif [ "$probe_rc" -gt 2 ]; then
    bad "cannot measure the SessionEnd hook — drudge doctor-probe session-end-command exited $probe_rc"
    failed_hookprobe=1
elif [ "$probe_rc" -ne 0 ]; then
    bad "no SessionEnd command running distill-session.py in $settings — the write-door hook is not registered"
    failed_hookprobe=1
else
    # Swap the distill script itself for a sentinel, by path token, so the probe runs the
    # registered command's own plumbing (mktemp, cat, nohup, &, redirects) while the real
    # hook — which would distill into the vault — can never run regardless of how the path
    # is spelled (~ form or absolute). Relying on ~ expansion alone would execute the real
    # script for an absolute-path registration.
    # A `drudge hook distill` registration has no script to swap: its executable is swapped for a
    # POSIX-sh sentinel instead, so no Python runs for it, and the binary it names is asked
    # whether it knows the hook at all — a build from before the port answers exit 2 to every
    # session end while the registration still reads as wired.
    sandbox=$(mktemp -d)
    sentinel="$sandbox/sentinel.py"
    sh_sentinel="$sandbox/sentinel.sh"
    mkdir -p "$sandbox/.cache/boring-distill"
    cat > "$sentinel" <<PY
import sys
with open("$sandbox/payload.seen", "wb") as fh:
    fh.write(sys.stdin.buffer.read())
PY
    printf '#!/bin/sh\ncat > "%s/payload.seen"\n' "$sandbox" > "$sh_sentinel"
    chmod +x "$sh_sentinel"
    printf '%s' '{"session_id":"doctor-probe","hook_event_name":"SessionEnd"}' > "$sandbox/expected.json"
    probe_known=1
    distill_target="distill-session.py"
    if printf '%s' "$hook_cmd" | grep -qE "/drudge[\"']?[[:space:]]+hook[[:space:]]+distill"; then
        distill_target="drudge hook distill"
        # A path in quotes may hold spaces, so it is read between its quotes first.
        distill_bin=$(printf '%s' "$hook_cmd" | sed -nE "s/.*[\"']([^\"']*\/drudge)[\"'][[:space:]]+hook[[:space:]]+distill.*/\1/p" | head -1)
        [ -n "$distill_bin" ] || distill_bin=$(printf '%s' "$hook_cmd" | grep -oE "[^ \"']*/drudge[[:space:]]+hook[[:space:]]+distill" | head -1 | sed -E 's/[[:space:]]+hook[[:space:]]+distill$//')
        case "$distill_bin" in "~/"*) distill_bin="$HOME/${distill_bin#\~/}" ;; esac
        if ! "$distill_bin" hook distill --help </dev/null >/dev/null 2>&1; then
            bad "registered binary $distill_bin does not know \`hook distill\` (built before the port, or missing) — every session end exits non-zero and nothing is distilled (build: cargo build --release --manifest-path \"$BORING_HOME/drudge/Cargo.toml\")"
            failed_hookprobe=1
            probe_known=0
        fi
    fi
    if [ "$probe_known" -eq 1 ]; then
        # Every occurrence, not the first: a command that names the script twice would otherwise
        # keep one live invocation of the real distiller.
        probe_cmd=$(printf '%s' "$hook_cmd" \
            | sed -E "s|[\"'][^\"']*/drudge[\"'][[:space:]]+hook[[:space:]]+distill|$sh_sentinel|g" \
            | sed -E "s|[^ \"']*/drudge[[:space:]]+hook[[:space:]]+distill|$sh_sentinel|g" \
            | sed "s|[^ \"']*distill-session\.py|$sentinel|g")
        printf '%s' '{"session_id":"doctor-probe","hook_event_name":"SessionEnd"}' \
            | HOME="$sandbox" sh -c "$probe_cmd" >/dev/null 2>&1
        for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
            cmp -s "$sandbox/expected.json" "$sandbox/payload.seen" && break
            sleep 0.1
        done
        if cmp -s "$sandbox/expected.json" "$sandbox/payload.seen"; then
            ok "SessionEnd hook delivers its stdin to $distill_target (sandbox probe reached the script)"
        else
            bad "SessionEnd hook drops its stdin — the command backgrounded with & reads /dev/null, so $distill_target never receives a payload"
            failed_hookprobe=1
        fi
    fi
    rm -rf "$sandbox"
fi

# (a2) engine /health — the deterministic write gate the hook POSTs `remember` to.
# 200 only proves the engine answers; db_healthy proves it can still write. During the
# 2026-07-25 outage every write failed for days while /health kept returning 200.
if [ "$(curl -s -o /dev/null -w '%{http_code}' -m5 "$BORING_URL/health" 2>/dev/null)" = "200" ]; then
    if check_drudge_db_healthy "$BORING_URL"; then
        ok "engine /health 200 ($BORING_URL) — write door reachable"
        # (a2b) deploy drift — merging is not deploying. On 2026-08-14 ten merged PRs were
        # not running: the image predated them and nobody noticed for two days. Compare what
        # the container says it was built from against the checkout, by sha and not by
        # timestamp — a timestamp answers "when", never "what", and gets timezones wrong.
        running_sha="$(curl -sf -m5 "$BORING_URL/health" 2>/dev/null \
            | sed -n 's/.*"build_sha":"\([0-9a-f]*\)".*/\1/p')"
        head_sha="$(git -C "$BORING_HOME" rev-parse HEAD 2>/dev/null || true)"
        if [ -z "$running_sha" ]; then
            warn "engine reports no build_sha — image predates the stamp, or was built without it. Rebuild with 'make build' to make drift detectable."
        elif [ -z "$head_sha" ]; then
            warn "cannot read HEAD at $BORING_HOME — drift not checked (engine is running ${running_sha%%????????*}…)"
        elif [ "$running_sha" = "$head_sha" ]; then
            ok "engine runs the checked-out commit ($(printf '%.8s' "$running_sha"))"
        elif [ -z "$(drudge_input_changes "$running_sha")" ] \
             && git -C "$BORING_HOME" cat-file -e "$running_sha^{commit}" 2>/dev/null; then
            # An unknown sha (cat-file -e) falls through to the failure below, never to ok.
            ok "engine matches the checkout for drudge/ (image $(printf '%.8s' "$running_sha"), HEAD $(printf '%.8s' "$head_sha"); later commits touch no Rust)"
        else
            # Was a warning until 2026-08-25, and the warning did not work: #221 shipped the
            # only instrument that can measure injection precision, sat merged-but-not-running,
            # and collected zero labels while readiness stayed green. A gate that reports the
            # product is stale without failing teaches the reader to scroll past it. Readiness
            # answers "can I trust tomorrow's briefing" — an engine running older code than the
            # checkout cannot be trusted to, so this is a failure, not a note.
            bad "DEPLOY DRIFT — engine runs $(printf '%.8s' "$running_sha"), checkout is at $(printf '%.8s' "$head_sha"). Merged work is not live until 'make build' + restart."
            failed_engine=1
        fi

        # (a2b2) the host CLI binary. `make build` builds the image; the binary that
        # `schedule-maintenance.sh` runs daily for code-sync is a separate artifact that only
        # `cargo build --release` refreshes, and the drift check above asks the engine — so a
        # stale host binary ran old logic against live data with every gate green. Checked only
        # when it exists: a wiki-first install never builds it.
        host_cli="$BORING_HOME/drudge/target/release/drudge"
        if [ -x "$host_cli" ] && [ -n "$head_sha" ]; then
            host_sha="$("$host_cli" version 2>/dev/null | tail -1)"
            case "$host_sha" in
                "$head_sha") ok "host CLI built from the checked-out commit ($(printf '%.8s' "$host_sha"))" ;;
                unstamped|"") warn "host CLI reports no build stamp — rebuild with 'cargo build --release' to make its drift detectable" ;;
                *)
                    # Same inputs and same unknown-sha rule as the image check above.
                    if [ -z "$(drudge_input_changes "$host_sha")" ] \
                       && git -C "$BORING_HOME" cat-file -e "$host_sha^{commit}" 2>/dev/null; then
                        ok "host CLI matches the checkout for drudge/ (binary $(printf '%.8s' "$host_sha"), HEAD $(printf '%.8s' "$head_sha"); later commits touch no Rust)"
                    else
                        bad "HOST CLI DRIFT — $host_cli was built from $(printf '%.8s' "$host_sha"), checkout is at $(printf '%.8s' "$head_sha"). Daily code-sync runs that older binary."
                        failed_engine=1
                    fi
                    ;;
            esac
        fi

        # (a2c) config the running binary cannot read. boring.json is bind-mounted, so an edit is
        # visible to the container immediately but is only *parsed* at startup — a config written
        # for a newer binary sits harmless until something restarts the engine, and then it is a
        # crash loop under `restart: unless-stopped`. That is not hypothetical: adding python and
        # shell code_index sources before the binary that understood them was deployed took the
        # engine down on 2026-08-25, days after the edit. Ask the running binary to parse what is
        # on disk now, while it is still up and can be asked.
        if [ -n "${DOCTOR_COMPOSE:-$(command -v docker)}" ] && [ "${BORING_SKIP_CONFIG_PROBE:-0}" != 1 ]; then
            # One run, output and exit together. `main` returns anyhow::Result, so a config load
            # failure prints `Error: <context>` where every context in BoringConfig::load
            # (drudge/src/config.rs:439,503,509,535) names boring.json. `[config] warning:` lines
            # print on success too, so they say nothing about why a run failed.
            audit_out="$(docker compose exec -T boring-drudge drudge audit 2>&1)"; audit_rc=$?
            if [ "$audit_rc" -eq 0 ]; then
                ok "running engine can parse the config on disk"
            elif printf '%s\n' "$audit_out" | grep -q '^Error: .*boring\.json'; then
                config_err="$(printf '%s\n' "$audit_out" | head -2 | tr '\n' ' ')"
                bad "the running engine CANNOT parse boring.json — the next restart will crash-loop, not start: $config_err"
                failed_engine=1
            else
                audit_err="$(printf '%s\n' "$audit_out" | grep -v '^\[config\] warning:' | head -3 | tr '\n' ' ')"
                bad "drudge audit failed for a reason other than parsing (exit $audit_rc) — config parse not measured: $audit_err"
                failed_engine=1
            fi
        fi
    else
        bad "engine /health 200 but postgres is degraded ($BORING_URL) — distilled sessions are being DROPPED"; failed_engine=1
        drudge_down=1
    fi
else
    bad "engine /health unreachable ($BORING_URL) — distilled sessions are being DROPPED"; failed_engine=1
    drudge_down=1
fi

# (b) LLM/provider contract — the model that generates notes and the embedding shape
# used by vector mode. This delegates to the SSOT verifier so readiness cannot drift
# into a weaker endpoint-only check.
BORING="${BORING_CONFIG:-$BORING_HOME/boring.json}"
VERIFY_LLM="$BORING_HOME/scripts/verify-llm.sh"
if [ -x "$VERIFY_LLM" ]; then
    verify_out=$(BORING_HOME="$BORING_HOME" BORING_CONFIG="$BORING" "$VERIFY_LLM" 2>&1)
    verify_rc=$?
    if [ "$verify_rc" -eq 0 ]; then
        ok "LLM provider/model/embed contract verified"
    else
        bad "LLM provider/model/embed contract failed — run: make verify-llm"
        failed_ollama=1
    fi
    printf '%s\n' "$verify_out" | while IFS= read -r line; do
        [ -n "$line" ] && echo "    $line"
    done
else
    bad "verify-llm not found/executable at $VERIFY_LLM"; failed_ollama=1
fi

# (c) Container status — surface crash-loops the HTTP probes alone would miss.
if docker_bin="$(resolve_docker)"; then
    compose_label="$docker_bin compose"
    if "$docker_bin" compose version >/dev/null 2>&1; then
        ps=$(cd "$BORING_HOME" 2>/dev/null && "$docker_bin" compose ps --format '{{.Name}} {{.Status}}' 2>/dev/null)
    elif command -v docker-compose >/dev/null 2>&1; then
        compose_label="docker-compose"
        ps=$(cd "$BORING_HOME" 2>/dev/null && docker-compose ps --format '{{.Name}} {{.Status}}' 2>/dev/null)
    else
        ps=""
        bad "docker found at $docker_bin but Docker Compose is unavailable"; failed_containers=1
    fi
    if [ -n "$ps" ]; then
        ok "containers ($compose_label ps in $BORING_HOME):"
        printf '%s\n' "$ps" | sed 's/^/    /'
        if printf '%s\n' "$ps" | grep -qi 'restarting'; then
            bad "a container is RESTARTING (crash-loop) — check 'make logs'"; failed_containers=1
        fi
        # (d0b) A container that never restarts can still be broken. `boring-agent` spent ten days
        # reporting `Up` while its Slack socket failed 267,201 times inside it — the process stayed
        # alive, so the RESTARTING check above saw nothing, and nothing else looked at the logs.
        #
        # Rate, not presence: one traceback is a bad minute, a wall of them is a loop. The observed
        # loop ran ~18 failures a minute (267,201 over ten days); a healthy window here is 0. The
        # threshold sits between those, far enough below the loop to catch it early and far enough
        # above a single error to stay quiet.
        #
        # An unreadable log is reported as unreadable. Counting zero lines from a command that
        # failed would report a crash-looping container as healthy, which is the failure this
        # check exists to end.
        for svc in boring-agent boring-drudge; do
            if ! logs=$("$docker_bin" logs "$svc" --tail "$LOG_TAIL_LINES" 2>&1) || [ -z "$logs" ]; then
                warn "container log for $svc unreadable — failure rate not measured (this is not zero failures)"
                continue
            fi
            n=$(printf '%s\n' "$logs" | grep -Eci 'Traceback|RuntimeError|Failed to connect|panicked|FATAL' || true)
            if [ "${n:-0}" -ge "$LOG_FAILURE_MAX" ]; then
                bad "$svc: $n of its last $LOG_TAIL_LINES log lines are failures while the container reports Up — it is looping inside (make heal restarts it)"
                failed_containers=1
                looping_services="$looping_services $svc"
            fi
        done
    else
        bad "no compose containers found in $BORING_HOME (stack not started? set BORING_HOME?)"; failed_containers=1
    fi
else
    bad "docker not found — can't inspect container status (set DOCKER_BIN or install Docker CLI)"; failed_containers=1
fi

# (c2) the read-only door at 127.0.0.1:7710. Optional until consumers switch (P1-e) —
# a missing door is "not switched yet", not a failure, so absence warns and only a
# running-but-wrong door fails.
door_url="${DOOR_URL:-http://127.0.0.1:7710}"
door_code="$(curl -s -o /dev/null -w '%{http_code}' -m3 "$door_url/health" 2>/dev/null || true)"
case "$door_code" in
    200)
        door_body="$(curl -sf -m3 "$door_url/health" 2>/dev/null || true)"
        engine_body="$(curl -sf -m5 "$BORING_URL/health" 2>/dev/null || true)"
        if [ "$door_body" = "$engine_body" ] && [ -n "$door_body" ]; then
            ok "door /health 200 ($door_url) — same body as engine"
        else
            bad "door /health 200 ($door_url) but body differs from engine — the door is not serving the engine it proxies"; failed_containers=1
        fi
        ;;
    000|"")
        warn "door not running (optional until consumers switch)"
        ;;
    *)
        bad "door /health answered $door_code ($door_url) — expected 200"; failed_containers=1
        ;;
esac

# (d1) Newest distilled note — proof the write door produced output. The hook writes notes
# as vault/wiki/wiki-*.md, so the newest mtime is the last successful distillation.
note=""
if note_listing=$(find "$BORING_HOME/vault/wiki" -maxdepth 1 -name 'wiki-*.md' 2>&1); then
    note=$(printf '%s\n' "$note_listing" | newest_minted)
    if [ -n "$note" ]; then
        ok "newest distilled note: $(mtime_human "$note") ($(days_since "$note") days ago)"
        echo "    $note"
    else
        bad "no distilled notes in $BORING_HOME/vault/wiki/ — nothing written yet"; failed_note=1
    fi
else
    bad "cannot measure newest note — $note_listing"; failed_note=1
fi

# (d2) Newest SessionEnd hook marker — proof the hook itself fired (it stamps MARK_DIR after
# a successful remember). A fresh note but a stale marker (or vice-versa) localizes the break.
no_hook_markers="no Claude hook markers in $MARK_DIR — the SessionEnd hook has not fired (installed in ~/.claude/settings.json?)"
if [ ! -d "$MARK_DIR" ]; then
    bad "$no_hook_markers"; failed_marker=1
elif mark_listing=$(ls -t "$MARK_DIR" 2>&1); then
    mark=$(printf '%s\n' "$mark_listing" | newest_session_marker)
    if [ -n "$mark" ]; then
        ok "newest Claude SessionEnd hook marker: $(mtime_human "$mark") ($(days_since "$mark") days ago)"
        echo "    $mark"
    else
        bad "$no_hook_markers"; failed_marker=1
    fi
else
    bad "cannot measure newest hook marker — $mark_listing"; failed_marker=1
fi

# (d2b) Marker dir and stale marker health — proof the queue can still progress.
if mkdir -p "$MARK_DIR" 2>/dev/null; then
    marker_probe="$MARK_DIR/.doctor-write-test.$$"
    if (umask 077; : > "$marker_probe") 2>/dev/null; then
        rm -f "$marker_probe"
        marker_writable=1
    else
        marker_writable=0
    fi
else
    marker_writable=0
fi

# The marker TTLs come from the engine binary's reading of boring.json `collect` (env
# INGEST_/COLLECT_*_TTL already folded in); an unreadable boring.json leaves the value empty and
# the check below goes red.
collect_ttl() {
    BORING_HOME="$BORING_HOME" "$DRUDGE_BIN" doctor-probe collect-ttl "$1"
}
if [ -n "$drudge_why" ] && [ -z "${BORING_READINESS_PENDING_TTL:-}" ]; then
    note_no_drudge
    failed_marker=1
    pending_ttl=0
    retry_ttl=0
else
    pending_ttl_raw="${BORING_READINESS_PENDING_TTL:-$(collect_ttl pending)}"
    if pending_ttl="$(int_seconds "$pending_ttl_raw")"; then
        :
    else
        pending_ttl=0
        bad "invalid pending marker TTL '$pending_ttl_raw' — set BORING_READINESS_PENDING_TTL or INGEST_PENDING_TTL to a positive integer second count"
        failed_marker=1
    fi
    retry_ttl_raw="${BORING_READINESS_RETRY_TTL:-${BORING_READINESS_PENDING_TTL:-$(collect_ttl retry)}}"
    if retry_ttl="$(int_seconds "$retry_ttl_raw")"; then
        :
    else
        retry_ttl=0
        bad "invalid retry marker TTL '$retry_ttl_raw' — set BORING_READINESS_RETRY_TTL or INGEST_RETRY_TTL to a positive integer second count"
        failed_marker=1
    fi
fi
now_s="$(date +%s)"
stale_pending=0
stale_retry=0
dead_letter=0
# Reviewed losses (session id <TAB> note ref): a dead marker listed here is informational.
known_losses_file="${DOCTOR_KNOWN_LOSSES:-$BORING_HOME/data/local/known-losses.tsv}"
known_losses_readable=1
[ -r "$known_losses_file" ] || known_losses_readable=0
dead_seen=0
known_losses=0
known_refs=""

for marker_file in "$MARK_DIR"/*.pending; do
    [ -e "$marker_file" ] || continue
    is_ignored_marker "$marker_file" && continue
    marker_age=$((now_s - $(mtime_epoch "$marker_file")))
    [ "$marker_age" -lt 0 ] && marker_age=0
    if [ "$pending_ttl" -gt 0 ] && [ "$marker_age" -gt "$pending_ttl" ]; then
        stale_pending=$((stale_pending + 1))
    fi
done
for marker_file in "$MARK_DIR"/*.retry; do
    [ -e "$marker_file" ] || continue
    is_ignored_marker "$marker_file" && continue
    marker_age=$((now_s - $(mtime_epoch "$marker_file")))
    [ "$marker_age" -lt 0 ] && marker_age=0
    if [ "$retry_ttl" -gt 0 ] && [ "$marker_age" -gt "$retry_ttl" ]; then
        stale_retry=$((stale_retry + 1))
    fi
done
for marker_file in "$MARK_DIR"/*.dead "$MARK_DIR"/*.dead-letter; do
    [ -e "$marker_file" ] || continue
    is_ignored_marker "$marker_file" && continue
    dead_name="${marker_file##*/}"
    dead_id="${dead_name%.dead-letter}"
    dead_id="${dead_id%.dead}"
    dead_seen=$((dead_seen + 1))
    dead_ref=""
    if [ "$known_losses_readable" -eq 1 ]; then
        dead_ref=$(awk -F'\t' -v id="$dead_id" '$1 == id { print $2; exit }' "$known_losses_file")
    fi
    if [ -n "$dead_ref" ]; then
        known_losses=$((known_losses + 1))
        known_refs="${known_refs:+$known_refs, }$dead_ref"
        continue
    fi
    dead_letter=$((dead_letter + 1))
done

echo "marker_health writable=$marker_writable stale_pending=$stale_pending stale_retry=$stale_retry dead_letter=$dead_letter pending_ttl_s=$pending_ttl retry_ttl_s=$retry_ttl dir=$MARK_DIR"
if [ "$known_losses" -gt 0 ]; then
    echo "    known losses $known_losses ($known_refs)"
fi
if [ "$marker_writable" -ne 1 ]; then
    bad "marker dir is not writable — autonomous ingest cannot persist queue state"; failed_marker=1
fi
if [ "$dead_seen" -gt 0 ] && [ "$known_losses_readable" -eq 0 ]; then
    bad "known-losses list missing — cannot measure dead markers against reviewed losses ($known_losses_file)"; failed_marker=1
fi
if [ "$stale_pending" -gt 0 ] || [ "$stale_retry" -gt 0 ] || [ "$dead_letter" -gt 0 ]; then
    bad "marker health failed — stale pending/retry or dead-letter markers need attention"; failed_marker=1
fi

# (d3) Codex worker/queue status — Codex has no SessionEnd hook, so the write-door
# is a hermes cron worker scanning ~/.codex/sessions. Keep the collector status as
# an internal read-only probe and expose it here with the rest of doctor. The host CLI
# answers it (`drudge collect codex --status`); no binary, or one that predates `collect`,
# is "cannot measure", never a silent skip.
codex_args="--status"
[ "$STRICT" -eq 1 ] && codex_args="--status --strict"
if [ -n "$drudge_why" ]; then
    note_no_drudge; failed_codex=1
else
    # Say what failed: "too old" is only the one answer a CLI that does not know `collect` gives.
    codex_help="$("$DRUDGE_BIN" collect codex --help 2>&1)"; codex_help_rc=$?
    codex_help_line="$(printf '%s' "$codex_help" | head -n 1)"
    if [ "$codex_help_rc" -eq 0 ]; then
        ok "Codex session ingestion status:"
        if BORING_HOME="$BORING_HOME" BORING_VAULT_DIR="${BORING_VAULT_DIR:-$BORING_HOME/vault}" "$DRUDGE_BIN" collect codex $codex_args; then
            :
        else
            bad "Codex session ingestion status failed"; failed_codex=1
        fi
    elif printf '%s' "$codex_help" | grep -qiE 'unrecognized subcommand|unknown subcommand|invalid subcommand'; then
        bad "cannot measure Codex session ingestion — host CLI too old: $DRUDGE_BIN has no collect subcommand — cargo build --release --manifest-path $BORING_HOME/drudge/Cargo.toml"; failed_codex=1
    elif [ ! -x "$DRUDGE_BIN" ]; then
        bad "cannot measure Codex session ingestion — $DRUDGE_BIN is not executable (collect codex --help exited $codex_help_rc)"; failed_codex=1
    else
        bad "cannot measure Codex session ingestion — '$DRUDGE_BIN collect codex --help' exited $codex_help_rc: ${codex_help_line:-no output}"; failed_codex=1
    fi
fi

# (d4) Recent resolution quality failures — these mean the write-door is reachable but
# the distilled note was too shallow even after the one repair attempt.
if [ -n "$drudge_why" ]; then
    note_no_drudge; failed_resolution=1
else
    resolution_out="$(BORING_EVENT_LOG="${BORING_EVENT_LOG:-$HOME/.cache/oh-my-boring/events.ndjson}" "$DRUDGE_BIN" events recent-resolution-failures --max 3 2>&1)"
    resolution_rc=$?
    case "$resolution_rc" in
        0)
            [ -z "$resolution_out" ] || echo "$resolution_out"
            ok "no recent resolution quality failures"
            ;;
        1)
            echo "$resolution_out"
            bad "recent resolution quality failures found — inspect make events or the BORING_EVENT_LOG fallback before briefing"; failed_resolution=1
            ;;
        *)
            bad "cannot measure recent resolution quality failures — drudge events recent-resolution-failures exited $resolution_rc: $(printf '%s' "$resolution_out" | head -n 1)"; failed_resolution=1
            ;;
    esac
fi

# (d4c) Card button presses that failed in the last 24h. The press leaves one card_press_failed
# 사건 and tells the person nothing more, so without this line nobody reads them. 0 = none,
# 1 = some, anything else (or an answer with no count line) = cannot measure, never green.
press_hours=24
if [ -n "$drudge_why" ]; then
    note_no_drudge; failed_resolution=1
else
    press_out="$(BORING_EVENT_LOG="${BORING_EVENT_LOG:-$HOME/.cache/oh-my-boring/events.ndjson}" "$DRUDGE_BIN" events recent-card-press-failures --max 3 --hours "$press_hours" 2>&1)"
    press_rc=$?
    press_head="$(printf '%s\n' "$press_out" | grep 'card press failure(s) in the last' | head -n 1)"
    press_head="${press_head%% log=*}"
    case "$press_rc" in
        0|1)
            if [ -z "$press_head" ]; then
                bad "cannot measure card press failures — drudge events recent-card-press-failures exited $press_rc with no count line: $(printf '%s' "$press_out" | head -n 1)"; failed_resolution=1
            elif [ "$press_rc" = 0 ]; then
                echo "$press_out"
                ok "$press_head"
            else
                echo "$press_out"
                bad "$press_head — a card button press failed, inspect make events (card_press_failed) before briefing"; failed_resolution=1
            fi
            ;;
        *)
            bad "cannot measure card press failures — drudge events recent-card-press-failures exited $press_rc: $(printf '%s' "$press_out" | head -n 1)"; failed_resolution=1
            ;;
    esac
fi

# (d4b) Gate staleness. A gate that stops running looks exactly like a gate that passes:
# eval_graphrag_gate emitted twenty `ok` rows over four days in July, then went silent for five
# weeks, and those stale rows were later read as evidence the graph was still covered. Silence
# is the failure this names.
if [ -n "$drudge_why" ]; then
    note_no_drudge; failed_resolution=1
else
    gate_line="$("$DRUDGE_BIN" events stale-gates 2>&1)"
    gate_rc=$?
    case "$gate_rc" in
        0) ok "watched gates ran recently ($gate_line)" ;;
        1) bad "a watched gate has gone stale — it is not failing, it stopped running ($gate_line)"; failed_resolution=1 ;;
        *) bad "cannot measure watched gates — drudge events stale-gates exited $gate_rc: $(printf '%s' "$gate_line" | head -n 1)"; failed_resolution=1 ;;
    esac
fi

event_spool="${BORING_EVENT_LOG:-$HOME/.cache/oh-my-boring/events.ndjson}"
spool_dir="${event_spool%/*}"
if mkdir -p "$spool_dir" 2>/dev/null; then
    if (umask 077; : >"$spool_dir/.doctor-spool-write-test.$$") 2>/dev/null; then
        rm -f "$spool_dir/.doctor-spool-write-test.$$"
        ok "event spool dir is writable — the fallback can take rows while the engine cannot"
    else
        bad "event spool dir is not writable ($spool_dir) — when the engine is down, session_end and injection_uptake rows are dropped with no trace anywhere"
        failed_eventlog=1
    fi
else
    bad "event spool dir cannot be created ($spool_dir) — when the engine is down, session_end and injection_uptake rows are dropped with no trace anywhere"
    failed_eventlog=1
fi
sink_mode=""
if [ -n "$drudge_why" ]; then
    note_no_drudge
    failed_eventlog=1
    sink_mode="UNMEASURED"
else
    sink_mode="$(BORING_EVENT_LOG="$event_spool" "$DRUDGE_BIN" events sink-mode 2>/dev/null)"
    sink_rc=$?
    if [ "$sink_rc" -gt 1 ]; then
        bad "cannot measure the event sink mode — drudge events sink-mode exited $sink_rc"
        failed_eventlog=1
        sink_mode="UNMEASURED"
    fi
fi
spool_rows=0
if [ -f "$event_spool" ]; then
    spool_rows=$(wc -l <"$event_spool" 2>/dev/null | tr -d ' ')
fi
case "$sink_mode" in
    db)
        spool_loss="$(BORING_EVENT_LOG="$event_spool" "$DRUDGE_BIN" events verdict-spool-loss 2>/dev/null)"
        spool_loss_rc=$?
        in_rows=0
        in_sessions=0
        out_rows=0
        oldest=""
        since_day=""
        until_day=""
        for kv in $spool_loss; do
            case "$kv" in
                in_window_rows=*) in_rows="${kv#in_window_rows=}" ;;
                in_window_sessions=*) in_sessions="${kv#in_window_sessions=}" ;;
                out_of_window_rows=*) out_rows="${kv#out_of_window_rows=}" ;;
                oldest=*) oldest="${kv#oldest=}" ;;
                since=*) since_day="${kv#since=}" ;;
                until=*) until_day="${kv#until=}" ;;
            esac
        done
        if [ "$spool_loss_rc" -gt 1 ]; then
            bad "cannot measure the trapped-spool window split — drudge events verdict-spool-loss exited $spool_loss_rc"
            failed_eventlog=1
        elif [ -z "$spool_loss" ]; then
            warn "trapped-spool window split unreadable — the in-window loss check was skipped, not passed"
        elif [ "$in_rows" -gt 0 ]; then
            bad "EVENTS TRAPPED IN THE SPOOL — $event_spool holds $in_rows verdict-kind row(s) from $in_sessions session(s) inside the window [$since_day, $until_day) that the engine store never received. scripts/uptake-verdict.py reads the engine only, so those sessions are missing from the verdict population and from coverage at the same time — coverage cannot see the loss because its numerator and denominator vanish together (docs/PRD.md §2)."
            failed_eventlog=1
        elif [ "$out_rows" -gt 0 ]; then
            warn "verdict-kind rows trapped in the spool before the window — $out_rows row(s) older than $since_day, oldest $oldest, sessions the engine store never received but unable to change the verdict open now; only in-window rows can, and there are $in_rows"
        elif [ "$spool_rows" -gt 0 ]; then
            ok "event spool holds $spool_rows row(s), none of the kinds scripts/uptake-verdict.py reads — the open verdict cannot miss any of them"
        else
            ok "event spool is empty — every event reached the engine store the verdict reads"
        fi
        ;;
    both)
        ok "event sink mirrors to the spool (sink=both) — the engine store remains the verdict's source ($spool_rows mirror row(s))"
        ;;
    spool)
        warn "event sink is 'spool' — events bypass the engine store that scripts/uptake-verdict.py reads. An operator or test override, not the production shape."
        ;;
    UNMEASURED)
        ;;
    *)
        warn "event sink mode unreadable — the trapped-spool check was skipped, not passed"
        ;;
esac

# (d6) Code index freshness. last_synced_at older than BORING_CODE_INDEX_MAX_DAYS (default 7)
# is a warning, not a strict failure — the index can still be read; it is just no longer current.
max_days="${BORING_CODE_INDEX_MAX_DAYS:-7}"
stale=$("$BORING_HOME/drudge/target/release/drudge" code-status 2>/dev/null | while IFS= read -r line; do
    ts=$(printf '%s' "$line" | sed -n 's/.* synced=\([0-9]\{4\}-[0-9]\{2\}-[0-9]\{2\}T[0-9]\{2\}:[0-9]\{2\}:[0-9]\{2\}\)Z.*/\1/p')
    [ -n "$ts" ] || continue
    epoch=$(date -d "${ts}Z" +%s 2>/dev/null || date -j -f '%Y-%m-%dT%H:%M:%S' "$ts" +%s 2>/dev/null || echo 0)
    age=$(( (now_s - epoch) / 86400 ))
    [ "$age" -gt "$max_days" ] && printf '%s ' "$(printf '%s' "$line" | awk '{print $1}')"
done)
if [ -z "$stale" ]; then
    ok "code index is fresh (within ${max_days} days)"
else
    warn "code index is stale (> ${max_days} days): $stale"
fi

# (d5) Freshness window for briefing content. Existence alone is too weak: a green
# stack with stale notes still cannot answer "can I trust tomorrow morning's briefing?"
note_max_hours_raw="${BORING_READINESS_NOTE_MAX_HOURS:-48}"
if note_max_hours="$(int_seconds "$note_max_hours_raw")"; then
    note_max_s=$((note_max_hours * 3600))
else
    note_max_s=0
    bad "invalid note freshness window '$note_max_hours_raw' — set BORING_READINESS_NOTE_MAX_HOURS to a positive integer hour count"
    failed_freshness=1
fi
if [ -n "$note" ] && [ "$note_max_s" -gt 0 ]; then
    note_age=$((now_s - $(mtime_epoch "$note")))
    [ "$note_age" -lt 0 ] && note_age=0
    echo "note_freshness age_s=$note_age max_s=$note_max_s path=$note"
    if [ "$note_age" -gt "$note_max_s" ]; then
        bad "newest note is stale for briefing freshness — run/verify ingestion before relying on briefing"
        failed_freshness=1
    fi
fi

# (d5c) Double-recorded injections. The recall hook was registered twice under two spellings of
# the same path, so every prompt wrote two ledger rows (#245). The uptake rate is blind to that —
# numerator and denominator both double — but `total_prompts` is a pre-registered sample floor
# (docs/PRD.md §2), and a floor met at half the evidence it names is not the floor registered.
# Any future double-fire (another adapter, a hand-added hook) lands the same way and is invisible
# everywhere else.
if [ "${BORING_SKIP_LEDGER_PROBE:-0}" != 1 ]; then
    dup_split=""
    dup_rc=0
    if [ -z "$drudge_why" ]; then
        dup_split="$("$DRUDGE_BIN" doctor-probe duplicate-injections 2>/dev/null)"
        dup_rc=$?
    fi
    # Red is the rolling recent week. The PRD verdict window is closed (prd-section2-window,
    # 2026-10-12), so it is reported as information only.
    readable=0
    rec_days=7
    rec_dup=0
    rec_rows=0
    dup_in=0
    total_in=0
    since_day=""
    until_day=""
    for kv in $dup_split; do
        case "$kv" in
            readable=*) readable="${kv#readable=}" ;;
            recent_days=*) rec_days="${kv#recent_days=}" ;;
            recent_duplicates=*) rec_dup="${kv#recent_duplicates=}" ;;
            recent_rows=*) rec_rows="${kv#recent_rows=}" ;;
            in_window_duplicates=*) dup_in="${kv#in_window_duplicates=}" ;;
            in_window_rows=*) total_in="${kv#in_window_rows=}" ;;
            since=*) since_day="${kv#since=}" ;;
            until=*) until_day="${kv#until=}" ;;
        esac
    done
    if [ -n "$drudge_why" ]; then
        note_no_drudge
        failed_hooks=1
    elif [ "$dup_rc" -gt 1 ]; then
        bad "injection ledger CANNOT BE MEASURED — drudge doctor-probe duplicate-injections exited $dup_rc, so double-recording over the last $rec_days days is unknown (not zero)"
        failed_hooks=1
    elif [ -z "$dup_split" ] || [ "$readable" != 1 ]; then
        bad "injection ledger CANNOT BE MEASURED — unreadable, so double-recording over the last $rec_days days is unknown (not zero)"
        failed_hooks=1
    elif [ "$rec_rows" -eq 0 ]; then
        bad "injection ledger CANNOT BE MEASURED — 0 rows in the last $rec_days days, so no denominator for the double-recording check (not a pass)"
        failed_hooks=1
    elif [ "$rec_dup" -gt 0 ]; then
        bad "DOUBLE-RECORDED INJECTIONS — $rec_dup duplicate row(s) of $rec_rows in the last $rec_days days. One prompt logged twice means the recall hook fired twice; the uptake rate hides it while the sample floor counts double."
        failed_hooks=1
    else
        ok "injection ledger has no double-recorded prompts in the last $rec_days days ($rec_dup/$rec_rows rows)"
    fi
    if [ -n "$dup_split" ] && [ "$readable" = 1 ]; then
        echo "  closed window [$since_day, $until_day) duplicates $dup_in/$total_in — verdict closed (prd-section2-window)"
    fi
fi

wiring="$BORING_HOME/agents/shared/agent_wiring.py"
# (a2c) A compact that never finishes. `REINDEX CONCURRENTLY claim` had been failing on every
# run against a container's default 64 MB of /dev/shm (#304) and the only trace was one
# `eprintln!` in the docker log — /health did not carry it, this file did not ask, and the
# scheduler stamped its window as though the run had worked. Weeks of a maintenance job doing
# nothing, with every gate green.
#
# The engine now keeps the last failure and omits the field entirely once a run succeeds, so
# the field's presence is the alarm and a healthy engine reads exactly as it did before.
if [ "$drudge_down" -eq 0 ]; then
    compact_fail="$(curl -sf -m5 "$BORING_URL/health" 2>/dev/null \
        | sed -n 's/.*"compact_failure":{\([^}]*\)}.*/\1/p')"
    if [ -z "$compact_fail" ]; then
        ok "maintenance: last compact finished (no compact_failure on /health)"
    else
        compact_n="$(printf '%s' "$compact_fail" | sed -n 's/.*"consecutive":\([0-9]*\).*/\1/p')"
        compact_at="$(printf '%s' "$compact_fail" | sed -n 's/.*"at":"\([^"]*\)".*/\1/p')"
        compact_err="$(printf '%s' "$compact_fail" | sed -n 's/.*"error":"\(.*\)"$/\1/p')"
        bad "COMPACT FAILING — ${compact_n:-?} consecutive, last at ${compact_at:-unknown}: ${compact_err:-no message}. VACUUM/REINDEX/prune/orphan-GC are all not running; the tables only grow and invalid index leftovers accumulate."
        failed_maintenance=1
    fi
fi

# (a2d) The repo's own gate, unwired. `.pre-commit-config.yaml` and the `pre-commit` binary were
# both present on 2026-09-09 while `.git/hooks/` held nothing but samples, so `scripts/guard.sh`
# was something a person remembered to run and then read the result of by hand. That is where the
# day's worst mistake came from: guard printed `exit=1` on the first line of its log, the wrapper
# printed `exited with code 0` on the last, and the last line is what got read and believed.
#
# A gate whose verdict a human carries is not an edge. This checks that the edge exists.
if [ -f "$BORING_HOME/.pre-commit-config.yaml" ]; then
    if [ -x "$BORING_HOME/.git/hooks/pre-commit" ]; then
        ok "pre-commit hook installed — guard runs on commit, not on memory"
    else
        bad "PRE-COMMIT HOOK MISSING — .pre-commit-config.yaml exists but .git/hooks/pre-commit does not. Run 'pre-commit install'. Until then every gate result is one a person has to read and carry."
        failed_maintenance=1
    fi
fi

# (a2e) The morning card. Since #427 the hermes cron job `morning-card` is the only record a run
# ever leaves — the launchd job com.ohmyboring.morning-card was uninstalled on 2026-09-28 and
# /tmp/com.ohmyboring.morning-card.log will never be written again, so a log-only check cries
# false alarm from 2026-09-29 08:05. A posted run proves itself with
# `[run-morning-card] ok … posted_ts=`, not with finished; the run's time is the output file's
# name (local time), and the dir is rotated (output_retention=50), so the newest file by name is
# the whole record — never a count of files. Missing jobs.json, missing job, missing dir: 모름,
# not ✓ — zero files is not data, missing is not the same as working.
HERMES_HOME="${BORING_HERMES_HOME:-$HOME/.hermes}"
card_jobs_json="$HERMES_HOME/cron/jobs.json"
if [ ! -r "$card_jobs_json" ]; then
    warn "morning card: 모름 — hermes 작업 기록이 없음 ($card_jobs_json) (not the same as working)"
else
    if [ -n "$drudge_why" ]; then
        note_no_drudge
        failed_card=1
        card_job_id="UNMEASURED"
    else
        card_job_id=$("$DRUDGE_BIN" doctor-probe card-job "$card_jobs_json" 2>/dev/null)
        card_rc=$?
        if [ "$card_rc" -gt 1 ]; then
            bad "cannot measure the morning card — drudge doctor-probe card-job exited $card_rc"
            failed_card=1
            card_job_id="UNMEASURED"
        fi
    fi
    case "$card_job_id" in
        UNMEASURED)
            ;;
        UNREADABLE)
            warn "morning card: 모름 — hermes 작업 기록을 못 읽음 ($card_jobs_json) (not the same as working)"
            ;;
        "")
            warn "morning card: 모름 — hermes에 morning-card 작업이 없음 ($card_jobs_json) (not the same as working)"
            ;;
        *)
            card_out_dir="$HERMES_HOME/cron/output/$card_job_id"
            if [ ! -d "$card_out_dir" ]; then
                warn "morning card: 모름 — 출력 디렉터리가 없음 ($card_out_dir) (not the same as working)"
            else
                card_file=$(ls "$card_out_dir" 2>/dev/null | grep -E '^[0-9]{4}-[0-9]{2}-[0-9]{2}_[0-9]{2}-[0-9]{2}-[0-9]{2}\.md$' | sort | tail -n 1)
                if [ -z "$card_file" ]; then
                    warn "morning card: 모름 — 출력 파일이 없음 ($card_out_dir) (not the same as working)"
                else
                    card_line=$(sed -n 's/^\[run-morning-card\] //p' "$card_out_dir/$card_file" | tail -n 1)
                    card_posted=$(printf '%s\n' "$card_line" | grep -c 'posted_ts=' || true)
                    card_failed=$(printf '%s\n' "$card_line" | grep -c 'FAILED' || true)
                    card_exit=$(printf '%s\n' "$card_line" | sed -n 's/.*exit=\([0-9][0-9]*\).*/\1/p')
                    # Staleness binds first: the script exits before writing any output when the
                    # door is down, so yesterday's post must not read as today's. The engine binary
                    # judges it because GNU/BSD date differ; the filename is local time, so this
                    # machine's offset is attached and only calendar dates are compared.
                    card_judge=$("$DRUDGE_BIN" doctor-probe card-judge "${card_file%.md}" "${BORING_NOW:-}" 2>/dev/null)
                    judge_rc=$?
                    card_stale=$(printf '%s\n' "$card_judge" | sed -n 's/^stale=//p')
                    if [ "$judge_rc" -gt 1 ]; then
                        bad "cannot measure the morning card — drudge doctor-probe card-judge exited $judge_rc"
                        failed_card=1
                        card_stale="UNMEASURED"
                    fi
                    card_threshold=$(printf '%s\n' "$card_judge" | sed -n 's/^threshold=//p')
                    card_run_at=$(printf '%s\n' "$card_judge" | sed -n 's/^run=//p')
                    case "$card_stale" in
                        UNMEASURED)
                            ;;
                        1)
                            bad "morning card did not run since $card_threshold"
                            failed_card=1
                            ;;
                        0)
                            if [ "$card_posted" -gt 0 ]; then
                                ok "morning card: posted at $card_run_at"
                                if [ -n "$card_exit" ] && [ "$card_exit" -ne 0 ]; then
                                    warn "morning card ended with exit $card_exit after posting"
                                fi
                            elif [ "$card_failed" -gt 0 ] || { [ -n "$card_exit" ] && [ "$card_exit" -ne 0 ]; }; then
                                bad "morning card FAILED at $card_run_at (exit ${card_exit:-unknown})"
                                failed_card=1
                            else
                                bad "morning card ran at $card_run_at but has not posted yet"
                                failed_card=1
                            fi
                            ;;
                        *)
                            warn "morning card: 모름 — could not compare dates ($card_file, now=${BORING_NOW:-clock})"
                            ;;
                    esac
                fi
            fi
            ;;
    esac
fi

# (d5e) The same hook registered twice, read from the configs rather than from the damage.
# (d5c) below finds a hook that FIRED twice, which means it only speaks after the duplicate has
# written rows, and it stays silent forever for an adapter registered twice that never runs.
if [ -n "$drudge_why" ]; then
    note_no_drudge
    failed_hooks=1
else
    reg_out="$("$DRUDGE_BIN" doctor-probe hook-registrations --boring-home "$BORING_HOME" 2>&1)"
    reg_rc=$?
    case "$reg_rc" in
        0) ok "no hook of ours is registered twice (${reg_out##*checked_configs=})" ;;
        1)
            bad "HOOK REGISTRATION PROBLEM — $reg_out. A hook registered twice on one event fires twice, which leaves the rate unchanged and halves the evidence behind the sample floor (PRD §2); a drudge hook with no binary exits 127 on every prompt."
            failed_hooks=1
            ;;
        *)
            bad "cannot measure hook registrations — drudge doctor-probe hook-registrations exited $reg_rc: $(printf '%s' "$reg_out" | head -n 1)"
            failed_hooks=1
            ;;
    esac
fi

# (d5f) The window's one-time progress gate (docs/PRD.md §2). Registered there as prose on
# 2026-09-02, which on its own fires nothing — "written in the PRD, absent from the code" is the
# same class as the seven merges that never reached production.
#
# The dates and the floor live in `verdict_core` (the PRD-transcription test keeps them honest)
# and in drudge/src/verdict_window.rs (a cargo test fails when the two differ); this only maps
# exit codes, so the shell owns no calendar. `failed_midpoint` is deliberately NOT
# `failed_hooks`: `--fix` runs `fix_hooks` on that flag and would "repair" perfectly healthy hook
# registrations while swallowing the signal.
if [ "${BORING_SKIP_MIDPOINT:-0}" != 1 ]; then
    if [ -n "$drudge_why" ]; then
        note_no_drudge
        failed_midpoint=1
    else
        midpoint_out="$("$DRUDGE_BIN" doctor-probe midpoint 2>&1)"
        midpoint_rc=$?
        # Exit codes only. This used to read the message text to tell "floor met" from "not due", so
        # the wording of a Korean sentence was the only thing separating them — rephrasing it would
        # have silently turned one into the other. 2 (engine unreachable) and 4 (nothing readable)
        # are the warnings the gate has always promised; any other code is a probe that did not
        # run, which is red.
        case "$midpoint_rc" in
            0) ok "midpoint: ${midpoint_out##*\[midpoint\] }" ;;
            5) : ;;   # outside the gate's window: silent by contract, one-time gate
            3) bad "MIDPOINT SHORTFALL — $midpoint_out"; failed_midpoint=1 ;;
            4) warn "midpoint undetermined — $midpoint_out. Not a shortfall in the sample; a shortfall in what can be read." ;;
            2)
                # 2 is also how the argument parser refuses a subcommand it does not know, so a host
                # CLI built before this probe would pass for an engine that is down.
                if "$DRUDGE_BIN" doctor-probe midpoint --help >/dev/null 2>&1; then
                    warn "midpoint check could not run — $midpoint_out"
                else
                    bad "cannot measure the midpoint — host CLI too old: $DRUDGE_BIN has no doctor-probe midpoint — cargo build --release --manifest-path $BORING_HOME/drudge/Cargo.toml"
                    failed_midpoint=1
                fi
                ;;
            *) bad "cannot measure the midpoint — drudge doctor-probe midpoint exited $midpoint_rc: $(printf '%s' "$midpoint_out" | head -n 1)"; failed_midpoint=1 ;;
        esac
    fi
fi

# (d5d) Can the uptake detector see a use it is handed on a plate? Treatment and control both
# sitting at zero is equally the signature of a channel nobody used and of a scorer that sees
# nothing, and the rates cannot separate them — so docs/PRD.md §2 refuses a "not working" reading
# until sensitivity is shown. This is that proof, run daily rather than once on verdict day, so a
# blind stretch is dated instead of discovered at the end. It scores a phrase from a really
# injected hit against a synthetic assistant turn; it writes nothing.
if [ "${BORING_SKIP_LEDGER_PROBE:-0}" != 1 ]; then
    if [ -n "$drudge_why" ]; then
        note_no_drudge
        failed_hooks=1
    else
        probe_out="$("$DRUDGE_BIN" doctor-probe uptake-sensitivity 2>/dev/null)"
        sens_rc=$?
        case "$sens_rc" in
            0)
                case "$probe_out" in
                    *uptake_sensitivity=ok*) ok "uptake detector is sensitive (${probe_out#*reason=})" ;;
                    *) warn "uptake sensitivity undetermined — $probe_out. Not a fault; the ledger carries nothing to probe with yet." ;;
                esac
                ;;
            1)
                bad "UPTAKE DETECTOR IS BLIND — $probe_out. An injected phrase handed back verbatim was not counted, so a zero uptake rate says nothing about the channel (PRD §2)."
                failed_hooks=1
                ;;
            *)
                bad "cannot measure the uptake detector — drudge doctor-probe uptake-sensitivity exited $sens_rc, so whether it can see a use is unknown (not a pass)"
                failed_hooks=1
                ;;
        esac
    fi
fi

# (d5e) The other half of §2's instrument check. (d5d) asks whether the detector can see a use;
# this asks whether it sees uses that are not there — each transcript scored against a *different*
# session's ledger hits, which it never received. Whatever comes back is what coincidence alone
# produces on this corpus, and if it reaches the treatment rate the measure is reading topic
# overlap rather than use. Measured 2026-09-08: 0 of 2145.
#
# Ran by hand on 2026-09-07 and nowhere else, which is the arrangement that fails on the day
# nobody is at the keyboard — the same reason (d5d) is a daily line and not a verdict-day ritual.
if [ "${BORING_SKIP_LEDGER_PROBE:-0}" != 1 ]; then
    if [ -n "$drudge_why" ]; then
        note_no_drudge
        failed_hooks=1
    else
        check_out="$("$DRUDGE_BIN" doctor-probe uptake-self-check 2>&1)"
        check_rc=$?
        case "$check_rc" in
            0)
                case "$check_out" in
                    *uptake_self_check=ok*) ok "uptake self-check ran (${check_out#*cross=})" ;;
                    *) warn "uptake self-check undetermined — $check_out. Not a fault; too few sessions or transcripts to pair." ;;
                esac
                ;;
            1)
                bad "UPTAKE SELF-CHECK FAILED — $check_out. Hits a session never received are being counted as used, so the treatment rate is measuring overlap (PRD §2)."
                failed_hooks=1
                ;;
            *)
                bad "cannot measure the uptake self-check — drudge doctor-probe uptake-self-check exited $check_rc: $(printf '%s' "$check_out" | head -n 1)"
                failed_hooks=1
                ;;
        esac
    fi
fi

# (d5g) (d5d) asked through `transcript.extract` rather than around it — see #311.
if [ "${BORING_SKIP_LEDGER_PROBE:-0}" != 1 ]; then
    if [ -n "$drudge_why" ]; then
        note_no_drudge
        failed_hooks=1
    else
        pipe_out="$("$DRUDGE_BIN" doctor-probe uptake-pipeline 2>/dev/null)"
        pipe_rc=$?
        case "$pipe_rc" in
            0)
                case "$pipe_out" in
                    *uptake_pipeline_probe=ok*) ok "uptake survives the reader (${pipe_out#*reason=})" ;;
                    *) warn "uptake pipeline probe undetermined — $pipe_out. Not a fault; no ledger session has a transcript to read." ;;
                esac
                ;;
            1)
                bad "UPTAKE PIPELINE BLIND — $pipe_out. A use the detector can match does not survive the transcript reader, so every uptake score is 0 for a reason that has nothing to do with the channel (PRD §2)."
                failed_hooks=1
                ;;
            *)
                bad "cannot measure the uptake pipeline — drudge doctor-probe uptake-pipeline exited $pipe_rc, so whether a use survives the reader is unknown (not a pass)"
                failed_hooks=1
                ;;
        esac
    fi
fi

# (d5b) The briefing scripts hermes actually runs. `make build` redeploys the engine image, but
# the scripts hermes executes live in ~/.hermes/scripts and only the installer copies them there
# — so merging a briefing change does not deliver it. Measured on 2026-08-26: the installed
# copies were twelve days old, five merged PRs had never reached the 08:01 cron, and every other
# gate was green the whole time. The installer owns the list of files it writes, so ask it
# instead of keeping a second list here that can fall behind exactly the same way.
hermes_scripts_dir="$HOME/.hermes/scripts"
if [ -d "$hermes_scripts_dir" ] && [ -f "$wiring" ]; then
    script_list="$(mktemp)"
    if uv run --locked --project "$BORING_HOME" python "$wiring" --list-hermes-scripts --boring-home "$BORING_HOME" >"$script_list" 2>/dev/null; then
        hermes_drift=0
        hermes_total=0
        while IFS= read -r src; do
            [ -n "$src" ] || continue
            hermes_total=$((hermes_total + 1))
            installed="$hermes_scripts_dir/$(basename "$src")"
            if [ ! -f "$installed" ]; then
                bad "hermes never received $(basename "$src") — the cron briefing imports it and dies on ImportError"
                hermes_drift=$((hermes_drift + 1))
            elif ! cmp -s "$src" "$installed"; then
                bad "DEPLOY DRIFT — $installed differs from the checkout. Merging is not deploying; the cron briefing still runs the old copy."
                hermes_drift=$((hermes_drift + 1))
            fi
        done <"$script_list"
        if [ "$hermes_drift" -eq 0 ]; then
            ok "hermes briefing scripts match the checkout ($hermes_total files)"
        else
            failed_hooks=1
        fi
    else
        warn "cannot resolve the hermes script list — '$wiring --list-hermes-scripts' failed, so deploy drift is not checked"
    fi
    rm -f "$script_list"
fi

# (d5b2) The plugins hermes actually loads. Same lesson as (d5b): the copies hermes
# imports live in ~/.hermes/plugins/ and only the installer copies them there, so merging
# a plugin change does not deliver it — a stale plugin would answer the owner's buttons
# with old effects (or answer a DM without the memory hook) while every other gate stays
# green. "hermes present" is the same condition (d5b) uses: when it holds, a missing or
# diverged plugin is a failure, not silence. The list lives in agent_wiring
# (HERMES_PLUGINS); doctor re-states it so the check does not import the installer.
# Since C-PORT-HOOKS1 the same two jobs can run as drudge shell hooks instead, and the
# installer says which wiring the config holds: in the hooks state the plugins are off and
# their copies do not matter; both on, half of either, or unreadable is red. In the hooks state
# the checker also asks boring-agent: an image without the patch is red, no answer is unmeasured.
hermes_plugins_dir="$HOME/.hermes/plugins"
hermes_plugins_to_compare="boring-card boring-memory"
if [ -d "$hermes_scripts_dir" ] && [ -f "$wiring" ]; then
    hermes_wiring="$(uv run --locked --project "$BORING_HOME" python "$wiring" --check-hermes-wiring 2>/dev/null)" || true
    case "$hermes_wiring" in
        plugins) ;;
        hooks)
            ok "hermes card and memory run as drudge shell hooks — both in config.yaml and approved, both plugins off, boring-agent can run them"
            hermes_plugins_to_compare=""
            ;;
        "broken "*)
            bad "hermes card/memory wiring — ${hermes_wiring#broken }"
            failed_hooks=1
            hermes_plugins_to_compare=""
            ;;
        *)
            bad "cannot measure the hermes card/memory wiring — ${hermes_wiring:-the check printed nothing}"
            failed_wiring=1
            hermes_plugins_to_compare=""
            ;;
    esac
fi
for hermes_plugin in $hermes_plugins_to_compare; do
    hermes_plugin_src="$BORING_HOME/agents/hermes/plugins/$hermes_plugin"
    if [ -d "$hermes_scripts_dir" ] && [ -f "$wiring" ] && [ -d "$hermes_plugin_src" ]; then
        hermes_plugin_drift=0
        for f in plugin.yaml __init__.py; do
            if [ ! -f "$hermes_plugins_dir/$hermes_plugin/$f" ] || ! cmp -s "$hermes_plugin_src/$f" "$hermes_plugins_dir/$hermes_plugin/$f"; then
                hermes_plugin_drift=1
            fi
        done
        if [ "$hermes_plugin_drift" -eq 0 ]; then
            ok "hermes $hermes_plugin plugin matches the checkout"
        else
            bad "DEPLOY DRIFT — $hermes_plugins_dir/$hermes_plugin differs from the checkout (or was never installed). Merging is not deploying; hermes still runs the old plugin."
            failed_hooks=1
        fi
    fi
done

# (d5e) vector index parity. With `vector.backend=surreal`, `drudge vector-check` compares pg and
# Surreal until the engine has written Surreal directly; from then on pg stands still, so it checks
# Surreal against itself. On pgvector it says "해당 없음". The binary decides the backend (it parses
# boring.json the way the engine does) and the side of the cutover. An answer without a verdict,
# whatever its exit status, is 못 잼 = red. No binary: a boring.json that asks for surreal cannot be
# measured, which is red; otherwise the backend is pgvector and the line does not apply.
vector_cli="$BORING_HOME/drudge/target/release/drudge"
if [ -x "$vector_cli" ]; then
    vector_verdict=unread
    if vector_out="$("$vector_cli" vector-check 2>&1)"; then
        case "$vector_out" in *"해당 없음"*|*"| same"*|*"| 맞음"*) vector_verdict=good ;; esac
    else
        case "$vector_out" in
            *"못 잼"*) ;;
            *"| DIFFERENT"*|*"| 어긋남"*) vector_verdict=broken ;;
        esac
    fi
    vector_line="$(printf '%s' "$vector_out" | grep -v '^\[' | tr '\n' ' ')"
    case "$vector_verdict" in
        good) ok "vector index parity: $vector_line" ;;
        broken) bad "vector index parity — $vector_line"; failed_engine=1 ;;
        *) bad "cannot measure vector index parity (못 잼) — ${vector_line:-vector-check answered nothing}"; failed_engine=1 ;;
    esac
elif [ -f "$BORING_HOME/boring.json" ] \
     && grep -Eq '"backend"[[:space:]]*:[[:space:]]*"surreal"' "$BORING_HOME/boring.json"; then
    bad "cannot measure vector index parity — boring.json asks for backend=surreal but the host CLI $vector_cli is not built"
    failed_engine=1
else
    ok "vector index parity: backend=pgvector — 해당 없음 (boring.json does not ask for surreal)"
fi

# (d5f) Graph yardsticks A and B, the owner's quality measure for the knowledge graph (2026-12-09):
# A = notes linked to another note by a shared concept, B = concepts on one note only. The numbers
# are read daily (schedule-maintenance runs --strict), not judged: nothing here goes red on a value.
# Red is "cannot measure" — docker or the query failed, the answer was not four counts, or a
# denominator was 0. The query reads pg; with backend=surreal edges are not written there, so a
# pg answer would be stale and is not asked.
graph_ab_sql="$DOCTOR_LIB_DIR/graph-ab.sql"
graph_ab_why=""
if [ -f "$BORING_HOME/boring.json" ] \
   && grep -Eq '"backend"[[:space:]]*:[[:space:]]*"surreal"' "$BORING_HOME/boring.json"; then
    graph_ab_why="backend=surreal — the query reads pg, where edges are no longer written"
elif ! graph_docker="$(resolve_docker)"; then
    graph_ab_why="docker not found"
elif [ ! -f "$graph_ab_sql" ]; then
    graph_ab_why="$graph_ab_sql missing"
elif ! graph_ab_out="$(cd "$BORING_HOME" && "$graph_docker" compose exec -T boring-postgres \
        psql -U boring -d boring -qAt -v ON_ERROR_STOP=1 -f - <"$graph_ab_sql" 2>&1)"; then
    # psql puts the reason on the ERROR line; LINE n: and the caret come after it.
    graph_ab_err="$(printf '%s\n' "$graph_ab_out" | grep -m1 -E 'ERROR|FATAL|error' || true)"
    graph_ab_why="query failed: ${graph_ab_err:-$(printf '%s' "$graph_ab_out" | tail -n 1)}"
elif ! graph_ab_line="$(printf '%s\n' "$graph_ab_out" | grep -E '^[0-9]+\|[0-9]+\|[0-9]+\|[0-9]+$' | tail -n 1)" \
     || [ -z "$graph_ab_line" ]; then
    graph_ab_why="answer was not notes|linked|concepts|single: $(printf '%s' "$graph_ab_out" | tail -n 1)"
fi
if [ -z "$graph_ab_why" ]; then
    graph_notes="$(printf '%s' "$graph_ab_line" | cut -d'|' -f1)"
    graph_linked="$(printf '%s' "$graph_ab_line" | cut -d'|' -f2)"
    graph_concepts="$(printf '%s' "$graph_ab_line" | cut -d'|' -f3)"
    graph_single="$(printf '%s' "$graph_ab_line" | cut -d'|' -f4)"
    if [ "$graph_notes" -eq 0 ] || [ "$graph_concepts" -eq 0 ]; then
        graph_ab_why="denominator 0 (notes $graph_notes, concepts $graph_concepts)"
    fi
fi
if [ -z "$graph_ab_why" ]; then
    ok "graph A linked by a shared concept $graph_linked/$graph_notes notes ($(awk -v a="$graph_linked" -v b="$graph_notes" 'BEGIN{printf "%.1f", 100*a/b}')%) · B concepts on one note $graph_single/$graph_concepts concepts ($(awk -v a="$graph_single" -v b="$graph_concepts" 'BEGIN{printf "%.1f", 100*a/b}')%, lower is better)"
else
    bad "cannot measure graph A·B — $graph_ab_why"
    failed_graph=1
fi

# (d5g, C-ONTO1-METRICS1) Four more "is the graph well connected" yardsticks next to A·B (owner
# decision 2026-12-21), read daily and never judged by value:
#   1 notes with no concept (lower is better)      2 concepts on one note (the same count as B)
#   3 notes inside the largest connected component of the graph — nodes: notes and concepts,
#     edges: the `about` edges note -> concept:* (tool:* left out, as in A·B); a note with no
#     concept is a component of its own
#   4 concept merge approval = owner merges / (owner merges + card 거절 presses), counted from the
#     first recorded merge (approvals were not recorded before). No press yet is 「못 잼」, not 0%.
# Red is "cannot measure" for the query, like A·B. No press yet is a `!` line: nothing is broken,
# the owner has just not pressed, and a red nightly --strict for that would train people to ignore it.
# This departs from fixing-doctor-gates §1 (denominator 0 is red) by the owner's decision of 2026-12-22
# (「네」 to "합치기 누름 0 일 때 doctor 경고(추천)/빨강"): "no press yet" stays a `!` line.
# Pinned by scripts/test_doctor.sh onto-nopress (strict passes, `!` line, no rate).
graph_onto_sql="$DOCTOR_LIB_DIR/graph-onto.sql"
graph_onto_awk="$DOCTOR_LIB_DIR/graph-components.awk"
graph_onto_why=""
if [ -f "$BORING_HOME/boring.json" ] \
   && grep -Eq '"backend"[[:space:]]*:[[:space:]]*"surreal"' "$BORING_HOME/boring.json"; then
    graph_onto_why="backend=surreal — the query reads pg, where edges are no longer written"
elif ! graph_docker="$(resolve_docker)"; then
    graph_onto_why="docker not found"
elif [ ! -f "$graph_onto_sql" ] || [ ! -f "$graph_onto_awk" ]; then
    graph_onto_why="$graph_onto_sql or $graph_onto_awk missing"
elif ! graph_onto_out="$(cd "$BORING_HOME" && "$graph_docker" compose exec -T boring-postgres \
        psql -U boring -d boring -qAt -v ON_ERROR_STOP=1 -f - <"$graph_onto_sql" 2>&1)"; then
    graph_onto_err="$(printf '%s\n' "$graph_onto_out" | grep -m1 -E 'ERROR|FATAL|error' || true)"
    graph_onto_why="query failed: ${graph_onto_err:-$(printf '%s' "$graph_onto_out" | tail -n 1)}"
elif ! graph_onto_line="$(printf '%s\n' "$graph_onto_out" | grep -E '^S\|[0-9]+\|[0-9]+\|[0-9]+\|[0-9]+\|[0-9]+\|[0-9]+$' | tail -n 1)" \
     || [ -z "$graph_onto_line" ]; then
    graph_onto_why="answer was not S|notes|no_concept|concepts|single|approved|declined: $(printf '%s' "$graph_onto_out" | tail -n 1)"
fi
if [ -z "$graph_onto_why" ]; then
    graph_o_notes="$(printf '%s' "$graph_onto_line" | cut -d'|' -f2)"
    graph_o_none="$(printf '%s' "$graph_onto_line" | cut -d'|' -f3)"
    graph_o_concepts="$(printf '%s' "$graph_onto_line" | cut -d'|' -f4)"
    graph_o_single="$(printf '%s' "$graph_onto_line" | cut -d'|' -f5)"
    graph_o_yes="$(printf '%s' "$graph_onto_line" | cut -d'|' -f6)"
    graph_o_no="$(printf '%s' "$graph_onto_line" | cut -d'|' -f7)"
    if [ "$graph_o_notes" -eq 0 ] || [ "$graph_o_concepts" -eq 0 ]; then
        graph_onto_why="denominator 0 (notes $graph_o_notes, concepts $graph_o_concepts)"
    elif ! graph_o_big="$(printf '%s\n' "$graph_onto_out" | awk -f "$graph_onto_awk")" \
         || ! printf '%s' "$graph_o_big" | grep -Eq '^[0-9]+$'; then
        graph_onto_why="components not counted: ${graph_o_big:-awk answered nothing}"
    fi
fi
if [ -z "$graph_onto_why" ]; then
    # A note with no concept is a component of one, so the floor is 1 whenever there is a note.
    [ "$graph_o_big" -ge 1 ] || graph_o_big=1
    ok "graph 1 notes with no concept $graph_o_none/$graph_o_notes ($(awk -v a="$graph_o_none" -v b="$graph_o_notes" 'BEGIN{printf "%.1f", 100*a/b}')%, lower is better) · 2 concepts on one note $graph_o_single/$graph_o_concepts ($(awk -v a="$graph_o_single" -v b="$graph_o_concepts" 'BEGIN{printf "%.1f", 100*a/b}')%, same count as B, lower is better) · 3 notes in the largest connected component $graph_o_big/$graph_o_notes ($(awk -v a="$graph_o_big" -v b="$graph_o_notes" 'BEGIN{printf "%.1f", 100*a/b}')%, higher is better)"
    graph_o_press=$((graph_o_yes + graph_o_no))
    if [ "$graph_o_press" -eq 0 ]; then
        warn "graph 4 concept merge approval 못 잼 (cannot measure) — no merge or 거절 press recorded yet (0 of 0, not 0%)"
    else
        ok "graph 4 concept merge approval $graph_o_yes/$graph_o_press presses ($(awk -v a="$graph_o_yes" -v b="$graph_o_press" 'BEGIN{printf "%.1f", 100*a/b}')%, owner merges / (merges + 거절), since the first recorded merge)"
    fi
else
    bad "cannot measure graph 1·2·3·4 — $graph_onto_why"
    failed_graph=1
fi

# (d7) Three alarms for a distill that stops without a sound. 2026-11-27 11:45 the two folders hermes
# read (omb-distill, omb-card) were deleted worktrees and read empty: distill failed every 20
# minutes, the queue grew to 365 items, the morning card failed from 11-28, and for three days
# nothing here went red. Each probe below is one of the places that stall showed up. "No reading"
# is red in all of them — an unreadable queue, jobs file or container must never look like an
# empty one.

# (d7a) The oldest waiting distill item. The queue is the hand-off between the SessionEnd hooks and
# the hermes ingest worker (agents/shared/distill_queue.py queue_dir(): <MARK_DIR>/queue); a worker
# that drains nothing leaves its oldest item aging, whatever the worker's own log says.
queue_dir="$MARK_DIR/queue"
queue_max_age_s="${BORING_QUEUE_MAX_AGE_S:-21600}"
if [ ! -d "$queue_dir" ] || [ ! -r "$queue_dir" ] || [ ! -x "$queue_dir" ]; then
    bad "cannot measure the distill queue — $queue_dir is missing, not a folder, or not readable"
    failed_queue=1
else
    queue_n=0
    queue_oldest_epoch=""
    queue_oldest_file=""
    for queue_item in "$queue_dir"/*.json; do
        [ -e "$queue_item" ] || continue
        queue_n=$((queue_n + 1))
        queue_item_epoch="$(mtime_epoch "$queue_item")"
        if [ -z "$queue_oldest_epoch" ] || [ "$queue_item_epoch" -lt "$queue_oldest_epoch" ]; then
            queue_oldest_epoch="$queue_item_epoch"
            queue_oldest_file="$queue_item"
        fi
    done
    if [ "$queue_n" -eq 0 ]; then
        ok "distill queue is empty ($queue_dir)"
    else
        queue_age_s=$(( $(date +%s) - queue_oldest_epoch ))
        queue_age_h=$((queue_age_s / 3600))
        if [ "$queue_oldest_epoch" -le 0 ]; then
            bad "cannot measure the distill queue — no modification time for ${queue_oldest_file##*/}"
            failed_queue=1
        elif [ "$queue_age_s" -gt "$queue_max_age_s" ]; then
            bad "distill queue is stalled — the oldest of $queue_n waiting items is ${queue_age_h}h old (limit $((queue_max_age_s / 3600))h): ${queue_oldest_file##*/}"
            failed_queue=1
        else
            ok "distill queue: $queue_n waiting, oldest ${queue_age_h}h old (limit $((queue_max_age_s / 3600))h)"
        fi
    fi
fi

# (d7b) A hermes job whose last three runs all died. Newest by mtime: the output folder is rotated
# to a fixed count, so a file count never moves and says nothing about recency. Three runs, not
# one, because a single failed run is a bad minute; fewer than three runs is not a verdict.
if [ ! -d "$HERMES_HOME" ]; then
    warn "hermes job failures: 모름 — $HERMES_HOME does not exist, so no job was checked (not the same as working)"
else
    cron_jobs_json="$HERMES_HOME/cron/jobs.json"
    if [ -n "$drudge_why" ]; then
        note_no_drudge
        failed_cron=1
        cron_verdict="UNMEASURED"
        cron_rc=0
    else
        cron_verdict=$("$DRUDGE_BIN" doctor-probe cron-failures "$cron_jobs_json" "$HERMES_HOME/cron/output")
        cron_rc=$?
    fi
    case "$cron_verdict" in
        UNMEASURED)
            ;;
        ABSENT*)
            warn "hermes job failures: 모름 — no job record at $cron_jobs_json, so no job was checked (not the same as working)"
            ;;
        UNREADABLE*)
            bad "cannot measure hermes jobs — $cron_jobs_json exists but cannot be read as JSON (${cron_verdict#UNREADABLE	})"
            failed_cron=1
            ;;
        *)
            cron_counts=$(printf '%s\n' "$cron_verdict" | sed -n 's/^COUNT	//p')
            if [ "$cron_rc" -ne 0 ] || [ -z "$cron_counts" ]; then
                bad "cannot measure hermes jobs — the reader of $cron_jobs_json failed (exit $cron_rc)"
                failed_cron=1
            else
                cron_enabled="${cron_counts%%	*}"
                cron_judged="${cron_counts##*	}"
                cron_failing=$(printf '%s\n' "$cron_verdict" | grep -c '^FAIL	' || true)
                if [ "$cron_failing" -gt 0 ]; then
                    printf '%s\n' "$cron_verdict" | sed -n 's/^FAIL	\([^	]*\)	\([^	]*\)	\(.*\)$/\1 (\2): \3/p' | while IFS= read -r cron_line; do
                        bad "hermes job stopped — last 3 runs all 'script failed': $cron_line"
                    done
                    failed_cron=1
                else
                    ok "hermes jobs: 0 of $cron_judged judged (of $cron_enabled enabled) failed its last 3 runs"
                fi
            fi
            ;;
    esac
fi

# (d7d) A distill worker that runs but lands nothing. 2026-12-12 the distill API key began to 401:
# every item failed five times and was moved to .dead, so the queue (d7a) always looked new, and the
# worker exited 0 so the cron output (d7b) never said "script failed". Three days, no red. The
# worker's own engine events do record it: component=hermes-ingest-worker, event=ingest_queue,
# status ok|failed|dead. Red when the last BORING_INGEST_WINDOW_H hours (default 24) hold no ok while
# failed or dead rows exist. One ok clears it on purpose: a single bad session is not a stall, and
# the 24h window turns the 12-12 stall red the next day. An engine that cannot be asked is red. A
# window with no row is read against the queue (d7a): an empty queue is a quiet weekend (four of
# them between 2026-10 and 2026-12), an item waiting over an hour means nobody is draining it.
ingest_window_h="${BORING_INGEST_WINDOW_H:-24}"
ingest_url="${BORING_INGEST_EVENTS_URL:-$BORING_URL}"  # tests point this at a stub; default is the engine
if [ -n "$drudge_why" ]; then
    note_no_drudge
    failed_queue=1
    ingest_verdict="UNMEASURED"
else
    ingest_verdict="$("$DRUDGE_BIN" doctor-probe ingest-queue --url "$ingest_url" --hours "$ingest_window_h" 2>/dev/null)" ||
        ingest_verdict="drudge doctor-probe ingest-queue exited $?"
    # Three whole numbers or nothing: any other COUNT line would stop doctor inside the sums below.
    case "$ingest_verdict" in
        COUNT*)
            printf '%s\n' "$ingest_verdict" | grep -qE '^COUNT	[0-9]+	[0-9]+	[0-9]+$' ||
                ingest_verdict="unexpected answer from drudge doctor-probe ingest-queue: $ingest_verdict"
            ;;
    esac
fi
case "$ingest_verdict" in
    UNMEASURED)
        ;;
    COUNT*)
        ingest_ok="$(printf '%s' "$ingest_verdict" | cut -f2)"
        ingest_failed="$(printf '%s' "$ingest_verdict" | cut -f3)"
        ingest_dead="$(printf '%s' "$ingest_verdict" | cut -f4)"
        if [ "$((ingest_ok + ingest_failed + ingest_dead))" -eq 0 ]; then
            if [ "${queue_n:-unread}" = 0 ]; then
                ok "distill ingest: nothing to do — 0 ingest_queue events in the last ${ingest_window_h}h and 0 waiting items"
            elif [ "${queue_n:-unread}" != unread ] && [ "$queue_age_s" -le 3600 ]; then
                ok "distill ingest: 0 ingest_queue events in the last ${ingest_window_h}h, $queue_n waiting under 1h (the worker ticks every 20 minutes)"
            else
                bad "cannot measure distill ingest — no ingest_queue event in the last ${ingest_window_h}h while the queue is not empty (${queue_n:-unread} waiting)"
                failed_queue=1
            fi
        elif [ "$ingest_ok" -eq 0 ]; then
            bad "distill ingest is failing — 0 ok of $((ingest_ok + ingest_failed + ingest_dead)) ingest_queue events in the last ${ingest_window_h}h (failed $ingest_failed, dead $ingest_dead); the queue looks new because failures end in .dead"
            failed_queue=1
        else
            ok "distill ingest: $ingest_ok ok of $((ingest_ok + ingest_failed + ingest_dead)) ingest_queue events in the last ${ingest_window_h}h (failed $ingest_failed, dead $ingest_dead)"
        fi
        ;;
    *)
        bad "cannot measure distill ingest — could not read $ingest_url/events (${ingest_verdict:-reader failed})"
        failed_queue=1
        ;;
esac

# (d7c) A shared path that points at a worktree. A worktree is deleted when its branch is done, and
# whatever still reads through it reads nothing — silently. Two readers matter: the hermes
# container's mounts, and the global Claude hooks.
shared_bad=0
if ! shared_docker="$(resolve_docker)"; then
    bad "cannot measure boring-agent mounts — docker not found"
    shared_bad=1
elif ! agent_mounts="$("$shared_docker" inspect -f '{{range .Mounts}}{{if eq .Type "bind"}}{{.Source}}{{"\n"}}{{end}}{{end}}' boring-agent 2>&1)"; then
    bad "cannot measure boring-agent mounts — docker inspect boring-agent failed: $agent_mounts"
    shared_bad=1
else
    agent_mount_n=0
    while IFS= read -r mount_src; do
        [ -n "$mount_src" ] || continue
        agent_mount_n=$((agent_mount_n + 1))
        case "$mount_src" in
            */.claude/worktrees/*) bad "boring-agent mount sits under .claude/worktrees (deleted with its branch): $mount_src"; shared_bad=1 ;;
            *)
                if [ ! -e "$mount_src" ]; then
                    bad "boring-agent mount does not exist on this host: $mount_src"; shared_bad=1
                elif [ -d "$mount_src" ] && [ -f "$mount_src/.git" ]; then
                    bad "boring-agent mount is a git worktree (its .git is a file): $mount_src"; shared_bad=1
                elif [ -d "$mount_src" ] && [ -z "$(ls -A "$mount_src" 2>/dev/null)" ]; then
                    bad "boring-agent mount is an empty folder: $mount_src"; shared_bad=1
                fi
                ;;
        esac
    done <<EOF
$agent_mounts
EOF
    if [ "$agent_mount_n" -eq 0 ]; then
        bad "cannot measure boring-agent mounts — docker inspect listed no bind mount"
        shared_bad=1
    fi
fi
# A command that names a path and tests for it itself (`S=<path>; [[ -r $S ]] && … || …`) falls
# back by design: the probe says GUARDED for it, and that is a note, not a dead pointer.
if [ -n "$drudge_why" ]; then
    note_no_drudge
    shared_bad=1
    hook_paths="UNMEASURED"
    hook_rc=0
else
    hook_paths=$("$DRUDGE_BIN" doctor-probe hook-paths "$settings")
    hook_rc=$?
fi
case "$hook_paths" in
    UNMEASURED)
        ;;
    UNREADABLE*)
        bad "cannot measure hook paths — $settings is missing or not JSON (${hook_paths#UNREADABLE	})"
        shared_bad=1
        ;;
    *)
        if [ "$hook_rc" -ne 0 ] || ! printf '%s\n' "$hook_paths" | grep -q '^COUNT	'; then
            bad "cannot measure hook paths — the reader of $settings failed (exit $hook_rc)"
            shared_bad=1
        else
            hook_path_n=$(printf '%s\n' "$hook_paths" | sed -n 's/^COUNT	//p')
            hook_path_bad=0
            while IFS='	' read -r hook_kind hook_path; do
                case "$hook_kind" in
                    WORKTREE) bad "Claude hook command names a path under .claude/worktrees: $hook_path"; shared_bad=1; hook_path_bad=$((hook_path_bad + 1)) ;;
                    MISSING) bad "Claude hook command names a file that does not exist: $hook_path"; shared_bad=1; hook_path_bad=$((hook_path_bad + 1)) ;;
                    GUARDED) warn "Claude hook command names $hook_path, which does not exist — the command tests for it and falls back, so it still runs" ;;
                esac
            done <<EOF
$hook_paths
EOF
            [ "$hook_path_bad" -eq 0 ] && ok "Claude hook commands: $hook_path_n absolute path(s), none under .claude/worktrees or missing"
        fi
        ;;
esac
if [ "$shared_bad" -eq 1 ]; then
    failed_shared=1
else
    ok "shared paths: boring-agent mounts ($agent_mount_n bind) are real, filled, non-worktree folders"
fi

if [ "$FIX" -eq 1 ]; then
    echo
    echo "Applying fixes..."
    [ "$failed_env" -eq 1 ] && fix_env
    [ "$failed_hooks" -eq 1 ] && fix_hooks
    [ "$failed_engine" -eq 1 ] && fix_engine
    [ "$failed_ollama" -eq 1 ] && fix_ollama
    [ "$failed_containers" -eq 1 ] && fix_containers
    # A stalled queue, a failing hermes job and a worktree-pointing path are all decisions about
    # someone's folders; --fix deletes and rewrites none of them.
    [ "$failed_queue" -eq 1 ] || [ "$failed_cron" -eq 1 ] || [ "$failed_shared" -eq 1 ] && echo "  → distill stall alarms (d7): read the ✗ lines above and fix the named folder or job yourself (--fix repairs none of them)"
    echo
    echo "Re-running doctor to verify..."
    if [ "$STRICT" -eq 1 ]; then
        exec "$0" --strict
    fi
    exec "$0"
fi

echo
if [ "$STRICT" -eq 1 ]; then
    failures="${failed_env}${failed_hooks}${failed_hookprobe}${failed_engine}${failed_ollama}${failed_containers}${failed_note}${failed_marker}${failed_codex}${failed_resolution}${failed_freshness}${failed_midpoint}${failed_maintenance}${failed_card}${failed_eventlog}${failed_graph}${failed_queue}${failed_cron}${failed_shared}${failed_wiring}"
    # Pass = every flag is 0. Counting zeros by hand broke when a flag was removed (C-PORT-S4).
    if [ -n "$failures" ] && [ -z "$(printf '%s' "$failures" | tr -d 0)" ]; then
        ok "readiness: all doctor checks passed — briefing/write-door dependencies are ready."
        log_doctor_event ok
        exit 0
    fi
    bad "readiness: one or more doctor checks failed — do not rely on tomorrow's briefing until fixed."
    log_doctor_event failed
    exit 1
fi

if [ "$drudge_down" -eq 0 ]; then
    ok "doctor: drudge is up — the write door is open."
    log_doctor_event ok
    exit 0
fi
bad "doctor: drudge is DOWN — sessions are silently dropped until it's back up."
log_doctor_event failed
exit 1
