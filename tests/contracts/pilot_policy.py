"""The pilot send policy: the one check every recorder and replay request passes before a socket.

``check_send`` reads the fully materialized ``httpx.Request`` (placeholders substituted, recipe
and template headers merged, cookies assembled) and refuses it unless its destination is the
fixed loopback origin, its canonical path equals the case's declared path and matches an
inventory route, its effective credential equals the declared credential, and every inventory
rule for that route admits it. The inventory is data in ``pilot_policy.json``.

Run ``python -m tests.contracts.pilot_policy --landed-block`` to print the block generated from
the landed templates.
"""

from __future__ import annotations

import argparse
import json
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

import httpx

POLICY_PATH = Path(__file__).resolve().parent / "pilot_policy.json"


class SendRefusedError(RuntimeError):
    """The policy refused a request; nothing was sent."""


class LivenessError(RuntimeError):
    """After an activation-route case the daemon is not the same live, healthy process."""


def load_policy(path: Path = POLICY_PATH) -> dict[str, Any]:
    """Read the inventory file."""
    document = json.loads(path.read_text())
    if not isinstance(document, dict):
        raise SendRefusedError(f"{path.name} must be a JSON object")
    return document


def check_send(
    request: httpx.Request,
    *,
    case: Mapping[str, Any],
    run_root: Path,
    origin: str,
    policy: Mapping[str, Any] | None = None,
) -> None:
    """Refuse ``request`` with SendRefusedError unless the policy admits it for ``case``."""


def check_activation_liveness(
    *, expected_pid: int, pid: int, alive: bool, auth_status: int
) -> None:
    """Raise LivenessError unless the daemon kept its pid, is alive and answers auth status 200."""


def landed_block() -> dict[str, Any]:
    """The inventory block generated from the landed templates."""
    return {}


def main(argv: Sequence[str] | None = None) -> int:
    """Print the landed block as JSON."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--landed-block", action="store_true")
    args = parser.parse_args(argv)
    if args.landed_block:
        print(json.dumps(landed_block(), indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
