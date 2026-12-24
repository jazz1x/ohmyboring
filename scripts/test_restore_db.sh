#!/bin/sh
# Guardrail tests for restore-db.sh — the destructive DB restore path.
# restore-db.sh drops + recreates the live database, so a bad/empty/missing backup must NEVER reach
# the drop step (a wiped DB with nothing to restore = data loss). These tests run offline with a stub
# `docker` on PATH that records every invocation; we assert the command ORDER, not a real Postgres.
#
# Owned guardrails:
#   1. Empty (0-byte) backup → ABORT before any dropdb.
#   2. Unreadable archive (pg_restore -l fails) → ABORT before any dropdb.
#   3. Missing backup → exit 1, no dropdb.
#   4. User declines the prompt → no dropdb.
#   5. Valid backup + confirm → validation (pg_restore -l) runs BEFORE dropdb.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$ROOT/scripts/restore-db.sh"
PASS=0
FAIL=0

check() { # desc, condition-result(0/1)
  if [ "$2" = 0 ]; then echo "ok - $1"; PASS=$((PASS + 1)); else echo "FAIL - $1"; FAIL=$((FAIL + 1)); fi
}

setup() { # creates a tmp workspace with a stub `docker`; sets STUB_LOG / STUB_BIN
  WORK="$(mktemp -d)"
  STUB_LOG="$WORK/calls.log"
  STUB_BIN="$WORK/bin"
  mkdir -p "$STUB_BIN"
  : > "$STUB_LOG"
  cat > "$STUB_BIN/docker" <<STUB
#!/bin/sh
echo "\$*" >> "$STUB_LOG"
case "\$*" in
  "compose version") echo "Docker Compose version v2.29.0"; exit 0 ;;
  *"pg_restore -l"*) exit \${STUB_PGRESTORE_L_RC:-0} ;;
  *"pg_restore -U"*) [ -z "\${STUB_SIGNAL:-}" ] || kill -"\$STUB_SIGNAL" "\$PPID"; exit \${STUB_RESTORE_RC:-0} ;;
  *"FROM document"*) echo "\${STUB_DOCS-41}" ;;
  *"SELECT oid"*) echo 7 ;;
  *"WHERE oid"*) echo boring_restore ;;
  *"datname = 'boring_prev'"*) echo "\${STUB_PREV-0}" ;;
  *"FROM pg_database"*) echo 1 ;;
  *RENAME*) exit \${STUB_SWAP_RC:-0} ;;
  ps\ *) printf '%s' "\${STUB_ENGINE-abc}" ;;
  *) exit 0 ;;
esac
STUB
  cat > "$STUB_BIN/uv" <<'STUB'
#!/bin/sh
[ "${STUB_BACKEND:-pgvector}" != unreadable ] || exit 1
echo "${STUB_BACKEND:-pgvector}"
STUB
  chmod +x "$STUB_BIN/docker" "$STUB_BIN/uv"
}

engine_started() { grep -q "start boring-drudge" "$STUB_LOG"; }

restored_on() { # backend
  setup
  printf 'realish' > "$WORK/ok.dump"
  RC=0; FILE="$WORK/ok.dump" STUB_PGRESTORE_L_RC=0; STUB_BACKEND="$1"; export STUB_BACKEND; run "y"
  unset STUB_BACKEND
}

teardown() { rm -rf "$WORK"; }

run() { # stdin_answer ; runs restore with stub docker on PATH; sets RC
  printf '%s\n%s\n' "$1" "${SECOND:-$1}" | PATH="$STUB_BIN:$PATH" STUB_PGRESTORE_L_RC="${STUB_PGRESTORE_L_RC:-0}" \
    FILE="${FILE:-}" BORING_BACKUP_DIR="$WORK/backups" sh "$SCRIPT" >"$WORK/out" 2>&1 || RC=$?
  RC="${RC:-0}"
}

dropdb_called() { grep -q "dropdb" "$STUB_LOG"; }

# --- 1. empty backup → abort before dropdb -----------------------------------
setup
: > "$WORK/empty.dump"  # 0 bytes
RC=0; FILE="$WORK/empty.dump" STUB_PGRESTORE_L_RC=0; run "y"
{ [ "$RC" = 1 ] && ! dropdb_called; }; check "empty backup aborts before dropdb" $?
teardown

# --- 2. unreadable archive (pg_restore -l fails) → abort before dropdb --------
setup
printf 'garbage' > "$WORK/bad.dump"  # non-empty but not a valid archive
RC=0; FILE="$WORK/bad.dump" STUB_PGRESTORE_L_RC=1; run "y"
{ [ "$RC" = 1 ] && ! dropdb_called; }; check "unreadable archive aborts before dropdb" $?
teardown

# --- 3. missing backup → exit 1, no dropdb -----------------------------------
setup
mkdir -p "$WORK/backups"  # empty dir, no FILE
RC=0; FILE="" STUB_PGRESTORE_L_RC=0; run "y"
{ [ "$RC" = 1 ] && ! dropdb_called; }; check "missing backup exits 1, no dropdb" $?
teardown

