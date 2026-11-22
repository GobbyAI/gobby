"""Credential recipes: the headers a case's declared credential sends, minted at send time.

A credential is ``none``, ``operator``, ``grant``, ``break_glass``, ``<kind>:<label>`` or
``invalid:<form>``. Every value a recipe builds itself is generated with ``secrets``, holds at
least 24 characters and is registered when built; every other value is minted from keys of the
run home, never from ``Path.home()``. Template ``request.headers`` still apply last.
"""

from __future__ import annotations

import base64
import re
import secrets
import uuid
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import httpx

from gobby.utils import local_token
from gobby.utils.break_glass import break_glass_path
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.contracts.recorder_v3_seeds import Principal

BARE_CREDENTIALS = frozenset({"none", "operator", "grant", "break_glass"})
CREDENTIAL_KINDS = frozenset(
    {
        "cookie",
        "cookie_revoked",
        "browser",
        "api_key",
        "machine",
        "session",
        "session_unbound",
        "agent_run",
        "agent_run_unbound",
        "maintenance",
        "tool",
        "managed",
        "signed",
        "grant_for",
    }
)
INVALID_FORMS = frozenset(
    {
        "bearer_garbage",
        "bearer_empty",
        "basic",
        "agent_bad_mac",
        "agent_expired",
        "cookie_unknown",
        "api_key_unknown",
        "front_door_forged",
        "break_glass_wrong",
        "grant_foreign",
        "signed_bad_mac",
        "signed_reused_nonce",
    }
)
VALUELESS = frozenset({"none", "invalid:bearer_empty"})
LABEL = re.compile(r"[a-z][a-z0-9_]*")
AUTHORIZATION = "Authorization"
SESSION_HEADER = "X-Gobby-Session-Id"
# The project header an identity-binding route reads as the caller's project.
CALLER_PROJECT_HEADER = "X-Gobby-Project-Id"
RUN_HEADER = "X-Gobby-Agent-Run-Id"
EXECUTION_HEADER = "X-Gobby-Managed-Execution-Id"
GRANT_HEADER = "X-Gobby-Runtime-Grant"
BREAK_GLASS_HEADER = "X-Gobby-Break-Glass"
FRONT_DOOR_HEADER = "X-Gobby-Front-Door"
SIGNED_HEADERS = ("X-Gobby-Signed-Payload", "X-Gobby-Signed-Nonce", "X-Gobby-Signed-Mac")
AGENT_PREFIX = "gobby-agent-v1."
TOOL_TIMEOUT_SECONDS = 300.0


class CredentialError(ValueError):
    """A credential name is not a known kind, form or label shape."""


@dataclass(frozen=True)
class Credential:
    """A parsed credential: its kind, the principal label it names and its invalid form."""

    kind: str
    label: str | None = None
    form: str | None = None


@dataclass
class RecipeContext:
    """What a recipe may read: the run home, the policy client, the bootstrap key and principals."""

    run_home: Path
    client: httpx.Client
    operator: str
    registry: SecretRegistry
    principals: Mapping[str, Principal] = field(default_factory=dict)
    project_id: str = ""
    owned: dict[str, str] = field(default_factory=dict, repr=False)


def parse_credential(name: str) -> Credential:
    """Parse a credential name, raising CredentialError for an unknown kind, form or label."""
    if name in BARE_CREDENTIALS:
        return Credential(kind=name)
    kind, separator, rest = name.partition(":")
    if not separator:
        raise CredentialError(f"unknown credential {name!r}")
    if kind == "invalid":
        if rest not in INVALID_FORMS:
            raise CredentialError(f"unknown invalid form {rest!r}")
        return Credential(kind="invalid", form=rest)
    if kind not in CREDENTIAL_KINDS:
        raise CredentialError(f"unknown credential kind {kind!r}")
    if LABEL.fullmatch(rest) is None:
        raise CredentialError(f"credential label {rest!r} is not lowercase snake case")
    return Credential(kind=kind, label=rest)


