"""
Internal tool registry for Gobby built-in tools.

Provides a registry system for internal tools that can be accessed via the
downstream proxy pattern (call_tool, list_tools, get_tool_schema) without
being registered directly on the MCPServer.

This enables progressive discovery for internal tools and reduces the
number of tools exposed on the main MCP server.
"""

import asyncio
import inspect
import json
import logging
import types
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any, Literal, Union, get_args, get_origin, get_type_hints

from gobby.mcp_proxy.tools._background_task_lifecycle import internal_tool_background_loop
from gobby.storage.workspace_machine_scope import MachineOwnershipMismatchError

logger = logging.getLogger(__name__)


def _get_json_schema_type(annotation: Any) -> str:
    """
    Convert a Python type annotation to a JSON schema type string.

    Handles:
    - Basic types: int, bool, str, dict, list
    - Generic types: dict[str, Any], list[str], etc.
    - Union types: str | None, dict[str, Any] | None, etc.
    - typing.Union: Union[str, None], etc.

    Args:
        annotation: Python type annotation

    Returns:
        JSON schema type string ("string", "integer", "boolean", "object", "array")
    """
    if annotation is inspect.Parameter.empty:
        return "string"

    # Handle Union types (X | Y or Union[X, Y])
    origin = get_origin(annotation)
    if origin is Union or origin is types.UnionType:
        # Get non-None types from the union
        args = [arg for arg in get_args(annotation) if arg is not type(None)]
        if args:
            # Use the first non-None type
            return _get_json_schema_type(args[0])
        return "string"

    # Handle generic types like dict[str, Any], list[str]
    if origin is dict:
        return "object"
    if origin is list:
        return "array"

    # Handle basic types
    if annotation is bool:
        return "boolean"
    if annotation is int:
        return "integer"
    if annotation is float:
        return "number"
    if annotation is dict:
        return "object"
    if annotation is list:
        return "array"
    if annotation is str:
        return "string"

    # Default to string for unknown types
    return "string"


def normalize_internal_success_result(result: Any) -> Any:
    """Strip legacy top-level success markers from successful internal tool results.

    Internal MCP tools should return raw payloads on success and reserve
    ``{"success": False, ...}`` for legacy error-style dicts. This keeps callers
    from surfacing nested ``success`` envelopes like
    ``{"success": true, "result": {"success": true, ...}}``.
    """
    if not isinstance(result, dict) or result.get("success") is not True:
        return result

    return {key: value for key, value in result.items() if key != "success"}


@dataclass
class InternalTool:
    """Represents an internal tool with its metadata and implementation.

    ``read_only`` means the handler performs no storage write, process or terminal
    side effect, and registers no subscription.
    ``terminal_control`` classifies terminal access, including read-only access.
    """

    name: str
    description: str
    input_schema: dict[str, Any]
    func: Callable[..., Any]
    brief: str | None = None
    output_schema: dict[str, Any] | None = None
    read_only: bool = False
    terminal_control: bool = False


