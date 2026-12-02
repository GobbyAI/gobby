"""Synthetic stdio MCP server for the gateway integration tests."""

from mcp.server.mcpserver import MCPServer


def echo_payload(payload: str) -> str:
    """Return the supplied payload."""
    return payload


def repeat_payload(payload: str, count: int = 2) -> str:
    """Return the supplied payload repeated count times."""
    return payload * count


if __name__ == "__main__":
    server = MCPServer("fixture-echo")
    server.add_tool(echo_payload)
    server.add_tool(repeat_payload)
    server.run("stdio")
