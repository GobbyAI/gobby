"""The REST call route's server checks, answered on the compatibility context reply.

Staging: gdaemon answers a REST call's server checks before its policy pass from this
reply until MCP server resolution is native. Both checks are Python's own: the call route's
at the caller's scope, then the tool proxy service's at the dispatch project.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

from gobby.mcp_proxy.services.tool_execution import is_internal_server, resolve_dispatch_server
from gobby.servers.routes.mcp.endpoints.execution import route_server_check

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer


def server_resolution(
    server: HTTPServer,
    service: Any,
    body: dict[str, Any],
    *,
    scope_project: str,
    dispatch_project: str,
) -> dict[str, Any] | None:
    """The call route's checks of the server a REST call body names.

    ``route`` is the name the route dispatches, or None when the route answers its unknown
    server body. ``unresolved`` is the service's undispatched result when the dispatch
    project resolves no config for it. None for a body that names no server and tool by
    name. The body's server id goes to the route's own check, which reads a null or empty
    one as absent; gdaemon relays a body that names one.
    """
    server_name, tool_name = body.get("server_name"), body.get("tool_name")
    if not (isinstance(server_name, str) and server_name and isinstance(tool_name, str)):
        return None
    if not tool_name:
        return None
    route = server_name
    if server.mcp_manager is not None:
        checked = route_server_check(server, server_name, body.get("server_id"), scope_project)
        if not checked.known:
            return {"route": None, "unresolved": None}
        route = checked.name or server_name
    name = service._resolve_server_name(route)
    if service._is_proxy_namespace(name) or is_internal_server(service, name):
        return {"route": route, "unresolved": None}
    dispatch = resolve_dispatch_server(service, name, tool_name, project_id=dispatch_project)
    return {"route": route, "unresolved": dispatch if isinstance(dispatch, dict) else None}
