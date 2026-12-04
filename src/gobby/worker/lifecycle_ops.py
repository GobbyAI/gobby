"""Worker ops for the Rust-mode daemon lifecycle.

They cover the DAEMON BACK notice, the restart start proof and managed activation admission.

Each op races its work against the worker's shutdown request, so a SIGTERM frees the serial
facade's frame at once and Python's shutdown sequence keeps its whole budget. Domain imports
happen at call time inside each op.
"""

from __future__ import annotations

import asyncio
import base64
import json
import logging
import math
import uuid
from collections.abc import Coroutine
from typing import Any
from urllib.parse import unquote

__all__ = ["admit_managed_activation", "restart_notice", "restart_start_proof"]

logger = logging.getLogger(__name__)

# The Rust wait for a notice is 5 s; the op replies inside it.
NOTICE_CAP_SECONDS = 4.5
# The Rust wait for managed activation admission is 5 s; the op bounds itself inside it.
ADMISSION_CAP_SECONDS = 4.5
ABORTED: dict[str, bool] = {"aborted": True}


async def _until_shutdown[T](runner: object, work: Coroutine[Any, Any, T]) -> T | dict[str, bool]:
    """Run ``work`` until it finishes or ``runner``'s shutdown request is set, whichever is first.

    Once the request is set the work is cancelled and the op answers ``{"aborted": True}``. The
    request wins even over work that finished in the same loop tick.
    """
    from gobby.worker.stop import shutdown_requested_event

    stop = shutdown_requested_event(runner)
    if stop.is_set():
        work.close()
        return dict(ABORTED)
    work_task = asyncio.ensure_future(work)
    stop_task = asyncio.ensure_future(stop.wait())
    try:
        done, _ = await asyncio.wait({work_task, stop_task}, return_when=asyncio.FIRST_COMPLETED)
    except BaseException:
        work_task.cancel()
        stop_task.cancel()
        raise
    stop_task.cancel()
    if work_task in done and stop_task not in done and not stop.is_set():
        return work_task.result()
    work_task.cancel()
    if work_task.done() and not work_task.cancelled():
        # Settle the finished work's outcome, so an error it raised is logged, not leaked.
        error = work_task.exception()
        if error is not None:
            logger.debug("work finished with an error after the shutdown request: %s", error)
    return dict(ABORTED)


def _notice_budget(timeout_seconds: str) -> float:
    """The caller's budget in seconds, capped at ``NOTICE_CAP_SECONDS``."""
    budget = float(timeout_seconds)
    if not math.isfinite(budget) or budget <= 0:
        raise ValueError(f"timeout_seconds must be a positive number of seconds: {timeout_seconds}")
    return min(budget, NOTICE_CAP_SECONDS)


async def restart_notice(notice: str, timeout_seconds: str) -> dict[str, bool] | None:
    """Send DAEMON BACK through Python's mailbox within the caller's budget, capped at 4.5 s.

    ``timeout_seconds`` arrives as decimal text, because the worker decoders have no float
    spec. The decoder admits only ``notice == "back"``. A failed send is logged, never raised.
    """
    from gobby.sessions import daemon_notices
    from gobby.worker.gate import current_owner

    del notice
    budget = _notice_budget(timeout_seconds)
    runner = current_owner()

    async def send() -> None:
        try:
            await daemon_notices.send_daemon_notice(
                runner, daemon_notices.BACK_NOTICE, timeout_seconds=budget
            )
        except Exception as exc:
            logger.warning("restart notice failed: %s", exc)

    return await _until_shutdown(runner, send())


# A proof task settles to a refusal (str), None for a pass, or ABORTED on a shutdown request.
type _ProofOutcome = str | dict[str, bool] | None

# Worker-owned proof tasks by proof_id. At most one runs: begin cancels and drops older ones,
# and the newer proof starts only once they have joined their probe threads.
_PROOFS: dict[str, asyncio.Task[_ProofOutcome]] = {}
# Every proof task not yet finished, dropped or not, so a newer proof joins each one, even past a
# replacement that was cancelled before it ran.
_LIVE_PROOFS: set[asyncio.Task[_ProofOutcome]] = set()


