"""HTTP transport connection."""

import logging
from contextlib import AsyncExitStack
from typing import TYPE_CHECKING

import httpx2
from mcp.client import Transport
from mcp.client.streamable_http import streamable_http_client

from gobby.mcp_proxy.models import MCPError, MCPServerConfig
from gobby.mcp_proxy.transports.base import OwnerTaskTransportConnection

if TYPE_CHECKING:
    from gobby.storage.secrets import SecretStore

logger = logging.getLogger("gobby.mcp.client")

# MCP's recommended HTTP timeout profile: 30s for connect/write/pool, 300s read
# so long-lived SSE response streams are not cut mid-request.
MCP_HTTP_TIMEOUT_SECONDS = 30.0
MCP_HTTP_READ_TIMEOUT_SECONDS = 300.0


def build_mcp_http_client(
    headers: dict[str, str] | None, auth: httpx2.Auth | None = None
) -> httpx2.AsyncClient:
    """Build the httpx2 client handed to the Streamable HTTP transport.

    Redirects are deliberately not configured here: the SDK sends every MCP
    request with ``follow_redirects=False`` and applies its own same-origin,
    same-method rule instead, so the client's setting is never consulted. This
    client is only ever handed to that transport, so setting it would only
    suggest a behavior that does not happen.
    """
    return httpx2.AsyncClient(
        headers=headers,
        auth=auth,
        timeout=httpx2.Timeout(MCP_HTTP_TIMEOUT_SECONDS, read=MCP_HTTP_READ_TIMEOUT_SECONDS),
    )


class HTTPTransportConnection(OwnerTaskTransportConnection):
    """Streamable HTTP transport connection using the MCP SDK."""

    _TRANSPORT_LABEL = "HTTP"
    _OWNER_TASK_PREFIX = "http"

    def __init__(self, config: MCPServerConfig, secret_store: "SecretStore | None" = None) -> None:
        super().__init__(config)
        self.secret_store = secret_store

    def _oauth_auth(self) -> httpx2.Auth | None:
        if not self.config.requires_oauth:
            return None
        from gobby.mcp_proxy.oauth import MCPOAuthStorage, PersistentOAuthProvider

        if self.secret_store is None:
            raise MCPError("MCP OAuth requires an encrypted secret store")
        return PersistentOAuthProvider(self.config, MCPOAuthStorage(self.secret_store, self.config))

    async def _open_transport(self, stack: AsyncExitStack) -> Transport:
        """Build the Streamable HTTP transport over a client owned by ``stack``."""
        if self.config.url is None:
            raise MCPError(f"URL is required for HTTP server '{self.config.name}'")
        managed_client = await stack.enter_async_context(
            build_mcp_http_client(self.config.headers, auth=self._oauth_auth())
        )
        return streamable_http_client(self.config.url, http_client=managed_client)
