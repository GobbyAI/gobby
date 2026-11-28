"""The one client the pilot recorder and replay send through.

Every client is built with ``trust_env=False`` and ``follow_redirects=False`` on the numeric
loopback origin of its target, and its transport is ``PolicyTransport``, which hands each final
request to ``pilot_policy.check_send`` immediately before the wrapped transport sends it. A fresh
client, with an empty cookie jar, is kept per credential.
"""

from __future__ import annotations

import time
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from pathlib import Path
from typing import Any, Protocol

import httpx

from tests.contracts import pilot_policy, pilot_signing

LOOPBACK = "127.0.0.1"
SIGNER_SECRET_KIND = "signer_key"


class SecretSink(Protocol):
    """Where a run's secrets are registered, so every form of each is redacted on write."""

    def register(self, value: str | bytes, kind: str) -> None: ...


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
        families: Mapping[str, Mapping[str, Any]] | None = None,
        keys: Mapping[str, pilot_signing.SignerKey] | None = None,
    ) -> None:
        self._inner = inner
        self._case: Mapping[str, Any] = case
        self._run_root = run_root
        self._origin = origin
        self._policy = policy
        self._families = families
        self._keys = keys

    def bind(self, case: Mapping[str, Any]) -> None:
        """Check the following requests against ``case``."""
        self._case = case

    @contextmanager
    def declaring(
        self, step: Mapping[str, Any], *, credential: str | None = None
    ) -> Iterator[None]:
        """Check the requests inside the block against one step of the bound case.

        A seed step or a recipe-minting request is declared under the owning case's name with
        its own method, path and credential, so it passes the same checks as the case request.
        """
        owner = self._case
        declared = {
            "name": owner.get("name"),
            "target": owner.get("target"),
            "credential": credential if credential is not None else step.get("credential"),
            "request": {
                "method": step.get("method"),
                "path": step.get("path"),
                "headers": dict(step.get("headers") or {}),
            },
        }
        if owner.get("family") is not None:
            declared["family"] = owner.get("family")
        self._case = declared
        try:
            yield
        finally:
            self._case = owner

    def handle_request(self, request: httpx.Request) -> httpx.Response:
        families = self._families
        if self._keys:
            # The run's signed headers are computed over the bytes that leave, then checked
            # with the rest of the request.
            if families is None:
                families = pilot_policy.load_family_policies(policy=self._policy)
            signed = pilot_signing.send_time_headers(
                families,
                self._case,
                method=request.method.upper(),
                path=request.url.path,
                body=request.content,
                timestamp=int(time.time()),
                keys=self._keys,
            )
            request.headers.update(signed)
        pilot_policy.check_send(
            request,
            case=self._case,
            run_root=self._run_root,
            origin=self._origin,
            policy=self._policy,
            families=families,
        )
        return self._inner.handle_request(request)

    def close(self) -> None:
        self._inner.close()


class ClientPool:
    """One policy client per credential on one origin."""

    def __init__(
        self,
        origin: str,
        *,
        run_root: Path,
        transport: httpx.BaseTransport | None = None,
        timeout: float = 30.0,
        policy: Mapping[str, Any] | None = None,
        families: Mapping[str, Mapping[str, Any]] | None = None,
        keys: Mapping[str, pilot_signing.SignerKey] | None = None,
    ) -> None:
        self._origin = origin
        self._run_root = run_root
        self._inner = transport if transport is not None else httpx.HTTPTransport()
        self._timeout = timeout
        self._policy = policy
        self._families = families
        self._keys = keys
        self._clients: dict[str, httpx.Client] = {}

    def client(self, case: Mapping[str, Any]) -> httpx.Client:
        """The client for the case's credential, bound to ``case``."""
        credential = str(case.get("credential", "none"))
        client = self._clients.get(credential)
        if client is None:
            transport = PolicyTransport(
                self._inner,
                case=case,
                run_root=self._run_root,
                origin=self._origin,
                policy=self._policy,
                families=self._families,
                keys=self._keys,
            )
            client = httpx.Client(
                base_url=self._origin,
                transport=transport,
                trust_env=False,
                follow_redirects=False,
                timeout=self._timeout,
            )
            self._clients[credential] = client
        transport_of(client).bind(case)
        return client

    def close(self) -> None:
        for client in self._clients.values():
            client.close()
        self._clients.clear()
        self._inner.close()


def run_pool(
    daemon: Any,
    origin: str,
    registry: SecretSink,
    *,
    transport: httpx.BaseTransport | None = None,
    families: Mapping[str, Mapping[str, Any]] | None = None,
) -> ClientPool:
    """The pool a case sends through on ``origin``, signing with the daemon's run keys.

    Both halves of every key are registered first: the daemon's half, and the signing half the
    harness keeps (an ed25519 private seed differs from the public key the daemon holds), so
    neither can reach a recording unredacted.
    """
    keys: Mapping[str, pilot_signing.SignerKey] = getattr(daemon, "signer_keys", None) or {}
    for key in keys.values():
        registry.register(key.daemon_value, SIGNER_SECRET_KIND)
        registry.register(key.signing, SIGNER_SECRET_KIND)
    return ClientPool(
        origin, run_root=daemon.home.parent, transport=transport, families=families, keys=keys
    )


def transport_of(client: httpx.Client) -> PolicyTransport:
    """The policy transport a pool client sends through."""
    transport = client._transport
    if not isinstance(transport, PolicyTransport):
        raise pilot_policy.SendRefusedError("the client does not send through the policy")
    return transport


def ws_connect_arguments(ws_port: int) -> tuple[str, dict[str, Any]]:
    """The URI and keyword arguments of every WebSocket connection the recorder opens."""
    return f"ws://{LOOPBACK}:{ws_port}/", {"proxy": None}