async def _run_start_proof() -> str | None:
    """Python's restart start proof under its own bound; a timeout is a refusal string."""
    from gobby.servers.routes.admin import _lifecycle
    from gobby.utils.spawn import run_cancellable_probe

    bound = _lifecycle.RESTART_START_PROOF_TIMEOUT_SECONDS
    try:
        return await run_cancellable_probe(_lifecycle._restart_start_refusal, timeout=bound)
    except TimeoutError:
        return f"start proof did not finish within {bound:.0f}s"


async def _proof_task(
    stop: asyncio.Event, older: list[asyncio.Task[_ProofOutcome]]
) -> _ProofOutcome:
    """Join the cancelled older proofs, then run the proof until it settles or ``stop`` is set.

    Once ``stop`` is set, or this task is cancelled, the proof is cancelled and joined before
    this task ends, so its probe thread never outlives the task that a newer begin waits on.
    """
    await asyncio.gather(*older, return_exceptions=True)
    if stop.is_set():
        return dict(ABORTED)
    proof = asyncio.ensure_future(_run_start_proof())
    stop_wait = asyncio.ensure_future(stop.wait())
    try:
        done, _ = await asyncio.wait({proof, stop_wait}, return_when=asyncio.FIRST_COMPLETED)
        # A request that fired counts even if the event was cleared before this task resumed.
        stopped = stop_wait in done or stop.is_set()
    finally:
        stop_wait.cancel()
        if not proof.done():
            proof.cancel()
            await asyncio.gather(proof, return_exceptions=True)
    if stopped:
        return dict(ABORTED)
    return proof.result()


async def restart_start_proof(action: str, proof_id: str) -> dict[str, object]:
    """Begin Python's restart start proof as a worker task, or poll it. Both return at once.

    ``begin`` answers ``{"proof_id": ...}``. ``poll`` answers ``{"done": False}`` while the
    proof runs and ``{"done": True, "refusal": ...}`` once it settled, after which the id is
    unknown. Once the worker's shutdown request is set, ``begin`` and ``poll`` answer
    ``{"aborted": True}`` and the request itself cancels the running proof. An unknown id
    raises ``ValueError``; a raise inside the proof escapes from its poll.
    """
    from gobby.worker.gate import current_owner
    from gobby.worker.stop import shutdown_requested_event

    stop = shutdown_requested_event(current_owner())
    if action == "begin":
        if stop.is_set():
            return dict(ABORTED)
        for task in _PROOFS.values():
            task.cancel()
        _PROOFS.clear()
        new_id = uuid.uuid4().hex
        new_task = asyncio.create_task(_proof_task(stop, list(_LIVE_PROOFS)))
        _LIVE_PROOFS.add(new_task)
        new_task.add_done_callback(_LIVE_PROOFS.discard)
        _PROOFS[new_id] = new_task
        return {"proof_id": new_id}
    proof = _PROOFS.get(proof_id)
    if proof is None:
        raise ValueError("unknown proof_id")
    if stop.is_set():
        return dict(ABORTED)
    if not proof.done():
        return {"done": False}
    del _PROOFS[proof_id]
    outcome = proof.result()
    if isinstance(outcome, dict):
        return dict(ABORTED)
    return {"done": True, "refusal": outcome}


