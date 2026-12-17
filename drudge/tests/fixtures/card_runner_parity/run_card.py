"""The Python side of tests/card_runner_parity.rs: the real card_runner.run_card, with one card's
program swapped for a fake. argv: <name> <label> [<fake program>]. Nothing else is changed."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "agents" / "hermes"))

import card_runner  # noqa: E402

name, label = sys.argv[1], sys.argv[2]
if len(sys.argv) > 3:
    card_runner.CARD_PROGRAMS[name] = Path(sys.argv[3])
sys.exit(card_runner.run_card(name, label))
