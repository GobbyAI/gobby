"""The gateway corpus's proxied stdio MCP server.

The isolated daemon launches this file as ``@python@ -I @fixtures@/gateway/fixture_mcp_server.py``,
so it imports nothing from the checkout's ``tests`` package, only the ``mcp`` SDK. Its tools:

- ``echo`` returns its text;
- ``big`` returns ``n`` lowercase letters, one repeated letter, so the long run is no proof-shaped
  value; ``big_exempt`` returns the same under the name the startup config exempts from offload;
- ``fail_once`` fails on the first call for each distinct key and succeeds after it. The memory is
  this process's, which every case on one daemon shares; each case calls it with its own key;
- ``always_fail`` and ``after_fails`` always fail, so a tracker has an entry to write;
- ``blocked_tool`` and ``rewrite_me`` answer if reached; the corpus rules stop both before dispatch.
"""

from __future__ import annotations

from mcp.server.mcpserver import MCPServer
from mcp.server.mcpserver.exceptions import ToolError

SERVER_NAME = "corpus-stdio"
BIG_LETTER = "x"
TOOL_NAMES: tuple[str, ...] = (
    "echo",
    "big",
    "big_exempt",
    "fail_once",
    "always_fail",
    "after_fails",
    "blocked_tool",
    "rewrite_me",
)

_failed_keys: set[str] = set()


def big_text(n: int) -> str:
    """``n`` copies of one lowercase letter."""
    if n < 0:
        raise ToolError("n must not be negative")
    return BIG_LETTER * n


def fail_once_answer(key: str) -> str:
    """Fail the first call for ``key``; answer every later call for it."""
    if key not in _failed_keys:
        _failed_keys.add(key)
        raise ToolError(f"fail_once failed for key {key}")
    return f"fail_once succeeded for key {key}"


def build_server() -> MCPServer:
    """The fixture server with its eight tools registered."""
    server = MCPServer(SERVER_NAME, version="1.0.0", log_level="WARNING")

    @server.tool()
    def echo(text: str) -> str:
        """Return the text."""
        return text

    @server.tool()
    def big(n: int) -> str:
        """Return n lowercase letters."""
        return big_text(n)

    @server.tool()
    def big_exempt(n: int) -> str:
        """Return n lowercase letters under the offload-exempt name."""
        return big_text(n)

    @server.tool()
    def fail_once(key: str) -> str:
        """Fail the first call for a key, then succeed."""
        return fail_once_answer(key)

    @server.tool()
    def always_fail() -> str:
        """Always fail."""
        raise ToolError("always_fail failed")

    @server.tool()
    def after_fails() -> str:
        """Always fail; the after rule for this tool raises when it renders."""
        raise ToolError("after_fails failed")

    @server.tool()
    def blocked_tool() -> str:
        """Answer if reached; the message gate blocks it first."""
        return "blocked_tool reached"

    @server.tool()
    def rewrite_me(text: str = "") -> str:
        """Answer if reached; the before pass fails first."""
        return text

    return server


def main() -> int:
    """Serve the fixture tools over stdio until the client closes."""
    build_server().run("stdio")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
