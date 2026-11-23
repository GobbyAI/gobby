"""Scripted fake ``claude`` agent: the stream-json control protocol the Claude SDK drives.

It answers the SDK's ``-v`` version probe with a version of at least 2.0.0 and writes no capture
for it. Every other invocation walks the session script (see ``loader``).
"""

from __future__ import annotations

import sys

from tests.contracts.agent_wire.loader import run_fake


def main() -> int:
    return run_fake("claude", sys.argv, sys.stdin, sys.stdout)


if __name__ == "__main__":
    raise SystemExit(main())
