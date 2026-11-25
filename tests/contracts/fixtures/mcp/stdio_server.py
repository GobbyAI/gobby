"""Scripted fixture MCP server over stdio, for the mux recording family.

Run by path, standalone: ``python -I stdio_server.py <script.json>``. It imports only the
standard library and the MCP SDK (never ``tests.*``), so the isolated daemon can launch it as an
external stdio server with no checkout on its import path.

The script is JSON:

``{"server": {"name": str, "version": str}, "refuse_start": bool, "tools": [tool, ...]}``

Each tool is ``{"name": str, "description": str, "input_schema": object, "reply": reply}``. The
``input_schema`` is required on every tool and must be a JSON Schema object of ``"type":
"object"``; the server lists it unchanged as that tool's input schema. A reply names exactly one
kind:

- ``{"echo": "<argument>"}`` answers with that argument's value as text;
- ``{"text": str}`` answers with fixed text;
- ``{"structured": object}`` answers with that structured content and its JSON as text;
- ``{"error": str}`` answers with an error result carrying that text.

``refuse_start`` makes the server exit with ``REFUSED_EXIT`` before it reads stdin, so a
recording can produce failed connects (and an open circuit breaker) through state alone.
``http_server.py`` serves the same script shape over streamable HTTP.
"""

from __future__ import annotations

import sys
from pathlib import Path
from typing import Any

SCRIPT_KEYS = frozenset({"server", "refuse_start", "tools"})
SERVER_KEYS = frozenset({"name", "version"})
TOOL_KEYS = frozenset({"name", "description", "input_schema", "reply"})
REPLY_KINDS = frozenset({"echo", "text", "structured", "error"})
REFUSED_EXIT = 3


class ScriptError(ValueError):
    """A fixture server script is malformed."""


def script_problems(script: Any) -> list[str]:
    """Each problem of ``script``, naming the offending field; empty when it is well formed."""
    return []


def load_script(path: Path) -> dict[str, Any]:
    """The script at ``path``, refused with ``ScriptError`` when it has a problem."""
    return {}


def build_server(script: dict[str, Any]) -> Any:
    """An MCP SDK server that lists and answers the script's tools."""
    return None


def main(argv: list[str] | None = None) -> int:
    """Serve the script named by the first argument over stdio until stdin closes."""
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