class InternalToolRegistry:
    """
    Registry for a domain of internal tools (e.g., gobby-tasks).

    Each registry represents a logical grouping of tools that can be
    discovered and called via the proxy pattern.
    """

    def __init__(self, name: str, description: str = ""):
        """
        Initialize a tool registry.

        Args:
            name: Server name (e.g., "gobby-tasks")
            description: Human-readable description of this tool domain
        """
        self.name = name
        self.description = description
        self._tools: dict[str, InternalTool] = {}
        self._private_callbacks: dict[str, Callable[..., Any]] = {}

    def set_private_callback(self, name: str, callback: Callable[..., Any]) -> None:
        """Attach daemon-only orchestration without exposing another MCP tool."""
        self._private_callbacks[name] = callback

    def get_private_callback(self, name: str) -> Callable[..., Any] | None:
        return self._private_callbacks.get(name)

    def register(
        self,
        name: str,
        description: str,
        input_schema: dict[str, Any],
        func: Callable[..., Any],
        brief: str | None = None,
        output_schema: dict[str, Any] | None = None,
        read_only: bool = False,
        terminal_control: bool = False,
    ) -> None:
        """
        Register a tool with the registry.

        Args:
            name: Tool name
            description: Tool description (for progressive discovery)
            input_schema: JSON Schema for the tool's input parameters
            func: The callable that implements the tool (sync or async)
            brief: Optional custom brief for list_tools (overrides auto-generation)
            read_only: Whether the handler has no externally visible mutation or subscription
            terminal_control: Whether the handler accesses a terminal
        """
        self._tools[name] = InternalTool(
            name=name,
            description=description,
            input_schema=input_schema,
            func=func,
            brief=brief,
            output_schema=output_schema,
            read_only=read_only,
            terminal_control=terminal_control,
        )
        logger.debug("Registered internal tool '%s' on '%s'", name, self.name)

    def tool(
        self,
        name: str | None = None,
        description: str | None = None,
        brief: str | None = None,
        read_only: bool = False,
        terminal_control: bool = False,
    ) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
        """
        Decorator to register a function as a tool.

        Args:
            name: Optional tool name (defaults to function name)
            description: Optional description (defaults to docstring)
            brief: Optional custom brief for list_tools (overrides auto-generation)
            read_only: Whether the handler has no externally visible mutation or subscription
            terminal_control: Whether the handler accesses a terminal

        Returns:
            Decorator function
        """

        def decorator(func: Callable[..., Any]) -> Callable[..., Any]:
            tool_name = name or func.__name__
            tool_desc = description or func.__doc__ or ""

            # Simple schema generation (placeholder for fuller introspection)
            # In a real system, we'd inspect signature to build JSON schema
            # For now, we'll assume the decorated function is well-behaved
            # or rely on manual registration if complex schema needed.
            # But wait, tasks.py usage implies we need schema extraction.
            # Extract schema from function signature using type annotations
            sig = inspect.signature(func)
            # Resolve stringified annotations from `from __future__ import annotations`
            try:
                resolved_hints = get_type_hints(func)
            except Exception:
                resolved_hints = {}
            properties = {}
            required = []

            for param_name, param in sig.parameters.items():
                if param_name == "self" or param_name.startswith("_"):
                    continue

                annotation = resolved_hints.get(param_name, param.annotation)
                param_type = _get_json_schema_type(annotation)
                prop: dict[str, Any] = {"type": param_type}
                literal_annotation = annotation
                origin = get_origin(annotation)
                if origin is Union or origin is types.UnionType:
                    non_none = [arg for arg in get_args(annotation) if arg is not type(None)]
                    if len(non_none) == 1:
                        literal_annotation = non_none[0]
                if get_origin(literal_annotation) is Literal:
                    prop["enum"] = list(get_args(literal_annotation))
                if param.default is not inspect.Parameter.empty and param.default is not None:
                    try:
                        json.dumps(param.default)
                    except TypeError:
                        pass
                    else:
                        prop["default"] = param.default
                properties[param_name] = prop

                if param.default == inspect.Parameter.empty:
                    required.append(param_name)

            input_schema = {"type": "object", "properties": properties, "required": required}

            self.register(
                name=tool_name,
                description=tool_desc.strip(),
                input_schema=input_schema,
                func=func,
                brief=brief,
                read_only=read_only,
                terminal_control=terminal_control,
            )
            return func

        return decorator

    @staticmethod
    def _coerce_arguments(arguments: dict[str, Any], schema: dict[str, Any]) -> dict[str, Any]:
        """Coerce string arguments to their declared schema types.

        MCP arguments may arrive as strings even when the schema declares
        integer, number, boolean, or array types. This method converts
        them based on the tool's input_schema.
        """
        properties = schema.get("properties", {})
        coerced = {}
        for key, value in arguments.items():
            prop = properties.get(key, {})
            declared_type = prop.get("type")

            if not isinstance(value, str) or declared_type is None or declared_type == "string":
                coerced[key] = value
                continue

            try:
                if declared_type == "integer":
                    coerced[key] = int(value)
                elif declared_type == "number":
                    coerced[key] = float(value)
                elif declared_type == "boolean":
                    coerced[key] = value.lower() in ("true", "1", "yes")
                elif declared_type == "array":
                    try:
                        coerced[key] = json.loads(value)
                    except (json.JSONDecodeError, ValueError):
                        coerced[key] = [s.strip() for s in value.split(",") if s.strip()]
                elif declared_type == "object":
                    coerced[key] = json.loads(value)
                else:
                    coerced[key] = value
            except (ValueError, TypeError):
                coerced[key] = value

        return coerced

    async def call(
        self, name: str, arguments: dict[str, Any], context: dict[str, Any] | None = None
    ) -> Any:
        """
        Call a tool by name with the given arguments.

        Args:
            name: Tool name
            arguments: Tool arguments
            context: Deprecated — previously injected as ``_context`` SimpleNamespace.
                Tools now read from SessionContext ContextVar directly. Ignored.

        Returns:
            Tool execution result

        Raises:
            ValueError: If tool not found
            Exception: If tool execution fails
        """
        tool, coerced_arguments = self._prepare_call(name, arguments)

        try:
            # Call the function (handle both sync and async)
            if inspect.iscoroutinefunction(tool.func):
                return await tool.func(**coerced_arguments)
            with internal_tool_background_loop(asyncio.get_running_loop()):
                return await asyncio.to_thread(tool.func, **coerced_arguments)
        except MachineOwnershipMismatchError as exc:
            return exc.to_dict()

    def call_sync(
        self, name: str, arguments: dict[str, Any], context: dict[str, Any] | None = None
    ) -> Any:
        """Call a synchronous tool by name with the same argument handling as call()."""
        tool, coerced_arguments = self._prepare_call(name, arguments)
        if inspect.iscoroutinefunction(tool.func):
            raise TypeError(f"Tool '{name}' on '{self.name}' is async; use call()")
        try:
            return tool.func(**coerced_arguments)
        except MachineOwnershipMismatchError as exc:
            return exc.to_dict()

    def _prepare_call(
        self,
        name: str,
        arguments: dict[str, Any],
    ) -> tuple[InternalTool, dict[str, Any]]:
        tool = self._tools.get(name)
        if not tool:
            available = ", ".join(self._tools.keys())
            raise ValueError(f"Tool '{name}' not found on '{self.name}'. Available: {available}")

        coerced_arguments = self._coerce_arguments(arguments, tool.input_schema)
        sig = inspect.signature(tool.func)
        params = sig.parameters

        has_var_keyword = any(p.kind == inspect.Parameter.VAR_KEYWORD for p in params.values())
        if not has_var_keyword:
            accepted = {
                p.name
                for p in params.values()
                if p.kind
                in (inspect.Parameter.POSITIONAL_OR_KEYWORD, inspect.Parameter.KEYWORD_ONLY)
            }
            unknown = sorted(coerced_arguments.keys() - accepted)
            if unknown:
                raise ValueError(f"Unknown argument(s) for tool '{name}': {', '.join(unknown)}")

        return tool, coerced_arguments

    @staticmethod
    def _generate_brief(tool: InternalTool, max_len: int = 100) -> str:
        """Generate a smart brief for progressive discovery.

        Uses custom brief if set, otherwise combines the first sentence
        of the description with required parameter names from the schema.
        """
        if tool.brief:
            return tool.brief[:max_len]

        desc = tool.description or "No description"
        # Extract first sentence
        dot_idx = desc.find(".")
        first_sentence = (desc[: dot_idx + 1] if dot_idx >= 0 else desc).strip()

        required = tool.input_schema.get("required", [])
        if not required:
            return first_sentence[:max_len]

        requires_str = "Requires: " + ", ".join(required)
        combined = f"{first_sentence} {requires_str}"

        if len(combined) <= max_len:
            return combined

        # Truncate: fit first sentence + as many params as possible
        base = f"{first_sentence} Requires: "
        if len(base) >= max_len:
            return first_sentence[:max_len]

        return (base + ", ".join(required))[: max_len - 3] + "..."

    def list_tools(self) -> list[dict[str, str]]:
        """
        List all tools with lightweight metadata.

        Returns:
            List of {name, brief} dicts for progressive discovery
        """
        return [
            {
                "name": tool.name,
                "brief": self._generate_brief(tool),
            }
            for tool in self._tools.values()
        ]

    def get_schema(self, name: str) -> dict[str, Any] | None:
        """
        Get full schema for a specific tool.

        Args:
            name: Tool name

        Returns:
            Dict with name, description, and inputSchema, or None if not found
        """
        tool = self._tools.get(name)
        if not tool:
            return None

        result = {
            "name": tool.name,
            "description": tool.description,
            "inputSchema": tool.input_schema,
        }
        if tool.output_schema is not None:
            result["outputSchema"] = tool.output_schema
        return result

    def get_tool(self, name: str) -> Callable[..., Any] | None:
        """Return tool function by name, or None if not found."""
        tool = self._tools.get(name)
        return tool.func if tool else None

    def get_tool_metadata(self, name: str) -> InternalTool | None:
        """Return full tool metadata (name, description, schema, func) by name."""
        return self._tools.get(name)

    def merge_from(self, other: "InternalToolRegistry") -> None:
        """Merge all tools from another registry into this one."""
        for name in other._tools:
            if name in self._tools:
                logger.debug("Tool %r overwritten during merge from %r", name, other.name)
        self._tools.update(other._tools)

    def __contains__(self, tool_name: object) -> bool:
        """Check if a tool is registered by name."""
        return tool_name in self._tools

    def __len__(self) -> int:
        """Return number of registered tools."""
        return len(self._tools)


