#!/bin/sh
# doctor's vector index parity line (d5e): on backend=surreal the host CLI's `vector-check` compares
# pg and Surreal before the cutover and checks Surreal against itself after it; wrong or
# unmeasurable is red, pgvector is an information line. The host CLI is a stub keyed on FAKE_VC; the
# real binary against real stores is drudge/tests/vector_fill_guard.rs (db-tests.yml).
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d)"
# A healthy engine: with an unreachable one `failed_engine` is 1 whatever the parity line does.
. "$ROOT/scripts/lib/stub_port.sh"
python3 "$ROOT/scripts/lib/health_stub.py" '{"status":"ok","vector":true,"sync":"idle","corpus_count":5,"db_healthy":true}' "$tmp/health.port" &
srv=$!
trap 'kill "$srv" 2>/dev/null; rm -rf "$tmp"' EXIT
stub_url="http://127.0.0.1:$(await_stub_port "$tmp/health.port")"
fails=0
passes=0
pass() { echo "ok - $1"; passes=$((passes + 1)); }
fail() { echo "FAIL: $1"; fails=$((fails + 1)); }

boring="$tmp/boring"
mkdir -p "$boring/drudge/target/release" "$tmp/home" "$tmp/fakebin" "$tmp/mut"
ln -s "$ROOT/scripts/lib" "$tmp/mut/lib"

. "$ROOT/scripts/lib/fake_host_cli.sh"
write_host_cli "$boring/drudge/target/release/drudge" 'case "${1:-} ${2:-} ${3:-}" in
  "events record doctor") printf "%s\n" "$*" > "$HOME/doctor-event"; exit 0 ;;
esac
[ "${1:-}" = vector-check ] || FAKE_VC=passthrough
case "$FAKE_VC" in
  passthrough) ;;
  pg) echo "backend=pgvector — 해당 없음 (대조는 backend=surreal 일 때만)" ;;
  same)
    echo "chunk: pg rows=3 hash=aa | surreal rows=3 hash=aa | same"
    echo "claim(open): pg rows=2 hash=bb | surreal rows=2 hash=bb | same" ;;
  diff)
    echo "chunk: pg rows=3 hash=aa | surreal rows=2 hash=cc | DIFFERENT"
    echo "claim(open): pg rows=2 hash=bb | surreal rows=2 hash=bb | same"
    echo "Error: vector-check: pg 와 surreal 의 행 수 또는 id 집합 해시가 다름" >&2
    exit 1 ;;
  fail)
    echo "Error: BORING_VECTOR is off" >&2
    exit 1 ;;
  after)
    echo "전환 뒤 — pg 는 더 안 쓰이므로 대조하지 않고 Surreal 안에서 봄: document 3 | claim(open) 어긋남 0 | 맞음" ;;
  after_broken)
    echo "전환 뒤 — pg 는 더 안 쓰이므로 대조하지 않고 Surreal 안에서 봄: document 3 | claim(open) 어긋남 1 | 어긋남"
    echo "Error: vector-check: Surreal 이 위 줄대로 성하지 않음" >&2
    exit 1 ;;
  after_empty)
    echo "전환 뒤 — pg 는 더 안 쓰이므로 대조하지 않고 Surreal 안에서 봄: document 0 | claim(open) 어긋남 0 | 못 잼: 빈 표가 있음"
    exit 1 ;;
  diff_unread)
    echo "chunk: pg rows=3 hash=aa | surreal rows=2 hash=cc | DIFFERENT"
    echo "Error: vector-check 못 잼: claim_row 읽기 실패" >&2
    exit 1 ;;
  mute) echo "[vector] backend=surreal (http://127.0.0.1:8000)" ;;
esac
[ "$FAKE_VC" = passthrough ] || exit 0'
printf '#!/bin/sh\nexit 0\n' > "$tmp/fakebin/docker"
chmod +x "$tmp/fakebin/docker"

