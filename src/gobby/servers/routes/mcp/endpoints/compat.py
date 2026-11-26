"""Loopback compatibility endpoint that gdaemon calls for Python-served MCP tools.

The endpoint is dormant: nothing registers its router or its gate yet. Every route
answers 501 and the gate passes every request through unchanged.
"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from typing import TYPE_CHECKING, Any

from fastapi import APIRouter
from starlette.responses import Response
from starlette.types import ASGIApp, Receive, Scope, Send

from gobby.servers.responses import JSONResponse

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer

COMPAT_PREFIX = "/api/internal/mcp-compat"
# Request bodies above this many bytes answer 413 before any parse.
COMPAT_BODY_MAX_BYTES = 16 * 1024 * 1024
# A tools/call reply whose JSON encoding passes this many bytes answers "ran, too large".
COMPAT_CALL_REPLY_MAX_BYTES = 512 * 1024 * 1024
# Strings are escaped and encoded in slices of this many code points.
REPLY_STRING_SLICE = 65_536
# Set by the gate on an admitted daemon-owned request; an inbound request cannot set it.
COMPAT_DAEMON_OWNED_SCOPE_KEY = "gobby.compat.daemon_owned"


def _admit(scope: Scope) -> Response | None:
    """Return the gate's refusal for this request, or None to admit it."""
    return None


class CompatGate:
    """Proof-first admission and body bound for the compatibility prefix."""

    def __init__(self, app: ASGIApp, server: HTTPServer) -> None:
        self.app = app
        self.server = server

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        await self.app(scope, receive, send)


async def _daemon_principal() -> None:
    """A daemon-owned call has no request principal."""
    return None


def _iter_json(value: Any) -> Iterator[bytes]:
    """Yield the compact UTF-8 JSON encoding of ``value`` in bounded chunks."""
    yield from ()


def _encode_reply(reply: Any, cap: int) -> tuple[int, Callable[[], Iterator[bytes]]] | None:
    """Count the encoded reply up to ``cap``; return its size and a re-encoder, or None."""
    return None


def create_compat_router(server: HTTPServer) -> APIRouter:
    """Create the compatibility router: tools/context, tools/list, tools/schema, tools/call."""
    router = APIRouter(prefix=COMPAT_PREFIX)

    @router.post("/tools/context")
    async def tools_context() -> JSONResponse:
        return JSONResponse(status_code=501, content={})

    @router.post("/tools/list")
    async def tools_list() -> JSONResponse:
        return JSONResponse(status_code=501, content={})

    @router.post("/tools/schema")
    async def tools_schema() -> JSONResponse:
        return JSONResponse(status_code=501, content={})

    @router.post("/tools/call")
    async def tools_call() -> JSONResponse:
        return JSONResponse(status_code=501, content={})

    return router
