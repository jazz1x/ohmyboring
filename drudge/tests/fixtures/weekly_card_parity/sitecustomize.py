"""Test-only: put on PYTHONPATH by tests/weekly_card_parity.rs, never imported anywhere else.

Python reads three environment names that no shipped run sets, each doing what the Rust side's
fake does by other means:
  WEEKLY_PARITY_NOW         pin datetime.now() (the pins' clock, src/ohmyboring/weekly/pin_fakes)
  BORING_SLACK_API_URL      point slack_sdk's WebClient at the fake Slack (Rust reads this name itself)
  WEEKLY_PARITY_JOIN_CLAMP  cap Thread.join() so a hung engine reaches the 300 s notice in seconds
"""

import datetime
import os
import socket
import threading

# Fail closed: whatever else goes wrong in this shim, nothing here may reach beyond this machine.
_connect = socket.socket.connect


def _loopback_only(self, address):
    host = address[0] if isinstance(address, tuple) else address
    if host not in ("127.0.0.1", "::1", "localhost"):
        raise OSError(f"weekly_card_parity: refusing to connect to {host}")
    return _connect(self, address)


socket.socket.connect = _loopback_only

_now = os.environ.get("WEEKLY_PARITY_NOW")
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

_clamp = os.environ.get("WEEKLY_PARITY_JOIN_CLAMP")
if _clamp:
    _join = threading.Thread.join

    def _short_join(self, timeout=None):
        return _join(self, float(_clamp) if timeout is not None else None)

    threading.Thread.join = _short_join