class InternalRegistryManager:
    """
    Manages multiple internal registries (gobby-tasks, gobby-hooks, etc.).

    Provides routing logic to dispatch calls to the appropriate registry
    based on registered server names.
    """

    def __init__(self) -> None:
        self._registries: dict[str, InternalToolRegistry] = {}

    def add_registry(self, registry: InternalToolRegistry) -> None:
        """
        Add a registry to the manager.

        Args:
            registry: The registry to add
        """
        self._registries[registry.name] = registry
        logger.info("Added internal registry '%s' with %s tools", registry.name, len(registry))

    def is_internal(self, server_name: str | None) -> bool:
        """
        Check if a server name refers to an internal registry.

        Args:
            server_name: Server name to check

        Returns:
            True if server_name belongs to a registered internal server.
        """
        if server_name is None:
            return False
        return server_name in self._registries

    def get_registry(self, server_name: str) -> InternalToolRegistry | None:
        """
        Get a registry by name.

        Args:
            server_name: Registry name (e.g., "gobby-tasks")

        Returns:
            The registry if found, None otherwise
        """
        return self._registries.get(server_name)

    def list_servers(self) -> list[dict[str, Any]]:
        """
        List all internal servers with metadata.

        Returns:
            List of server info dicts
        """
        return [
            {
                "name": registry.name,
                "description": registry.description,
                "tool_count": len(registry),
            }
            for registry in self._registries.values()
        ]

    def get_all_registries(self) -> list[InternalToolRegistry]:
        """
        Get all registered registries.

        Returns:
            List of all registries
        """
        return list(self._registries.values())

    def find_tool_server(self, tool_name: str) -> str | None:
        """
        Find which internal server owns a tool.

        Searches all internal registries to find a tool by name.

        Args:
            tool_name: Name of the tool to find

        Returns:
            Server name if found, None otherwise
        """
        for registry in self._registries.values():
            if tool_name in registry:
                return registry.name
        return None

    def __len__(self) -> int:
        """Return number of registries."""
        return len(self._registries)
