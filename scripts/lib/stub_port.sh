#!/bin/sh
# Shared by the shell tests that start scripts/lib/{events,health}_stub.py.
#
# A stub binds port 0 (the kernel picks a free one) and writes the port it got to the file named
# by its last argument. A fixed number collides the moment two `make guard` runs share a machine
# (two worktrees, a worktree and a pre-push hook): the second stub dies on "address in use" and
# the test goes red for a reason the change under test did not cause.
#
#   rm -f "$f"; python3 "$STUB" ... "$f" & pid=$!
#   port="$(await_stub_port "$f")" || <caller's own failure idiom>
#
# POSIX tools only (CI runner has no rg/fd/sd).

# await_stub_port <port-file> — print the port once the stub has published it AND answered a GET
# there; nonzero after ~6s (file) or ~2s (answer). The probe matters: scenes that expect "nobody
# answers" or "answers 500" stay green on a wrong port, so a port that was published but never
# served has to fail here, loudly, not later as a pass.
await_stub_port() {
    _asp_file="$1"
    _asp_port=""
    for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30; do
        if [ -s "$_asp_file" ]; then
            _asp_port="$(cat "$_asp_file")"
            break
        fi
        sleep 0.2
    done
    if [ -z "$_asp_port" ]; then
        echo "FAIL: stub did not publish its port to $_asp_file" >&2
        return 1
    fi
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        if curl -s -m1 -o /dev/null "http://127.0.0.1:$_asp_port/"; then
            echo "$_asp_port"
            return 0
        fi
        sleep 0.2
    done
    echo "FAIL: stub on $_asp_port did not answer" >&2
    return 1
}
