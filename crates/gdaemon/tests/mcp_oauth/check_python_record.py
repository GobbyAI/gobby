"""Read the test's native OAuth row through the Python storage and model adapters."""

import asyncio
import logging
import os
import sys
import time
from pathlib import Path
from urllib.parse import urlsplit

from mcp.shared.auth import OAuthToken

from gobby.mcp_proxy.models import MCPServerConfig
from gobby.mcp_proxy.oauth import MCPOAuthStorage
from gobby.mcp_proxy.oauth_keepalive import oauth_server_lock
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.secrets import SecretStore


async def main() -> int:
    dsn = os.environ["DATABASE_URL"]
    endpoint = urlsplit(dsn)
    if endpoint.hostname != "127.0.0.1" or not endpoint.path.startswith("/gobby_harness_"):
        return 1

    home, project_id, server_id, resource, operation = sys.argv[1:]
    database = PostgresHubDatabase(dsn)
    try:
        config = MCPServerConfig(
            name="isolated-oauth-fixture",
            project_id=project_id,
            id=server_id,
            url=resource,
            requires_oauth=True,
        )
        store = SecretStore(database, gobby_home=Path(home))
        storage = MCPOAuthStorage(store, config)
        if operation == "rotate":
            async with oauth_server_lock(storage.name, database.conninfo):
                await storage.load()
                if storage.state.tokens is None:
                    return 1
                print("locked", flush=True)
                replacement = await asyncio.to_thread(sys.stdin.buffer.readline, 4096)
                tokens = OAuthToken.model_validate_json(replacement)
                storage.state.tokens = tokens
                storage.state.expires_at = time.time() + 3600
                await storage.save()
            return 0
        if operation != "read":
            return 1
        await storage.load()
        state = storage.state
        return int(
            state.tokens is None
            or not state.tokens.access_token
            or not state.tokens.refresh_token
            or state.client is None
            or not state.client.client_secret
            or state.metadata is None
            or state.resource is None
            or str(state.resource.resource) != resource
            or state.expires_at is None
        )
    finally:
        database.close()


if __name__ == "__main__":
    logging.disable(logging.CRITICAL)
    try:
        status = asyncio.run(main())
    except Exception:
        status = 1
    raise SystemExit(status)