def _forwarded_headers(headers: str) -> list[tuple[bytes, bytes]]:
    """The scope headers built from Rust's JSON pairs, keeping only the managed credential.

    Kept: the three signed-request headers, an Authorization bearer carrying a managed agent
    token, and the identity headers Python's identity check reads. Anything else, such as a
    cookie or break-glass header, is dropped, so only the managed credential is judged.
    """
    from gobby.runtime_grants.signed_request import (
        SIGNED_MAC_HEADER,
        SIGNED_NONCE_HEADER,
        SIGNED_PAYLOAD_HEADER,
    )
    from gobby.servers import auth_service
    from gobby.utils.local_token import _AGENT_TOKEN_VERSION

    kept = {
        name.casefold()
        for name in (
            SIGNED_PAYLOAD_HEADER,
            SIGNED_NONCE_HEADER,
            SIGNED_MAC_HEADER,
            auth_service._CALLER_PROJECT_HEADER,
            auth_service._TARGET_PROJECT_HEADER,
            auth_service._SESSION_HEADER,
            auth_service._AGENT_RUN_HEADER,
            auth_service._MANAGED_EXECUTION_HEADER,
        )
    }
    pairs = json.loads(headers)
    if not isinstance(pairs, list):
        raise ValueError("headers must be a JSON list of [name, value] pairs")
    scope_headers: list[tuple[bytes, bytes]] = []
    for pair in pairs:
        if not (
            isinstance(pair, list) and len(pair) == 2 and all(isinstance(p, str) for p in pair)
        ):
            raise ValueError("headers must be a JSON list of [name, value] pairs")
        name, value = pair[0].casefold(), pair[1]
        if name == "authorization":
            parts = value.split(maxsplit=1)
            if not (
                len(parts) == 2
                and parts[0].casefold() == "bearer"
                and parts[1].startswith(f"{_AGENT_TOKEN_VERSION}.")
            ):
                continue
        elif name not in kept:
            continue
        scope_headers.append((name.encode("latin-1"), value.encode("latin-1")))
    return scope_headers


async def _admit(
    server: Any, method: str, raw_path: str, query_string: str, body: bytes, headers: str
) -> dict[str, object]:
    """Python's middleware decision for the managed credential, then the restart route's check."""
    from starlette.requests import Request

    from gobby.runtime_grants.signed_request import has_signed_headers, signed_route_operation
    from gobby.servers.auth_service import request_path
    from gobby.servers.middleware import auth as middleware_auth
    from gobby.servers.routes.admin import _lifecycle

    request = Request(
        {
            "type": "http",
            "method": method,
            "path": unquote(raw_path),
            "raw_path": raw_path.encode("latin-1"),
            "query_string": query_string.encode("latin-1"),
            "headers": _forwarded_headers(headers),
            "client": ("127.0.0.1", 0),
            "server": ("127.0.0.1", 0),
            "scheme": "http",
        }
    )
    auth = server.auth_service
    # The middleware's branch: the signed verifier only on a route that takes a signed request.
    if signed_route_operation(method, request_path(request)) is not None and has_signed_headers(
        request.headers
    ):
        decision = await server.run_db(auth.admit_signed_request, request, body)
    else:
        decision = await server.run_db(auth.authenticate, request)
    if not decision.allowed:
        # The middleware's answer for a protected route (middleware/auth.py).
        message = decision.message or (
            middleware_auth._LOGIN_GUIDANCE
            if decision.code in middleware_auth._LOGIN_GUIDANCE_CODES
            else middleware_auth._GRANT_REJECTION_MESSAGE
        )
        content: dict[str, object] = {"error": message}
        if decision.code:
            content["code"] = decision.code
        return {"admitted": False, "status": decision.status_code or 401, "body": content}
    refusal = await _lifecycle._managed_activation_refusal(server, request, "restart")
    if refusal is not None:
        # The restart route's HTTPException(403, detail=refusal) body.
        return {"admitted": False, "status": 403, "body": {"detail": refusal}}
    return {"admitted": True}


async def admit_managed_activation(
    method: str, raw_path: str, query_string: str, body: str, headers: str, budget_ms: int
) -> dict[str, object]:
    """Python's managed-activation admission for one restart-intent request.

    ``body`` is base64 and ``headers`` a JSON list of [name, value] pairs. The signed form is
    checked by Python's signed-request verifier, the bearer form by its middleware decision;
    either then passes the restart route's managed-activation check. Bounded by
    ``budget_ms`` (capped at 4.5 s), whose ``TimeoutError`` escapes; answers
    ``{"aborted": True}`` once the worker's shutdown request is set.
    """
    from gobby.worker.gate import current_owner

    if budget_ms <= 0:
        raise ValueError(f"budget_ms must be positive: {budget_ms}")
    budget = min(budget_ms / 1000, ADMISSION_CAP_SECONDS)
    decoded = base64.b64decode(body, validate=True)
    runner = current_owner()

    async def admit() -> dict[str, object]:
        async with asyncio.timeout(budget):
            return await _admit(
                runner.http_server, method, raw_path, query_string, decoded, headers
            )

    return dict(await _until_shutdown(runner, admit()))
