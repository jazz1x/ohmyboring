"""Test-only: put on PYTHONPATH by tests/morning_post_parity.rs, never imported anywhere else.

The posting card reads two environment names no shipped run sets:
  MORNING_POST_PARITY_NOW   pin datetime.now(), so the day the card guards and writes is the same on both sides
  BORING_SLACK_API_URL      point slack_sdk's WebClient at the fake Slack (Rust reads this name itself)
and, whatever else goes wrong in this shim, nothing here may connect beyond this machine.
"""

import datetime
import os
import socket

_connect = socket.socket.connect


def _loopback_only(self, address):
    host = address[0] if isinstance(address, tuple) else address
    if host not in ("127.0.0.1", "::1", "localhost"):
        raise OSError(f"morning_post_parity: refusing to connect to {host}")
    return _connect(self, address)


socket.socket.connect = _loopback_only

_now = os.environ.get("MORNING_POST_PARITY_NOW")
if _now:
    _real = datetime.datetime
    _fixed = _real.fromisoformat(_now)

    class _Frozen(_real):
        @classmethod
        def now(cls, tz=None):
            return _fixed.astimezone(tz) if tz else _fixed.replace(tzinfo=None)

    datetime.datetime = _Frozen

_slack = os.environ.get("BORING_SLACK_API_URL")
if _slack:
    from slack_sdk.web.base_client import BaseClient

    _init = BaseClient.__init__

    def _init_at_fake(self, *args, **kwargs):
        _init(self, *args, **kwargs)
        self.base_url = _slack.rstrip("/") + "/"

    BaseClient.__init__ = _init_at_fake
