"""Stop-worker fixture that serves Python's real managed activation admission.

``admit_managed_activation`` is the production registration, unmodified, over a real
``AuthService`` on ``DATABASE_URL`` and a signing key under ``GOBBY_HOME``. Two control ops
stand in for the seat: ``fixture.mint_signed`` makes a signed request with Python's own token,
nonce and MAC helpers, and ``fixture.advance_nonce_clock`` moves the nonce store's clock.
"""

from __future__ import annotations

import asyncio
import base64
import importlib
import os
from collections.abc import Callable
from types import SimpleNamespace
from typing import Any
from urllib.parse import parse_qsl

import recovery_worker as base
import stop_worker

from gobby.runtime_grants.signed_request import (
    RESTART_OPERATION,
    RESTART_PATH,
    derive_signed_request_key,
    signed_request_mac,
    signed_request_nonces,
)
from gobby.servers.auth_service import AuthService
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.utils.local_token import issue_agent_api_token
from gobby.worker.decode import Int, Str
from gobby.worker.gate import phase_scope
from gobby.worker.ops import OPS, DomainOp
from gobby.worker.phase_ids import PHASE_ORDER

ADMIT = "admit_managed_activation"


class _HttpServer:
    """The HTTP server surface the admission reads: auth, services and database calls."""

    def __init__(self) -> None:
        database = PostgresHubDatabase(os.environ["DATABASE_URL"])
        self.auth_service = AuthService(
            lambda: database,
            break_glass_file=base.HOME / "break-glass",
            bootstrap_file=base.HOME / "bootstrap.yaml",
        )
        self.services = SimpleNamespace(database=database, http_admission_closed=False)

    async def run_db(self, func: Callable[..., Any], *args: Any) -> Any:
        return await asyncio.to_thread(func, *args)


class _Owner:
    def __init__(self) -> None:
        self.http_server = _HttpServer()


OWNER: _Owner | None = None


class AdmissionWorker(stop_worker.StopWorker):
    async def create(self) -> object:
        global OWNER
        # The real create loads the runner before READY. This one does too, so the admission
        # op's own budget never pays for that import.
        importlib.import_module("gobby.runner_init")
        OWNER = _Owner()
        for phase in PHASE_ORDER:
            async with phase_scope(phase, OWNER):
                pass
            self.record({"kind": "phase", "name": phase.value})
        return OWNER


async def mint_signed(
    *, agent_run_id: str, session_id: str, project_id: str, machine_id: str, query: str, body: str
) -> object:
    key = OWNER.http_server.auth_service.managed_signing_key() if OWNER is not None else None
    if key is None:
        raise RuntimeError("no managed signing key")
    token = issue_agent_api_token(
        key,
        agent_run_id=agent_run_id,
        session_id=session_id,
        project_id=project_id,
        machine_id=machine_id,
    )
    _version, payload, signature = token.split(".")
    nonce = signed_request_nonces.issue(payload)
    if nonce is None:
        raise RuntimeError("the nonce store is full")
    mac = signed_request_mac(
        derive_signed_request_key(
            base64.urlsafe_b64decode(signature + "=" * (-len(signature) % 4))
        ),
        operation=RESTART_OPERATION,
        method="POST",
        path=RESTART_PATH,
        query=parse_qsl(query, keep_blank_values=True),
        body=base64.b64decode(body),
        nonce=nonce,
        encoded_payload=payload,
    )
    return {"payload": payload, "nonce": nonce, "mac": mac}


async def advance_nonce_clock(*, seconds: int) -> object:
    clock = signed_request_nonces._clock
    signed_request_nonces._clock = lambda: clock() + seconds
    return {"advanced": seconds}


if __name__ == "__main__":
    base.SYNTHETIC_OPS.update(
        {
            ADMIT: OPS[ADMIT],
            "fixture.mint_signed": DomainOp(
                name="fixture.mint_signed",
                func="__main__:mint_signed",
                params={
                    "agent_run_id": Str(),
                    "session_id": Str(),
                    "project_id": Str(),
                    "machine_id": Str(),
                    "query": Str(),
                    "body": Str(),
                },
            ),
            "fixture.advance_nonce_clock": DomainOp(
                name="fixture.advance_nonce_clock",
                func="__main__:advance_nonce_clock",
                params={"seconds": Int()},
            ),
        }
    )
    stop_worker.StopWorker = AdmissionWorker
    stop_worker.main()