def _owned(context: RecipeContext, name: str, make: Callable[[], str] | None = None) -> str:
    """The run's fixture-owned value for ``name``, built and registered once."""
    value = context.owned.get(name)
    if value is None:
        value = make() if make is not None else secrets.token_urlsafe(32)
        context.registry.register(value, name.replace(":", "_"))
        context.owned[name] = value
    return value


def _machine_id(context: RecipeContext) -> str:
    path = context.run_home / "machine_id"
    try:
        text = path.read_text().strip()
    except FileNotFoundError:
        text = ""
    return text or str(uuid.uuid5(uuid.NAMESPACE_URL, str(context.run_home)))


def _signing_key(context: RecipeContext) -> bytes:
    key = local_token.read_managed_signing_key(context.run_home / "bootstrap.yaml")
    if not key:
        raise CredentialError("the run home holds no managed signing key")
    return key


def _principal(context: RecipeContext, credential: Credential) -> Principal:
    label = credential.label or ""
    principal = context.principals.get(label)
    if principal is None:
        raise CredentialError(f"no seeded principal {label!r}")
    return principal


def _bearer(value: str) -> dict[str, str]:
    return {AUTHORIZATION: f"Bearer {value}"}


def _session_token(context: RecipeContext, principal: Principal, *, ttl: int | None = None) -> str:
    token = local_token.issue_session_api_token(
        _signing_key(context),
        session_id=principal.session_id,
        project_id=principal.project_id or context.project_id,
        machine_id=_machine_id(context),
        **({"ttl_seconds": ttl} if ttl is not None else {}),
    )
    context.registry.register(token, "agent_token")
    return token


def _run_token(context: RecipeContext, principal: Principal) -> str:
    token = local_token.issue_agent_api_token(
        _signing_key(context),
        agent_run_id=principal.run_id or "",
        session_id=principal.session_id,
        project_id=principal.project_id or context.project_id,
        machine_id=_machine_id(context),
    )
    context.registry.register(token, "agent_token")
    return token


def _tool_token(context: RecipeContext, principal: Principal) -> str:
    token = local_token.issue_tool_api_token(
        _signing_key(context),
        managed_execution_id=principal.run_id or principal.session_id,
        session_id=principal.session_id,
        project_id=context.project_id,
        timeout_seconds=TOOL_TIMEOUT_SECONDS,
        machine_id=_machine_id(context),
    )
    context.registry.register(token, "agent_token")
    return token


def _maintenance_token(context: RecipeContext, principal: Principal) -> str:
    token = local_token.issue_maintenance_api_token(
        _signing_key(context),
        execution_id=principal.run_id or principal.session_id,
        project_id=context.project_id,
        timeout_seconds=TOOL_TIMEOUT_SECONDS,
        machine_id=_machine_id(context),
    )
    context.registry.register(token, "agent_token")
    return token


def _grant(context: RecipeContext) -> str:
    from tests.contracts.recorder_v3_support import mint_runtime_grant

    header = mint_runtime_grant(context.client, operator=_bearer(context.operator))
    context.registry.register(header, "runtime_grant")
    return header


def _invalid(context: RecipeContext, form: str) -> dict[str, str]:
    name = f"invalid:{form}"
    if form == "bearer_empty":
        return {AUTHORIZATION: "Bearer "}
    if form == "bearer_garbage":
        return _bearer(_owned(context, name))
    if form == "basic":
        raw = _owned(context, name)
        return {AUTHORIZATION: "Basic " + base64.b64encode(f"corpus:{raw}".encode()).decode()}
    if form == "agent_bad_mac":
        return _bearer(_owned(context, name, lambda: AGENT_PREFIX + secrets.token_urlsafe(48)))
    if form == "agent_expired":
        expired = Principal("expired", "session", str(uuid.uuid4()), "#0")
        return _bearer(_session_token(context, expired, ttl=-60))
    if form == "cookie_unknown":
        return {"Cookie": f"gobby_session={_owned(context, name, lambda: secrets.token_hex(32))}"}
    if form == "api_key_unknown":
        return _bearer(_owned(context, name, lambda: "gobby_" + secrets.token_hex(24)))
    if form == "front_door_forged":
        return {FRONT_DOOR_HEADER: _owned(context, name)}
    if form == "break_glass_wrong":
        return {BREAK_GLASS_HEADER: _owned(context, name)}
    if form == "grant_foreign":
        return {GRANT_HEADER: _owned(context, name, lambda: secrets.token_urlsafe(48))}
    values = [_owned(context, f"{name}:{part}") for part in ("payload", "nonce", "mac")]
    return dict(zip(SIGNED_HEADERS, values, strict=True))


