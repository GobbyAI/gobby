"""Pins the worker op table to the recovery order contract (tests/contracts/recovery_order.json).

The contract names each R3 slot's op from the start; ``filled`` turns true at the checkpoint
whose fill commit sets the compiled ``python_op``. A filled op must be registered, and every
registered recovery op must belong to a slot of the order.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from gobby.worker.ops import OPS

CONTRACT_PATH = Path(__file__).resolve().parent / "recovery_order.json"
RECOVERY_PREFIX = "recovery."
# The recovery op that serves no slot of its own; registered by a later commit.
SLOTLESS_RECOVERY_OPS = frozenset({"recovery.fenced_run_ids"})


def _order() -> list[dict[str, Any]]:
    contract = json.loads(CONTRACT_PATH.read_text(encoding="utf-8"))
    order = contract["order"]
    assert isinstance(order, list)
    return order


def test_every_python_op_is_registered() -> None:
    filled = [entry["op"] for entry in _order() if entry["filled"]]
    assert filled, "the contract fills at least one slot"
    unregistered = [op for op in filled if op not in OPS]
    assert unregistered == []


def test_every_recovery_op_is_in_the_contract() -> None:
    named = {entry["op"] for entry in _order() if entry["op"] is not None}
    registered = {name for name in OPS if name.startswith(RECOVERY_PREFIX)}
    assert registered, "the worker registers recovery ops"
    assert registered - named - SLOTLESS_RECOVERY_OPS == set()
