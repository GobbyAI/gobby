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

import json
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


def _server_problems(server: Any) -> list[str]:
    if not isinstance(server, dict):
        return ["server must be an object with a name and a version"]
    problems = [f"server.{key} is not a known key" for key in sorted(set(server) - SERVER_KEYS)]
    for key in sorted(SERVER_KEYS):
        if not isinstance(server.get(key), str) or not server.get(key):
            problems.append(f"server.{key} must be a non-empty string")
    return problems


def _reply_problems(reply: Any, label: str) -> list[str]:
    if not isinstance(reply, dict):
        return [f"{label}.reply must be an object naming exactly one reply kind"]
    problems = [
        f"{label}.reply kind {kind!r} is not one of {sorted(REPLY_KINDS)}"
        for kind in sorted(set(reply) - REPLY_KINDS)
    ]
    if len(reply) != 1:
        problems.append(f"{label}.reply must name exactly one reply kind, not {sorted(reply)}")
    for kind, value in reply.items():
        if kind == "structured" and not isinstance(value, dict):
            problems.append(f"{label}.reply structured content must be an object")
        elif kind in ("echo", "text", "error") and not isinstance(value, str):
            problems.append(f"{label}.reply {kind} must be a string")
    return problems


def _tool_problems(tool: Any, label: str) -> list[str]:
    if not isinstance(tool, dict):
        return [f"{label} must be an object"]
    problems = [f"{label}.{key} is not a known key" for key in sorted(set(tool) - TOOL_KEYS)]
    if not isinstance(tool.get("name"), str) or not tool.get("name"):
        problems.append(f"{label}.name must be a non-empty string")
    if "description" in tool and not isinstance(tool["description"], str):
        problems.append(f"{label}.description must be a string")
    schema = tool.get("input_schema")
    if not isinstance(schema, dict) or schema.get("type") != "object":
        problems.append(f"{label}.input_schema must be a JSON Schema object of type object")
    problems.extend(_reply_problems(tool.get("reply"), label))
    return problems


def script_problems(script: Any) -> list[str]:
    """Each problem of ``script``, naming the offending field; empty when it is well formed."""
    if not isinstance(script, dict):
        return ["the script must be a JSON object"]
    problems = [f"{key} is not a known script key" for key in sorted(set(script) - SCRIPT_KEYS)]
    problems.extend(_server_problems(script.get("server")))
    if "refuse_start" in script and not isinstance(script["refuse_start"], bool):
        problems.append("refuse_start must be true or false")
    tools = script.get("tools")
    if not isinstance(tools, list):
        return [*problems, "tools must be a list"]
    seen: set[str] = set()
    for index, tool in enumerate(tools):
        label = f"tools[{index}]"
        problems.extend(_tool_problems(tool, label))
        name = tool.get("name") if isinstance(tool, dict) else None
        if isinstance(name, str) and name:
            if name in seen:
                problems.append(f"{label}.name {name!r} is a duplicate tool name")
            seen.add(name)
    return problems


def load_script(path: Path) -> dict[str, Any]:
    """The script at ``path``, refused with ``ScriptError`` when it has a problem."""
    try:
        script = json.loads(Path(path).read_text(encoding="utf-8"))
    except ValueError as error:
        raise ScriptError(f"{path} is not JSON: {error}") from error
    problems = script_problems(script)
    if problems:
        raise ScriptError(f"{path}: " + "; ".join(problems))
    loaded: dict[str, Any] = script
    return loaded


def _reply(tool: dict[str, Any], arguments: dict[str, Any]) -> Any:
    import mcp_types as types

    kind, value = next(iter(tool["reply"].items()))
    if kind == "echo":
        text = arguments.get(value)
        return types.CallToolResult(
            content=[types.TextContent(type="text", text="" if text is None else str(text))]
        )
    if kind == "text":
        return types.CallToolResult(content=[types.TextContent(type="text", text=value)])
    if kind == "structured":
        text = json.dumps(value, sort_keys=True)
        return types.CallToolResult(
            content=[types.TextContent(type="text", text=text)], structured_content=value
        )
    return types.CallToolResult(content=[types.TextContent(type="text", text=value)], is_error=True)


def build_server(script: dict[str, Any]) -> Any:
    """An MCP SDK server that lists and answers the script's tools."""
    import mcp_types as types
    from mcp.server.lowlevel import Server

    tools = {str(tool["name"]): tool for tool in script["tools"]}
    listed = [
        types.Tool(
            name=name,
            description=tool.get("description"),
            input_schema=dict(tool["input_schema"]),
        )
        for name, tool in tools.items()
    ]

    async def list_tools(_context: Any, _params: Any) -> Any:
        return types.ListToolsResult(tools=listed)

    async def call_tool(_context: Any, params: Any) -> Any:
        tool = tools.get(params.name)
        if tool is None:
            return types.CallToolResult(
                content=[types.TextContent(type="text", text=f"unknown tool {params.name}")],
                is_error=True,
            )
        return _reply(tool, dict(params.arguments or {}))

    server = script["server"]
    return Server(
        server["name"],
        version=server["version"],
        on_list_tools=list_tools,
        on_call_tool=call_tool,
    )


async def _serve_stdio(server: Any) -> None:
    from mcp.server.stdio import stdio_server

    async with stdio_server() as (read_stream, write_stream):
        await server.run(read_stream, write_stream, server.create_initialization_options())


def main(argv: list[str] | None = None) -> int:
    """Serve the script named by the first argument over stdio until stdin closes."""
    arguments = sys.argv[1:] if argv is None else argv
    if len(arguments) != 1:
        print("usage: stdio_server.py <script.json>", file=sys.stderr)
        return 2
    try:
        script = load_script(Path(arguments[0]))
    except (OSError, ScriptError) as error:
        print(str(error), file=sys.stderr)
        return 2
    if script.get("refuse_start"):
        print(f"{script['server']['name']} refuses to start", file=sys.stderr)
        return REFUSED_EXIT
    import anyio

    anyio.run(_serve_stdio, build_server(script))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
