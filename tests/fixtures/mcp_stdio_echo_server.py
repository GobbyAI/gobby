"""Synthetic stdio MCP server for the gateway integration tests."""

from mcp.server.mcpserver import MCPServer


def echo_payload(payload: str) -> str:
    """Return the supplied payload."""
    return payload


def repeat_payload(payload: str, count: int = 2) -> str:
    """Return the supplied payload repeated count times."""
    return payload * count


def fail_when(path: str, fail: bool) -> str:
    """Raise for path when fail is true, and answer otherwise."""
    if fail:
        raise ValueError(f"the fixture failed on {path} as asked")
    return f"the fixture succeeded on {path}"


if __name__ == "__main__":
    server = MCPServer("fixture-echo")
    server.add_tool(echo_payload)
    server.add_tool(repeat_payload)
    server.add_tool(fail_when)
    server.run("stdio")
