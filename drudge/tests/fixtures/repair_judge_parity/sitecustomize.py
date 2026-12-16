"""Test-only: put on PYTHONPATH by tests/repair_judge_parity.rs, never imported anywhere else.

The repair judge reads one environment name no shipped run sets:
  REPAIR_JUDGE_PARITY_NOW   pin datetime.now(), so the rows both sides write carry the same time
and, whatever else goes wrong in this shim, nothing here may connect beyond this machine.
"""

import datetime
import os
import socket

_connect = socket.socket.connect


def _loopback_only(self, address):
    host = address[0] if isinstance(address, tuple) else address
    if host not in ("127.0.0.1", "::1", "localhost"):
        raise OSError(f"repair_judge_parity: refusing to connect to {host}")
    return _connect(self, address)


socket.socket.connect = _loopback_only

_now = os.environ.get("REPAIR_JUDGE_PARITY_NOW")
if _now:
    _real = datetime.datetime
    _fixed = _real.fromisoformat(_now)

    class _Frozen(_real):
        @classmethod
        def now(cls, tz=None):
            return _fixed.astimezone(tz) if tz else _fixed.replace(tzinfo=None)

    datetime.datetime = _Frozen
