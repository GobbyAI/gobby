"""The supervised Python worker's private route to the native external MCP owner."""

from __future__ import annotations

import os
from ipaddress import ip_address
from typing import TYPE_CHECKING, Any

import httpx
from mcp.types import CallToolResult
from pydantic import ValidationError

from gobby.mcp_proxy.models import MCPError
from gobby.runner_backend import front_door_secret, supervisor_fd, supervisor_write_token
from gobby.utils.session_context import current_pipeline_execution

if TYPE_CHECKING:
    from gobby.config.bootstrap import BootstrapConfig

PATH = "/api/internal/mcp-worker"


class NativeExternalUnavailable(MCPError):
    """The selected native owner did not admit or complete the request."""


class NativeExternalOwner:
    def __init__(self, url: str | None) -> None:
        self._url = url

    @classmethod
    def for_worker(cls, bootstrap: BootstrapConfig) -> NativeExternalOwner | None:
        if os.environ.get("GOBBY_NATIVE_EXTERNAL_MCP") != "1":
            return None
        # The supervisor supplies the actual bound HTTP address. Keep the owner selected
        # if its transport is unavailable so discovery cannot fall back to the old manager.
        address = os.environ.get("GOBBY_NATIVE_EXTERNAL_MCP_ADDR", "")
        host, _, port = address.rpartition(":")
        if "%" in host:
            return cls(None)
        try:
            ip = ip_address(host.removeprefix("[").removesuffix("]"))
        except ValueError:
            return cls(None)
        expected_port = bootstrap.daemon_port
        if not ip.is_loopback or not 0 < expected_port <= 65535 or port != str(expected_port):
            return cls(None)
        authority_host = f"[{ip}]" if ip.version == 6 else str(ip)
        return cls(f"http://{authority_host}:{port}{PATH}")

    async def get_tool_schema(
        self,
        *,
        server_id: str,
        server_name: str,
        tool_name: str,
        session_id: str | None,
        project_id: str,
    ) -> dict[str, Any]:
        reply = await self._post(
            {
                "operation": "schema",
                "server_id": server_id,
                "server_name": server_name,
                "tool_name": tool_name,
                "session_id": session_id,
                "project_id": project_id,
            },
            timeout=35.0,
        )
        if reply.get("success") is False:
            return reply
        tool = reply.get("tool")
        if (
            reply.get("success") is not True
            or not isinstance(tool, dict)
            or tool.get("name") != tool_name
            or not isinstance(tool.get("inputSchema"), dict)
        ):
            raise NativeExternalUnavailable("Native external MCP owner returned an invalid schema")
        return reply

    async def call_tool(
        self,
        *,
        server_id: str,
        server_name: str,
        tool_name: str,
        session_id: str | None,
        project_id: str,
        arguments: dict[str, Any],
        timeout: float | None,
    ) -> CallToolResult | dict[str, Any]:
        reply = await self._post(
            {
                "operation": "call",
                "server_id": server_id,
                "server_name": server_name,
                "tool_name": tool_name,
                "session_id": session_id,
                "project_id": project_id,
                "arguments": arguments,
                "timeout": timeout,
            },
            timeout=35.0 if timeout is None else timeout + 5.0,
        )
        if reply.get("success") is False and "content" not in reply:
            return reply
        try:
            return CallToolResult.model_validate(reply)
        except ValidationError as exc:
            raise NativeExternalUnavailable(
                "Native external MCP owner returned an invalid result"
            ) from exc

    async def _post(self, body: dict[str, Any], *, timeout: float) -> dict[str, Any]:
        secret = front_door_secret()
        token = supervisor_write_token()
        if (
            not self._url
            or supervisor_fd() is None
            or not secret
            or not token
            or not body["session_id"]
        ):
            raise NativeExternalUnavailable(
                "Native external MCP owner is unavailable for this session"
            )
        headers = {"X-Gobby-Front-Door": secret, "X-Gobby-Backend-Token": token}
        body["pipeline_execution_id"] = current_pipeline_execution()
        try:
            async with httpx.AsyncClient(trust_env=False, timeout=timeout) as client:
                response = await client.post(self._url, headers=headers, json=body)
            response.raise_for_status()
            reply = response.json()
        except (httpx.HTTPError, ValueError) as exc:
            raise NativeExternalUnavailable(
                "Native external MCP owner refused or did not answer"
            ) from exc
        if not isinstance(reply, dict):
            raise NativeExternalUnavailable("Native external MCP owner returned an invalid reply")
        return reply