def credential_headers(credential: str, *, context: RecipeContext) -> dict[str, str]:
    """The headers the credential's recipe sends; built values are registered as they are made."""
    parsed = parse_credential(credential)
    kind = parsed.kind
    if kind == "none":
        return {}
    if kind == "operator":
        return _bearer(context.operator)
    if kind == "grant":
        return {**_bearer(context.operator), GRANT_HEADER: _grant(context)}
    if kind == "break_glass":
        value = break_glass_path(context.run_home).read_text().strip()
        context.registry.register(value, "break_glass")
        return {BREAK_GLASS_HEADER: value}
    if kind == "invalid":
        return _invalid(context, parsed.form or "")
    if kind in ("cookie", "cookie_revoked", "browser"):
        return {}
    principal = _principal(context, parsed)
    # A bound credential names its caller project, as the hook and CLI clients send it: an
    # identity-binding route refuses a token whose caller project or session is not named.
    bound = {CALLER_PROJECT_HEADER: principal.project_id or context.project_id}
    if kind == "session_unbound":
        return {**_bearer(_session_token(context, principal)), SESSION_HEADER: principal.session_id}
    if kind == "session":
        return {
            **_bearer(_session_token(context, principal)),
            SESSION_HEADER: principal.session_id,
            **bound,
        }
    if kind == "agent_run_unbound":
        return {
            **_bearer(_run_token(context, principal)),
            RUN_HEADER: principal.run_id or "",
            SESSION_HEADER: principal.session_id,
        }
    if kind in ("agent_run", "managed"):
        return {
            **_bearer(_run_token(context, principal)),
            RUN_HEADER: principal.run_id or "",
            SESSION_HEADER: principal.session_id,
            **bound,
        }
    if kind == "grant_for":
        return {
            **_bearer(_run_token(context, principal)),
            RUN_HEADER: principal.run_id or "",
            SESSION_HEADER: principal.session_id,
            GRANT_HEADER: _grant(context),
            **bound,
        }
    if kind == "tool":
        return {
            **_bearer(_tool_token(context, principal)),
            EXECUTION_HEADER: principal.run_id or principal.session_id,
            SESSION_HEADER: principal.session_id,
            **bound,
        }
    if kind == "maintenance":
        return _bearer(_maintenance_token(context, principal))
    raise CredentialError(f"the {kind} recipe mints through the daemon and is not built here")


def case_send_headers(case: Mapping[str, Any], *, context: RecipeContext) -> dict[str, str]:
    """The headers a case sends: its recipe's headers, then its template headers."""
    headers = credential_headers(str(case.get("credential", "none")), context=context)
    request = case.get("request")
    if isinstance(request, Mapping):
        headers.update(request.get("headers") or {})
    return headers


def fixture_owned_secrets(context: RecipeContext) -> dict[str, str]:
    """Every fixture-owned secret of a run by name: each value-bearing recipe kind and form, the
    test user's password and the config secret value."""
    names = sorted(
        (BARE_CREDENTIALS | CREDENTIAL_KINDS | {f"invalid:{form}" for form in INVALID_FORMS})
        - VALUELESS
    )
    owned = {name: _owned(context, name) for name in names if name != "operator"}
    owned["operator"] = context.operator
    owned["test_user_password"] = _owned(context, "test_user_password")
    owned["config_secret_value"] = _owned(context, "config_secret_value")
    return owned
