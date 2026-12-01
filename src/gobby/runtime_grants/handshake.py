"""Issue and challenge helpers for the runtime handshake."""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import threading
from collections.abc import Callable
from dataclasses import dataclass, field
from uuid import UUID

from gobby.runtime_grants.schema import (
    BrokeredCapability,
    GrantBundle,
    GrantPrincipal,
    PostgresCapability,
    PostgresDirect,
)
from gobby.runtime_grants.service import NODE_CODE_INDEX_OPERATIONS, GrantService
from gobby.utils.local_token import (
    AgentApiTokenClaims,
    _urlsafe_encode,
    managed_token_signing_payload,
)

GRANT_TTL_SECONDS = 3600
_AGENT_TOKEN_VERSION = "gobby-agent-v1"


class HandshakeRejection(Exception):
    """Typed handshake failure."""

    def __init__(self, message: str, *, code: str) -> None:
        super().__init__(message)
        self.message = message
        self.code = code


def encode_grant_header(grant: GrantBundle) -> str:
    """Return the base64url header value for a signed grant."""
    return base64.urlsafe_b64encode(grant.model_dump_canonical()).decode().rstrip("=")


def _normalized_overlay_claim(project_id: str, code_overlay_project_id: str | None) -> str | None:
    """Validate an optional code-index overlay claim against its project."""
    if code_overlay_project_id is None:
        return None
    try:
        overlay = str(UUID(code_overlay_project_id))
    except ValueError:
        raise HandshakeRejection(
            "code_overlay_project_id must be a UUID", code="claims_mismatch"
        ) from None
    if overlay == project_id:
        raise HandshakeRejection(
            "code_overlay_project_id must differ from project_id",
            code="claims_mismatch",
        )
    return overlay


def decode_grant_header(value: str) -> GrantBundle:
    """Parse a presented ``X-Gobby-Runtime-Grant`` header."""
    padded = value + "=" * (-len(value) % 4)
    return GrantBundle.model_validate_json(base64.urlsafe_b64decode(padded))


def challenge_proof(
    nonce: bytes,
    *,
    kind: str,
    signing_key: bytes | None = None,
    claims: AgentApiTokenClaims | None = None,
) -> str:
    """HMAC the client nonce with the caller's credential secret."""
    if kind != "managed":
        raise HandshakeRejection(f"unknown challenge kind {kind}", code="claims_mismatch")
    if claims is None:
        raise HandshakeRejection("managed challenge requires claims", code="claims_mismatch")
    if not signing_key:
        raise HandshakeRejection("signing_key_unavailable", code="signing_key_unavailable")
    secret = _recompute_capability_signature(signing_key, claims)
    return hmac.new(secret, nonce, hashlib.sha256).hexdigest()


def _recompute_capability_signature(signing_key: bytes, claims: AgentApiTokenClaims) -> bytes:
    payload = managed_token_signing_payload(
        {
            "exp": claims.exp,
            "iat": claims.iat,
            "machine_id": claims.machine_id,
            "project_id": claims.project_id,
            "session_id": claims.session_id,
            "agent_run_id": claims.agent_run_id,
            "managed_execution_id": claims.managed_execution_id,
            "kind": claims.kind,
        }
    )
    encoded = _urlsafe_encode(json.dumps(payload, sort_keys=True, separators=(",", ":")).encode())
    signed = f"{_AGENT_TOKEN_VERSION}.{encoded}"
    return hmac.new(signing_key, signed.encode(), hashlib.sha256).digest()