run_doctor() { # <FAKE_VC> [doctor.sh]
    script="${2:-$ROOT/scripts/doctor.sh}"
    rm -f "$tmp/home/doctor-event"
    env HOME="$tmp/home" BORING_HOME="$boring" BORING_URL="$stub_url" \
        DOOR_URL="http://127.0.0.1:1" PATH="$tmp/fakebin:$PATH" DOCKER_BIN="$tmp/fakebin/docker" \
        BORING_SKIP_LEDGER_PROBE=1 BORING_SKIP_CONFIG_PROBE=1 FAKE_VC="$1" \
        sh "$script" 2>&1 || true
}
vc_line() { printf '%s\n' "$1" | grep -E 'vector index parity' || true; }
# The flag of the last run, as doctor recorded it: `--strict` fails on it, the line alone does not.
engine_flag() { sed -n 's/.*failed_engine=\([01]\).*/\1/p' "$tmp/home/doctor-event" 2>/dev/null || true; }
# POSIX in-place substitute for the mutants (CI has no sd): subst <file> <sed-script>
subst() { sed "$2" "$1" > "$1.new" && mv "$1.new" "$1"; }

# 1. control: pgvector -> an information line, not red
line="$(vc_line "$(run_doctor pg)")"
case "$line" in
    "✓ vector index parity: backend=pgvector — 해당 없음"*) pass "1 pgvector is an information line" ;;
    *) fail "1 pgvector — got: ${line:-<no line>}" ;;
esac

# 2. control: surreal, both tables the same -> green with the counts
line="$(vc_line "$(run_doctor same)")"
case "$line" in
    "✓ vector index parity: chunk: pg rows=3"*"| same claim(open): pg rows=2"*"| same"*) pass "2 surreal in step is green, with both tables" ;;
    *) fail "2 surreal in step — got: ${line:-<no line>}" ;;
esac

# 3. violation: surreal behind pg -> red, naming the table that differs
line="$(vc_line "$(run_doctor diff)")"
case "$line" in
    "✗ vector index parity — chunk: pg rows=3"*"DIFFERENT"*) pass "3 surreal behind pg is red" ;;
    *) fail "3 surreal behind pg — got: ${line:-<no line>}" ;;
esac

# 4. cannot measure (the command itself fails): red with the reason
line="$(vc_line "$(run_doctor fail)")"
case "$line" in
    "✗ cannot measure vector index parity (못 잼) — Error: BORING_VECTOR is off"*) pass "4 a failing check is 못 잼 red with its reason" ;;
    *) fail "4 failing check — got: ${line:-<no line>}" ;;
esac

# 4b. after the cutover: sound is green, broken is red, an empty store and an answer without a
# verdict (exit 0, nothing but the startup line) are 못 잼, not green
line="$(vc_line "$(run_doctor after)")"
case "$line" in
    "✓ vector index parity: 전환 뒤"*"맞음"*) pass "4b after the cutover, sound is green" ;;
    *) fail "4b after the cutover, sound — got: ${line:-<no line>}" ;;
esac
line="$(vc_line "$(run_doctor after_broken)")"
case "$line" in
    "✗ vector index parity — 전환 뒤"*"| 어긋남"*) pass "4b after the cutover, broken is red" ;;
    *) fail "4b after the cutover, broken — got: ${line:-<no line>}" ;;
esac
# diff_unread: the check had printed a difference before it found it could not finish.
for unread in after_empty mute diff_unread; do
    line="$(vc_line "$(run_doctor "$unread")")"
    case "$line" in
        "✗ cannot measure vector index parity (못 잼) — "*) pass "4b $unread is 못 잼 red" ;;
        *) fail "4b $unread — got: ${line:-<no line>}" ;;
    esac
done

# 4c. every red of this line also raises the flag readiness fails on; green leaves it alone
for scene in same:0 after:0 diff:1 after_broken:1 fail:1 after_empty:1 mute:1 diff_unread:1; do
    run_doctor "${scene%:*}" >/dev/null
    flag="$(engine_flag)"
    if [ "$flag" = "${scene#*:}" ]; then
        pass "4c ${scene%:*} records failed_engine=$flag"
    else
        fail "4c ${scene%:*} — failed_engine='$flag', wanted ${scene#*:}"
    fi
done

# 5. cannot measure (no binary) while boring.json asks for surreal: red
mv "$boring/drudge/target/release/drudge" "$tmp/drudge.off"
echo '{"schema_version": 2, "vector": {"backend": "surreal"}}' > "$boring/boring.json"
line="$(vc_line "$(run_doctor same)")"
case "$line" in
    "✗ cannot measure vector index parity"*"host CLI"*) pass "5 no binary + surreal configured is red" ;;
    *) fail "5 no binary + surreal — got: ${line:-<no line>}" ;;
esac

