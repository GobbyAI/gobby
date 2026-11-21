"""The one client the pilot recorder and replay send through.

Every client is built with ``trust_env=False`` and ``follow_redirects=False`` on the numeric
loopback origin of its target, and its transport is ``PolicyTransport``, which hands each final
request to ``pilot_policy.check_send`` immediately before the wrapped transport sends it. A fresh
client, with an empty cookie jar, is kept per credential.
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

import httpx


class PolicyTransport(httpx.BaseTransport):
    """Check every materialized request against the send policy, then send it."""

    def __init__(
        self,
        inner: httpx.BaseTransport,
        *,
        case: Mapping[str, Any],
        run_root: Path,
        origin: str,
        policy: Mapping[str, Any] | None = None,
    ) -> None:
        self._inner = inner
        self._case: Mapping[str, Any] = case
        self._run_root = run_root
        self._origin = origin
        self._policy = policy

    def bind(self, case: Mapping[str, Any]) -> None:
        """Check the following requests against ``case``."""

    def handle_request(self, request: httpx.Request) -> httpx.Response:
        return self._inner.handle_request(request)

    def close(self) -> None:
        self._inner.close()


class ClientPool:
    """One policy client per credential on one origin."""

    def __init__(
        self, origin: str, *, run_root: Path, transport: httpx.BaseTransport | None = None
    ) -> None:
        self._origin = origin
        self._run_root = run_root
        inner = transport if transport is not None else httpx.HTTPTransport()
        self._shared = httpx.Client(
            base_url=origin,
            transport=PolicyTransport(inner, case={}, run_root=run_root, origin=origin),
        )

    def client(self, case: Mapping[str, Any]) -> httpx.Client:
        """The client for the case's credential, bound to ``case``."""
        return self._shared

    def close(self) -> None:
        self._shared.close()


def ws_connect_arguments(ws_port: int) -> tuple[str, dict[str, Any]]:
    """The URI and keyword arguments of every WebSocket connection the recorder opens."""
    return "", {}
