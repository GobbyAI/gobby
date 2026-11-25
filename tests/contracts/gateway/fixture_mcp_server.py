"""The gateway corpus's proxied stdio MCP server (stub).

The isolated daemon launches this file as ``@python@ -I @fixtures@/gateway/fixture_mcp_server.py``,
so it imports nothing from the checkout's ``tests`` package. The recording commit gives it its
tools: ``echo``, ``big``, ``big_exempt``, ``fail_once``, ``always_fail``, ``after_fails``,
``blocked_tool`` and ``rewrite_me``. Until then it serves no tool and exits at once.
"""

from __future__ import annotations

TOOL_NAMES: tuple[str, ...] = ()


def main() -> int:
    """Serve the fixture tools over stdio until the client closes; the stub serves none."""
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
