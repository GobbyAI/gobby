"""Tool proxy service."""

from collections.abc import Callable
from contextlib import AbstractContextManager, nullcontext
from typing import TYPE_CHECKING, Any, cast

from gobby.mcp_proxy.manager import MCPClientManager

from .argument_validation import (
    check_arguments,
    classify_error,
    is_argument_error,
    prepare_arguments,
)
from .resource_operations import (
    read_resource as read_resource_impl,
)
from .result_handling import (
    BeforeToolOutcome,
    apply_after_tool_workflow,
    apply_before_tool_enforcement,
    build_before_tool_event,
)
from .server_resolution import (
    find_tool_server as find_tool_server_impl,
)
from .server_resolution import (
    get_server_suggestion,
    is_proxy_namespace,
    resolve_server_for_tool,
    resolve_server_name,
)
from .server_resolution import (
    list_servers as list_servers_impl,
)
from .session_context import (
    get_effective_session_id,
    get_requested_session_id,
    record_discovery_state,
    resolve_hook_manager,
    resolve_platform_session_id,
    resolve_tool_event_context,
)
from .tool_discovery import (
    get_tool_schema as get_tool_schema_impl,
)
from .tool_discovery import (
    list_tools as list_tools_impl,
)
from .tool_execution import (
    call_tool as call_tool_impl,
)
from .tool_execution import (
    call_tool_by_name as call_tool_by_name_impl,
)
from .tool_proxy_constants import PROXY_NAMESPACE, SERVER_SUGGESTIONS
from .tool_proxy_utils import safe_truncate

if TYPE_CHECKING:
    from gobby.hooks.events import HookEvent
    from gobby.hooks.hook_manager import HookManager
    from gobby.mcp_proxy.native_external import NativeExternalOwner
    from gobby.mcp_proxy.services.fallback import ToolFallbackResolver
    from gobby.mcp_proxy.services.result_offload import ToolResultOffloader
    from gobby.mcp_proxy.tools.internal import InternalRegistryManager
    from gobby.storage.sessions import SessionManager


