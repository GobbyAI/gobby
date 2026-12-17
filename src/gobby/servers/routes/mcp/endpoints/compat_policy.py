"""Private request path for one worker MCP policy pass."""

from __future__ import annotations

import logging
from collections.abc import Awaitable, Callable
from typing import cast

from fastapi import APIRouter, Request, Response
from fastapi.responses import JSONResponse

from gobby.servers.routes.mcp.endpoints.compat import (
    COMPAT_DAEMON_OWNED_SCOPE_KEY,
    COMPAT_POLICY_PATH,
    _read_payload,
    _Refused,
)

PolicyPass = Callable[[int, int, dict[str, object]], Awaitable[bytes | None]]
logger = logging.getLogger(__name__)


def create_policy_router() -> APIRouter:
    router = APIRouter()

    @router.post(COMPAT_POLICY_PATH, include_in_schema=False)
    async def policy_pass(request: Request) -> Response:
        if request.scope.get(COMPAT_DAEMON_OWNED_SCOPE_KEY) is not True:
            return Response(status_code=404)
        run = cast("PolicyPass | None", getattr(request.app.state, "worker_mcp_policy", None))
        if run is None:
            return Response(status_code=503)
        try:
            payload = await _read_payload(request)
        except _Refused as refusal:
            return JSONResponse(status_code=refusal.status, content=refusal.content)
        generation = payload.get("generation")
        deadline_ms = payload.get("deadline_ms")
        policy = payload.get("request")
        if (
            type(generation) is not int
            or type(deadline_ms) is not int
            or not isinstance(policy, dict)
        ):
            return Response(status_code=400)
        try:
            reply = await run(generation, deadline_ms, policy)
        except Exception as error:
            logger.warning("worker MCP policy pass failed (%s)", type(error).__name__)
            return Response(status_code=503)
        if reply is None:
            return Response(status_code=503)
        return Response(reply, media_type="application/json")

    return router