@dataclass
class HandshakeService:
    grants: GrantService
    local_machine_id: str
    issue_postgres: Callable[[GrantPrincipal], PostgresDirect]
    admitted_projects: frozenset[str] | Callable[[str], bool]
    clock: Callable[[], int]
    # Maintenance-only admission beyond the registry: indexed project ids whose
    # registry row never existed (path-derived overlays) or is gone, so the daemon
    # can still issue the grant that purges their projections.
    admitted_maintenance_targets: Callable[[str], bool] | None = None
    principal_lock_key: Callable[[str, str, str], tuple[str, ...]] | None = None
    _locks: dict[tuple[str, ...], threading.Lock] = field(default_factory=dict)
    _locks_guard: threading.Lock = field(default_factory=threading.Lock)

    def issue_for_operator(
        self,
        *,
        machine_id: str,
        forwarded_machine_id: str,
        project_id: str,
        session_id: str | None,
        code_overlay_project_id: str | None = None,
    ) -> GrantBundle:
        if not forwarded_machine_id or machine_id != forwarded_machine_id:
            raise HandshakeRejection(
                "operator machine_id must match the authenticated machine",
                code="claims_mismatch",
            )
        if not self._project_admitted(project_id):
            raise HandshakeRejection("project is not admitted", code="claims_mismatch")
        code_overlay_project_id = _normalized_overlay_claim(project_id, code_overlay_project_id)
        principal = GrantPrincipal(
            kind="interactive",
            machine_id=machine_id,
            project_id=project_id,
            execution_id=None,
            session_id=session_id,
            code_overlay_project_id=code_overlay_project_id,
        )
        return self._issue(principal)

    def issue_for_agent(
        self,
        claims: AgentApiTokenClaims | None,
        *,
        machine_id: str,
        project_id: str,
        renewal: bool = False,
    ) -> GrantBundle:
        """Issue a grant for verified capability claims.

        A ``renewal`` replaces an expired capability, so its expiry must not bound
        the new grant; the live binding is the authority that admits it.
        """
        if claims is None:
            raise HandshakeRejection("capability token is required", code="claims_mismatch")
        if claims.machine_id != machine_id or claims.project_id != project_id:
            raise HandshakeRejection(
                "body machine_id/project_id must equal verified claims",
                code="claims_mismatch",
            )
        kind = claims.kind or ("agent_run" if claims.agent_run_id is not None else "tool_chat")
        if kind not in {"agent_run", "tool_chat", "maintenance"}:
            raise HandshakeRejection("capability token kind is not managed", code="claims_mismatch")
        principal = GrantPrincipal(
            kind=kind,
            machine_id=claims.machine_id,
            project_id=claims.project_id,
            execution_id=claims.agent_run_id or claims.managed_execution_id,
            session_id=None if kind == "maintenance" else claims.session_id,
        )
        return self._issue(principal, token_exp=None if renewal else claims.exp)

    def issue_for_maintenance(
        self,
        *,
        machine_id: str,
        project_id: str,
        execution_id: str,
        code_overlay_project_id: str | None = None,
    ) -> GrantBundle:
        if machine_id != self.local_machine_id:
            raise HandshakeRejection(
                "maintenance machine_id must match the daemon machine",
                code="claims_mismatch",
            )
        if not self._maintenance_target_admitted(project_id):
            raise HandshakeRejection("project is not admitted", code="claims_mismatch")
        code_overlay_project_id = _normalized_overlay_claim(project_id, code_overlay_project_id)
        principal = GrantPrincipal(
            kind="maintenance",
            machine_id=machine_id,
            project_id=project_id,
            execution_id=execution_id,
            session_id=None,
            code_overlay_project_id=code_overlay_project_id,
        )
        return self._issue(principal)

    def issue_for_namespace_listing(self, *, execution_id: str) -> GrantBundle:
        """Issue a local maintenance snapshot without a project or datastore credential."""
        return self.grants.issue(
            principal=GrantPrincipal(
                kind="maintenance",
                machine_id=self.local_machine_id,
                project_id="",
                execution_id=execution_id,
                session_id=None,
            ),
            postgres=None,
            now=self.clock(),
            ttl_seconds=60,
        )

    def _issue(self, principal: GrantPrincipal, *, token_exp: int | None = None) -> GrantBundle:
        key = (
            self.principal_lock_key or (lambda kind, machine, project: (kind, machine, project))
        )(
            principal.kind,
            principal.machine_id,
            principal.project_id,
        )
        lock = self._lock_for(key)
        with lock:
            postgres: PostgresCapability
            if principal.kind == "interactive" and principal.machine_id != self.local_machine_id:
                # A remote interactive principal reaches Postgres through the hub's node broker.
                postgres = BrokeredCapability(operations=NODE_CODE_INDEX_OPERATIONS)
            else:
                postgres = self.issue_postgres(principal)
            now = self.clock()
            ttl = GRANT_TTL_SECONDS
            if token_exp is not None:
                ttl = min(ttl, max(1, token_exp - now))
            if isinstance(postgres, PostgresDirect):
                ttl = min(ttl, max(1, postgres.valid_until - now))
            return self.grants.issue(
                principal=principal, postgres=postgres, now=now, ttl_seconds=ttl
            )

    def _project_admitted(self, project_id: str) -> bool:
        admitted = self.admitted_projects
        if callable(admitted):
            return admitted(project_id)
        return project_id in admitted

    def _maintenance_target_admitted(self, project_id: str) -> bool:
        if self._project_admitted(project_id):
            return True
        admitted = self.admitted_maintenance_targets
        return admitted is not None and admitted(project_id)

    def _lock_for(self, key: tuple[str, ...]) -> threading.Lock:
        with self._locks_guard:
            lock = self._locks.get(key)
            if lock is None:
                lock = threading.Lock()
                self._locks[key] = lock
            return lock
