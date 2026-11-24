"""Scripted fixture MCP server over streamable HTTP on a loopback port, for the mux family.

Run by path, standalone:
``python -I http_server.py --script <script.json> --port <n> --ready-file <path>``.
It serves the script shape of ``stdio_server.py`` (loaded from its sibling file by path, so the
process needs no ``tests.*`` import) at ``http://127.0.0.1:<port>/mcp``. Port 0 binds a free
port. Once the listener accepts connections the server writes its URL, and nothing else, to the
ready file, so a recorder knows the bound port before its first case.
"""

from __future__ import annotations

import sys
from pathlib import Path

HOST = "127.0.0.1"
MCP_PATH = "/mcp"


def server_url(port: int) -> str:
    """The streamable HTTP endpoint the server serves on ``port``."""
    return ""


def serve(script_path: Path, *, port: int, ready_file: Path) -> None:
    """Serve the script on ``port`` until the process is stopped; write the URL when ready."""
    return None


def main(argv: list[str] | None = None) -> int:
    """Parse ``--script``, ``--port`` and ``--ready-file`` and serve."""
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
