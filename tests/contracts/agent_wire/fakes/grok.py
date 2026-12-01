"""Scripted fake ``grok`` agent: the ACP JSON-RPC the ACP client drives.

It walks the session script (see ``loader``) for ``grok agent ... stdio``, which the client runs
under the child supervisor with the supervisor's inherited stdio.
"""

from __future__ import annotations

import sys

from tests.contracts.agent_wire.loader import run_fake


def main() -> int:
    return run_fake("grok", sys.argv, sys.stdin, sys.stdout)


if __name__ == "__main__":
    raise SystemExit(main())