# --- 4. user declines prompt → no dropdb -------------------------------------
setup
printf 'realish' > "$WORK/ok.dump"
RC=0; FILE="$WORK/ok.dump" STUB_PGRESTORE_L_RC=0; run "n"
{ [ "$RC" = 0 ] && ! dropdb_called; }; check "declined prompt does not drop" $?
teardown

# --- 5. valid backup + confirm → validate BEFORE dropdb ----------------------
setup
printf 'realish' > "$WORK/ok.dump"
RC=0; FILE="$WORK/ok.dump" STUB_PGRESTORE_L_RC=0; run "y"
val_line=$(grep -n "pg_restore -l" "$STUB_LOG" | head -1 | cut -d: -f1)
drop_line=$(grep -n "dropdb" "$STUB_LOG" | head -1 | cut -d: -f1)
{ [ "$RC" = 0 ] && [ -n "$val_line" ] && [ -n "$drop_line" ] && [ "$val_line" -lt "$drop_line" ]; }
check "validation runs before dropdb on confirm" $?
teardown

restored_on pgvector
{ [ "$RC" = 0 ] && engine_started; }; check "pgvector: the engine is started again" $?
teardown

restored_on surreal
{ [ "$RC" = 0 ] && ! engine_started && grep -q "make restore-surreal" "$WORK/out" && grep -q "docker compose up -d boring-drudge" "$WORK/out"; }
check "surreal: the engine stays stopped and the next steps are named" $?
teardown

restored_on unreadable
{ [ "$RC" = 0 ] && ! engine_started && grep -q "docker compose up -d boring-drudge" "$WORK/out"; }
check "unknown backend: the engine stays stopped" $?
teardown

live_dropped() { grep -Eq "dropdb .* boring$" "$STUB_LOG"; }
swapped() { grep -q "RENAME" "$STUB_LOG"; }

restore_with() { # NAME=VALUE for the stubs
  setup
  printf 'realish' > "$WORK/ok.dump"
  RC=0; FILE="$WORK/ok.dump" STUB_PGRESTORE_L_RC=0; export "$1"; run "y"
  unset "${1%%=*}"
}

restore_with STUB_DOCS=41
{ [ "$RC" = 0 ] && swapped && ! live_dropped \
  && [ "$(grep -n 'pg_restore -U boring -d boring_restore' "$STUB_LOG" | cut -d: -f1)" -lt "$(grep -n RENAME "$STUB_LOG" | cut -d: -f1)" ]; }
check "the dump goes into boring_restore before the swap; boring is never dropped" $?
teardown

restore_with STUB_DOCS=0
{ [ "$RC" = 0 ] && swapped; }
check "a whole backup with 0 documents is swapped in after the confirmation" $?
teardown

restore_with STUB_PREV=1
{ [ "$RC" != 0 ] && ! dropdb_called && ! swapped && ! grep -q "stop boring-drudge" "$STUB_LOG"; }
check "boring_prev present: refused, nothing dropped, the engine not stopped" $?
teardown

restore_with SECOND=n
{ [ "$RC" != 0 ] && ! swapped && engine_started; }
check "the swap declined: nothing renamed, the engine started again" $?
teardown

restore_with STUB_DOCS=41
{ grep -q "pg_restore -U .*--exit-on-error" "$STUB_LOG" && [ "$RC" = 0 ]; }
check "the restore stops at its first error" $?
teardown

for signal in TERM HUP INT; do
  restore_with STUB_SIGNAL=$signal
  { [ "$RC" != 0 ] && ! swapped && engine_started && grep -q "dropdb .* boring_restore" "$STUB_LOG"; }
  check "$signal during the restore: the scratch database dropped, the engine started again" $?
  teardown
done

for broken in STUB_RESTORE_RC=1 STUB_DOCS=; do
  restore_with "$broken"
  { [ "$RC" != 0 ] && ! swapped && ! live_dropped && engine_started && grep -q "dropdb .* boring_restore" "$STUB_LOG"; }
  check "$broken: no swap, the scratch database dropped, the engine started again" $?
  teardown
done

restore_with STUB_SWAP_RC=1
{ [ "$RC" != 0 ] && ! live_dropped && engine_started; }
check "a failed swap: the engine started again" $?
teardown

setup
printf 'realish' > "$WORK/ok.dump"
RC=0; FILE="$WORK/ok.dump" STUB_PGRESTORE_L_RC=0; STUB_RESTORE_RC=1; STUB_ENGINE=; export STUB_RESTORE_RC STUB_ENGINE; run "y"
unset STUB_RESTORE_RC STUB_ENGINE
{ [ "$RC" != 0 ] && ! engine_started; }
check "an engine that was stopped stays stopped after a failure" $?
teardown

echo
echo "restore-db guardrails: $PASS passed, $FAIL failed."
[ "$FAIL" = 0 ]
