"""Scripted fake ``codex`` agent: the app-server JSON-RPC the Codex client drives.

It walks the session script (see ``loader``) for ``codex [global args] app-server ...``.
"""

from __future__ import annotations

import sys

from tests.contracts.agent_wire.loader import run_fake


def main() -> int:
    return run_fake("codex", sys.argv, sys.stdin, sys.stdout)


if __name__ == "__main__":
    raise SystemExit(main())