# 6. control: no binary, boring.json without surreal -> not applicable
echo '{"schema_version": 2, "vector": {"backend": "pgvector"}}' > "$boring/boring.json"
line="$(vc_line "$(run_doctor same)")"
case "$line" in
    "✓ vector index parity: backend=pgvector — 해당 없음"*) pass "6 no binary + pgvector is not applicable" ;;
    *) fail "6 no binary + pgvector — got: ${line:-<no line>}" ;;
esac
mv "$tmp/drudge.off" "$boring/drudge/target/release/drudge"
rm "$boring/boring.json"

# Mutants run on copies of doctor.sh; each must flip a verdict above.
# A: a difference rendered as ok -> case 3 must stop being red.
cp "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh"
subst "$tmp/mut/doctor.sh" 's/bad "vector index parity/ok "vector index parity/'
cmp -s "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh" && echo "mutation A: not applied"
line="$(vc_line "$(run_doctor diff "$tmp/mut/doctor.sh")")"
case "$line" in
    "✓ "*) pass "mutation A: difference as ok turns case 3 non-red" ;;
    *) fail "mutation A: survived — $line" ;;
esac

# B: exit status of the check ignored -> case 3 must stop being red (one table of it is the same).
cp "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh"
subst "$tmp/mut/doctor.sh" 's/if vector_out="$("$vector_cli" vector-check 2>&1)"; then/vector_out="$("$vector_cli" vector-check 2>\&1)" || true; if true; then/'
cmp -s "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh" && echo "mutation B: not applied"
line="$(vc_line "$(run_doctor diff "$tmp/mut/doctor.sh")")"
case "$line" in
    "✓ "*) pass "mutation B: ignoring the exit status turns case 3 non-red" ;;
    *) fail "mutation B: survived — $line" ;;
esac

# D: an exit 0 without a verdict taken as a pass -> case 4b mute must stop being red.
cp "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh"
subst "$tmp/mut/doctor.sh" 's/^    vector_verdict=unread$/    vector_verdict=good/'
cmp -s "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh" && echo "mutation D: not applied"
line="$(vc_line "$(run_doctor mute "$tmp/mut/doctor.sh")")"
case "$line" in
    "✓ "*) pass "mutation D: no verdict as ok turns case 4b non-red" ;;
    *) fail "mutation D: survived — $line" ;;
esac

# E: 못 잼 not told apart from a difference -> case 4b diff_unread must read as broken.
cp "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh"
subst "$tmp/mut/doctor.sh" '/^            \*"못 잼"\*) ;;$/d'
cmp -s "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh" && echo "mutation E: not applied"
line="$(vc_line "$(run_doctor diff_unread "$tmp/mut/doctor.sh")")"
case "$line" in
    "✗ vector index parity — "*) pass "mutation E: without the 못 잼 branch case 4b diff_unread reads as broken" ;;
    *) fail "mutation E: survived — $line" ;;
esac

# F: 못 잼 printed red without its flag -> case 4c must see 0.
cp "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh"
subst "$tmp/mut/doctor.sh" 's/\(vector-check answered nothing}"\); failed_engine=1/\1/'
cmp -s "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh" && echo "mutation F: not applied"
run_doctor mute "$tmp/mut/doctor.sh" >/dev/null
if [ "$(engine_flag)" = 0 ]; then
    pass "mutation F: 못 잼 without its flag turns case 4c mute to 0"
else
    fail "mutation F: survived — failed_engine='$(engine_flag)'"
fi

# C: cannot-measure (no binary) rendered as ok -> case 5 must stop being red.
mv "$boring/drudge/target/release/drudge" "$tmp/drudge.off"
echo '{"schema_version": 2, "vector": {"backend": "surreal"}}' > "$boring/boring.json"
cp "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh"
subst "$tmp/mut/doctor.sh" 's/bad "cannot measure vector index parity/ok "cannot measure vector index parity/'
cmp -s "$ROOT/scripts/doctor.sh" "$tmp/mut/doctor.sh" && echo "mutation C: not applied"
line="$(vc_line "$(run_doctor same "$tmp/mut/doctor.sh")")"
case "$line" in
    "✓ cannot measure"*) pass "mutation C: cannot-measure as ok turns case 5 non-red" ;;
    *) fail "mutation C: survived — $line" ;;
esac

if [ "$fails" -eq 0 ]; then
    echo "vector-parity doctor guardrails: $passes passed, 0 failed."
    exit 0
fi
echo "vector-parity doctor guardrails: $fails failed."
exit 1
