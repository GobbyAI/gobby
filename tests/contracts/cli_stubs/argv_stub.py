"""The argv-capturing stand-in for one external tool a CLI case may reach.

Each stub in a CLI sandbox's stub directory runs ``python -I argv_stub.py <tool> <capture> ...``.
It appends one JSON line ``{"tool", "argv"}`` (the arguments after the tool's own name) to the
capture file and exits 0. It prints nothing, binds no port, and starts no other process.
"""

from __future__ import annotations

import json
import sys


def main(arguments: list[str]) -> int:
    tool, capture, *argv = arguments
    line = json.dumps({"tool": tool, "argv": argv}, ensure_ascii=False) + "\n"
    with open(capture, "a", encoding="utf-8") as handle:
        handle.write(line)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