class ToolProxyService:
    """Service for proxying tool calls and resource reads to underlying MCP servers."""

    _PROXY_NAMESPACE = PROXY_NAMESPACE
    _SERVER_SUGGESTIONS = SERVER_SUGGESTIONS

    def __init__(
        self,
        mcp_manager: MCPClientManager,
        internal_manager: "InternalRegistryManager | None" = None,
        fallback_resolver: "ToolFallbackResolver | None" = None,
        validate_arguments: bool = True,
        tool_filter: Any = None,
        hook_manager_resolver: Callable[[], "HookManager | None"] | None = None,
        result_offloader: "ToolResultOffloader | None" = None,
        operation_context_factory: Callable[[], AbstractContextManager[None]] | None = None,
        native_external_owner: "NativeExternalOwner | None" = None,
    ):
        self._mcp_manager = mcp_manager
        self._internal_manager = internal_manager
        self._fallback_resolver = fallback_resolver
        self._validate_arguments = validate_arguments
        self._tool_filter = tool_filter
        self._hook_manager_resolver = hook_manager_resolver
        self._result_offloader = result_offloader
        self._operation_context_factory = operation_context_factory
        self._native_external_owner = native_external_owner

    @property
    def internal_manager(self) -> "InternalRegistryManager | None":
        """Return the registry manager used for internal tool dispatch."""
        return self._internal_manager

    @property
    def session_manager(self) -> "SessionManager | None":
        """Expose the runtime session manager for shared context helpers."""
        session_manager = cast(
            "SessionManager | None",
            getattr(self._mcp_manager, "session_manager", None),
        )
        if session_manager is not None:
            return session_manager
        hook_manager = self._resolve_hook_manager()
        return cast(
            "SessionManager | None",
            getattr(hook_manager, "_session_manager", None) if hook_manager else None,
        )

    def _resolve_server_name(self, server_name: str) -> str:
        """Auto-redirect known server name aliases to the correct server."""
        return resolve_server_name(self, server_name)

    def _get_server_suggestion(self, server_name: str) -> str | None:
        """Get a suggestion for a possibly misspelled server name."""
        return get_server_suggestion(self, server_name)

    def _is_proxy_namespace(self, server_name: str) -> bool:
        """Check if the server name is the proxy namespace rather than a real server."""
        return is_proxy_namespace(self, server_name)

    def _resolve_server_for_tool(self, tool_name: str) -> str | None:
        """Resolve the actual server name for a tool when given the proxy namespace."""
        return resolve_server_for_tool(self, tool_name)

    def _check_arguments(
        self,
        arguments: dict[str, Any],
        schema: dict[str, Any],
    ) -> list[str]:
        """Validate arguments against JSON schema."""
        return check_arguments(arguments, schema)

    def _is_argument_error(self, error_message: str) -> bool:
        """Detect if error message suggests invalid arguments."""
        return is_argument_error(error_message)

    def _classify_error(self, error_message: str, exception: Exception) -> str:
        """Classify an error into a structured error code."""
        return classify_error(self, error_message, exception)

    @staticmethod
    def _get_requested_session_id(session_id: str | None) -> str | None:
        """Return the explicit session reference or the current session context UUID."""
        return get_requested_session_id(session_id)

    def _get_effective_session_id(self, session_id: str | None) -> str | None:
        """Return the resolved platform session UUID for a session reference."""
        return get_effective_session_id(self, session_id)

    def _resolve_hook_manager(self) -> "HookManager | None":
        """Resolve HookManager lazily to avoid startup-order cycles."""
        return resolve_hook_manager(self)

    def _resolve_platform_session_id(self, session_id: str | None) -> str | None:
        """Resolve the best available session reference to a platform session UUID."""
        return resolve_platform_session_id(self, session_id)

    def _resolve_tool_event_context(
        self,
        effective_session_id: str,
    ) -> tuple[
        "HookManager | None", Any | None, Any | None, Any, dict[str, Any], str | None, str | None
    ]:
        """Resolve shared session metadata for direct tool lifecycle events."""
        return resolve_tool_event_context(self, effective_session_id)

    def _record_discovery_state(
        self,
        session_id: str | None,
        *,
        servers_listed: bool = False,
        listed_server: str | None = None,
    ) -> None:
        """Persist discovery state directly for proxy-executed discovery calls."""
        record_discovery_state(
            self,
            session_id,
            servers_listed=servers_listed,
            listed_server=listed_server,
        )

    def record_servers_listed(self, session_id: str | None = None) -> None:
        """Record a successful list_mcp_servers call for a session."""
        self._record_discovery_state(session_id, servers_listed=True)

    def record_listed_server(self, server_name: str, session_id: str | None = None) -> None:
        """Record a successful list_tools call for a specific server."""
        self._record_discovery_state(session_id, listed_server=server_name)

    def _prepare_arguments(
        self,
        arguments: dict[str, Any] | str | None,
    ) -> tuple[dict[str, Any] | None, dict[str, Any] | None]:
        """Normalize tool arguments to a dict or return a structured error response."""
        return prepare_arguments(arguments)

    def _build_before_tool_event(
        self,
        effective_session_id: str,
        server_name: str,
        tool_name: str,
        arguments: dict[str, Any],
    ) -> "HookEvent":
        """Build the before_tool event used for direct MCP execution."""
        return build_before_tool_event(
            self, effective_session_id, server_name, tool_name, arguments
        )

    async def _apply_before_tool_enforcement(
        self,
        server_name: str,
        tool_name: str,
        arguments: dict[str, Any],
        session_id: str | None,
        completion_input: dict[str, Any] | None = None,
    ) -> tuple[
        str,
        str,
        dict[str, Any],
        dict[str, Any] | None,
        BeforeToolOutcome | None,
    ]:
        """Run workflow before_tool evaluation for direct MCP tool execution."""
        return await apply_before_tool_enforcement(
            self,
            server_name,
            tool_name,
            arguments,
            session_id,
            completion_input=completion_input,
        )

    async def _apply_after_tool_workflow(
        self,
        server_name: str,
        tool_name: str,
        arguments: dict[str, Any],
        session_id: str | None,
        tool_output: Any,
        completion_event: Any = None,
    ) -> None:
        """Run workflow after_tool processing for direct MCP tool execution."""
        await apply_after_tool_workflow(
            self,
            server_name,
            tool_name,
            arguments,
            session_id,
            tool_output,
            completion_event,
        )

    async def list_tools(
        self,
        server_name: str,
        session_id: str | None = None,
        *,
        project_id: str | None = None,
        scope: str | None = None,
        enforce_workflow: bool = False,
    ) -> dict[str, Any]:
        """List tools for a specific server with progressive discovery format."""
        return await list_tools_impl(
            self,
            server_name,
            session_id,
            project_id=project_id,
            scope=scope,
            enforce_workflow=enforce_workflow,
        )

    async def call_tool(
        self,
        server_name: str,
        tool_name: str,
        arguments: str | dict[str, Any] | None = None,
        session_id: str | None = None,
        strip_unknown: bool = False,
        enforce_workflow: bool = False,
        timeout: float | None = None,
        wrapper_originated: bool = False,
        intent: str | None = None,
        project_id: str | None = None,
        scope: str | None = None,
        offload: bool = True,
    ) -> Any:
        """Execute a tool; agent entrypoints opt into workflow enforcement and bookkeeping."""
        operation_context = (
            self._operation_context_factory()
            if self._operation_context_factory is not None
            else nullcontext()
        )
        with operation_context:
            return await call_tool_impl(
                self,
                server_name,
                tool_name,
                arguments,
                session_id,
                strip_unknown,
                enforce_workflow,
                timeout,
                wrapper_originated,
                intent,
                project_id=project_id,
                scope=scope,
                offload=offload,
            )

    async def read_resource(
        self,
        server_name: str,
        uri: str,
        *,
        project_id: str | None = None,
        scope: str | None = None,
    ) -> Any:
        """Read a resource."""
        return await read_resource_impl(self, server_name, uri, project_id=project_id, scope=scope)

    async def get_tool_schema(
        self,
        server_name: str,
        tool_name: str,
        *,
        project_id: str | None = None,
        scope: str | None = None,
        server_id: str | None = None,
        session_id: str | None = None,
    ) -> dict[str, Any]:
        """Get full schema for a specific tool, pinned to ``server_id`` when given."""
        return await get_tool_schema_impl(
            self,
            server_name,
            tool_name,
            project_id=project_id,
            scope=scope,
            server_id=server_id,
            session_id=session_id,
        )

    def find_tool_server(self, tool_name: str, *, project_id: str | None = None) -> str | None:
        """Find which server owns a tool by searching all available servers."""
        return find_tool_server_impl(self, tool_name, project_id=project_id)

    async def list_servers(
        self,
        name_filter: str | None = None,
        *,
        project_id: str | None = None,
    ) -> dict[str, Any]:
        """List all available MCP servers (internal + external)."""
        return await list_servers_impl(self, name_filter, project_id=project_id)

    async def call_tool_by_name(
        self,
        tool_name: str,
        arguments: dict[str, Any] | None = None,
        session_id: str | None = None,
        *,
        project_id: str | None = None,
        scope: str | None = None,
    ) -> Any:
        """Call a tool by name, automatically resolving the server."""
        return await call_tool_by_name_impl(
            self, tool_name, arguments, session_id, project_id=project_id, scope=scope
        )


__all__ = ["ToolProxyService", "safe_truncate"]
