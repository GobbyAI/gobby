"""Record Python's answer to a bearer the front door cannot parse.

Run from the worktree root, with the isolated test hub:

    DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
        uv run --no-sync python -I scripts/port/capture_unparsable_bearer.py \
        crates/gdaemon/tests/fixtures/unparsable_bearer.json

The app is a FastAPI shell carrying Python's real AuthMiddleware in front of a catch-all
route, and the middleware's server carries a real AuthService (no mock), with its database
getter reaching the isolated test hub and a bootstrap file in a temporary directory. Every
row is sent through httpx's ASGI transport, inside Starlette's TestClient lifespan, with no
front-door proof, no break-glass header
and no cookie, as the front door forwards a request it did not authenticate. The output
records the exact status, content-type and body bytes Python answered, and whether the
catch-all route was reached. It is byte-stable: no timestamps, sorted keys.

Authorization values are sent as raw bytes and recorded decoded as latin-1, the way
Starlette decodes a header, so each character of a recorded value is one byte on the wire.
"""

from __future__ import annotations

import asyncio
import json
import os
import sys
import tempfile
from collections.abc import Callable
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast

import httpx
from fastapi import FastAPI
from fastapi.testclient import TestClient

from gobby.servers.auth_service import AuthService
from gobby.servers.middleware.auth import AuthMiddleware
from gobby.storage.hub.postgres import PostgresHubDatabase

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer

WORKTREE = Path(__file__).resolve().parents[2]

COMMAND = (
    "DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test "
    "uv run --no-sync python -I scripts/port/capture_unparsable_bearer.py "
    "crates/gdaemon/tests/fixtures/unparsable_bearer.json"
)

# The bearer shapes: an ASCII token, the scheme alone, a token with inner spaces, a token
# with a byte outside visible ASCII, a token after a no-break space (0xA0) or a tab (both
# whitespace to Python's split), and a synthetic gobby_ key whose checksum fails, so it
# can never resolve.
MALFORMED_KEY = b"Bearer gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hQ"
AUTHORIZATIONS = (
    b"Bearer not-a-token",
    b"Bearer",
    b"Bearer not a token",
    b"Bearer caf\xe9",
    b"Bearer\xa0not-a-token",
    b"Bearer\tnot-a-token",
    MALFORMED_KEY,
)

# (role, method, path): a public path, a protected path the front door forwards, a
# protected path a native family claims in the door tests (an unbound agent matrix route),
# and the MCP endpoint, which a native MCP family can pin its answers to.
ROUTES = (
    ("public", "GET", "/api/admin/startup-progress"),
    ("proxied", "GET", "/api/tasks"),
    ("native", "GET", "/api/mcp/bridge/tool-timeouts"),
    ("mcp", "POST", "/mcp"),
)

# The machines surface's fallbacks, where the native nodes tests send the malformed key.
MACHINE_ROUTES = tuple(
    ("machines", method, "/api/machines/unknown/deeper")
    for method in ("GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS")
)

REACHED = b'{"reached":true}'


async def _run_db(func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
    return await asyncio.to_thread(func, *args, **kwargs)


async def _send_raw(app: FastAPI, method: str, path: str, authorization: bytes) -> httpx.Response:
    """Send one request with `authorization` as its exact bytes.

    Starlette's TestClient re-encodes a header value as UTF-8, so a byte outside visible
    ASCII would reach the app as two; httpx's ASGI transport passes the raw bytes. The
    client address is the one TestClient reports.
    """
    transport = httpx.ASGITransport(app=app, client=("testclient", 50000))
    async with httpx.AsyncClient(transport=transport, base_url="http://127.0.0.1:60887") as client:
        return await client.request(method, path, headers=[(b"Authorization", authorization)])


def _test_hub_url() -> str | None:
    """DATABASE_URL when the shared, connection-free test-hub guard accepts it, else None.

    `python -I` leaves the worktree off sys.path, and the guard lives in its tests tree.
    """
    if str(WORKTREE) not in sys.path:
        sys.path.insert(0, str(WORKTREE))
    from tests.fixtures.hub_guard import HubGuardError, check_test_hub

    try:
        return check_test_hub(os.environ.get("DATABASE_URL"), os.environ).base
    except HubGuardError as exc:
        print(f"DATABASE_URL must name the isolated test hub: {exc}", file=sys.stderr)
        return None


def main(output: Path) -> int:
    url = _test_hub_url()
    if url is None:
        return 2
    consulted: list[PostgresHubDatabase] = []

    def database() -> PostgresHubDatabase:
        if not consulted:
            hub = PostgresHubDatabase(url)
            hub.open()
            consulted.append(hub)
        return consulted[0]

    with tempfile.TemporaryDirectory() as home:
        service = AuthService(
            database,
            bootstrap_file=Path(home) / "bootstrap.yaml",
            break_glass_file=Path(home) / "absent-break-glass",
        )
        app = FastAPI()
        app.add_middleware(
            AuthMiddleware,
            # The middleware needs only these two of its server; it reads `services` if present.
            server=cast("HTTPServer", SimpleNamespace(auth_service=service, run_db=_run_db)),
        )

        @app.api_route("/{path:path}", methods=["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"])
        async def catch_all(path: str) -> dict[str, bool]:
            return {"reached": True}

        requests = [(authorization, route) for authorization in AUTHORIZATIONS for route in ROUTES]
        requests += [(MALFORMED_KEY, route) for route in MACHINE_ROUTES]
        rows = []
        with TestClient(app, base_url="http://127.0.0.1:60887"):
            for authorization, (role, method, path) in requests:
                response = asyncio.run(_send_raw(app, method, path, authorization))
                rows.append(
                    {
                        "authorization": authorization.decode("latin-1"),
                        "body": response.content.decode("utf-8"),
                        "content_type": response.headers.get("content-type"),
                        "method": method,
                        "path": path,
                        "reached": response.content == REACHED,
                        "role": role,
                        "status": response.status_code,
                    }
                )
    for hub in consulted:
        hub.close()
    document = {"command": COMMAND, "rows": rows}
    output.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"rows={len(rows)} database_consulted={bool(consulted)}")
    return 0


if __name__ == "__main__":
    sys.exit(main(Path(sys.argv[1])))
