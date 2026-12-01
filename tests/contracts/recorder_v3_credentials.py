"""Credential recipes: the headers a case's declared credential sends, minted at send time.

A credential is ``none``, ``operator``, ``grant``, ``break_glass``, ``<kind>:<label>`` or
``invalid:<form>``. Every value a recipe builds itself is generated with ``secrets``, holds at
least 24 characters and is registered when built; every other value is minted from keys of the
run home, never from ``Path.home()``. Template ``request.headers`` still apply last.
"""

from __future__ import annotations

import base64
import binascii
import json
import re
import secrets
import time
import uuid
from collections.abc import Callable, Mapping
from contextlib import AbstractContextManager
from dataclasses import dataclass, field
from http.cookies import CookieError, SimpleCookie
from pathlib import Path
from typing import Any

import httpx

from gobby.runtime_grants.handshake import decode_grant_header, encode_grant_header
from gobby.runtime_grants.schema import GrantBundle, GrantCapabilities
from gobby.runtime_grants.signed_request import NONCE_PATH as SIGNED_NONCE_PATH
from gobby.runtime_grants.signed_request import (
    derive_signed_request_key,
    signed_request_mac,
    signed_route_operation,
)
from gobby.runtime_grants.signing import sign_grant, signature_matches
from gobby.utils import api_key_format, local_token
from gobby.utils.break_glass import break_glass_path
from tests.contracts.pilot_key_set import RunKey, issue_token
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.contracts.recorder_v3_seeds import EXECUTIONS_DIR, Principal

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
        "agent_run_expired",
        "maintenance",
        "tool",
        "managed",
        "signed",
        "grant_for",
        "issued",
    }
)
# The invalid forms that present the operator bearer with a grant the daemon mints and then
# refuses: its signature tampered, one field re-signed wrong under the run's grant signing
# secret, the grant revoked after it was minted, or the capability the case's grant route
# requires withdrawn and the grant re-signed.
INVALID_GRANT_FORMS = (
    "grant_tampered",
    "grant_wrong_deployment",
    "grant_wrong_schema",
    "grant_wrong_api_contract",
    "grant_stale_epoch",
    "grant_expired",
    "grant_revoked",
    "grant_wrong_capability",
)
# The grant form that withdraws the capability the case's grant route requires.
WRONG_CAPABILITY_FORM = "grant_wrong_capability"
# The mode of a withdrawn capability: every grant capability has an unavailable variant.
UNAVAILABLE_MODE = "unavailable"
# In the corpus loader's order.
INVALID_FORMS = (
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
    *INVALID_GRANT_FORMS,
)
VALUELESS = frozenset({"none", "invalid:bearer_empty"})
LABEL = re.compile(r"[a-z][a-z0-9_]*")
URLSAFE_SEGMENT = re.compile(r"[A-Za-z0-9_-]+")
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
# A run timeout this far below zero puts an agent token's expiry before its issue time, past the
# issuer's fixed grace, so the token verifies and reads as expired from the moment it is minted.
EXPIRED_RUN_TIMEOUT_SECONDS = -3600.0
COOKIE_NAME = "gobby_session"
ORIGIN_HEADER = "Origin"
# The web UI's development origin, inside the daemon's default ``http://localhost:*`` CORS list.
ALLOWED_ORIGIN = "http://localhost:5173"
SIGN_IN_LINK_PATH = "/api/auth/sign-in-link"
SIGN_IN_PATH = "/api/auth/sign-in"
LOGOUT_PATH = "/api/auth/logout"
COOKIE_KINDS = frozenset({"cookie", "cookie_revoked", "browser"})
# Request query values a recipe mints at send time: a fresh sign-in link token, and one the
# recipe has already exchanged once.
SIGN_IN_TOKEN_PLACEHOLDER = "@sign_in_token@"
CONSUMED_SIGN_IN_TOKEN_PLACEHOLDER = "@consumed_sign_in_token@"
# ``machine:bootstrap`` sends the bootstrap key's bearer, the one the operator recipe sends.
BOOTSTRAP_LABEL = "bootstrap"
# Kinds whose label names a key minted in the run database rather than a seeded principal.
MINTED_KEY_KINDS = frozenset({"api_key", "machine"})
# The registry kind of an issued token, so a recording holds ``@redacted:issued_token@``.
ISSUED_TOKEN_KIND = "issued_token"
# How far before its original issue time an expired grant form's re-signed expiry falls.
EXPIRED_GRANT_MARGIN_SECONDS = 60
# The reason the revoked grant form records for its revocation.
GRANT_REVOKE_REASON = "credential-revoked"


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
    # Every family's issued token declarations and the run's key for each, by block name.
    issued_tokens: Mapping[str, Mapping[str, Any]] = field(default_factory=dict)
    issued_keys: Mapping[str, RunKey] = field(default_factory=dict, repr=False)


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


def _run_token(
    context: RecipeContext, principal: Principal, *, timeout_seconds: float | None = None
) -> str:
    token = local_token.issue_agent_api_token(
        _signing_key(context),
        agent_run_id=principal.run_id or "",
        session_id=principal.session_id,
        project_id=principal.project_id or context.project_id,
        machine_id=_machine_id(context),
        timeout_seconds=timeout_seconds,
    )
    context.registry.register(token, "agent_token")
    return token


def _expired_run_token(context: RecipeContext, principal: Principal) -> str:
    """A verified agent-run token for the principal's live run whose expiry has passed."""
    if not principal.run_id:
        raise CredentialError(f"principal {principal.label!r} has no agent run to expire for")
    return _run_token(context, principal, timeout_seconds=EXPIRED_RUN_TIMEOUT_SECONDS)


def run_token_payload(context: RecipeContext, principal: Principal) -> str:
    """The payload segment of the principal's run token, registered when it is made."""
    if not principal.run_id:
        raise CredentialError(f"principal {principal.label!r} has no agent run for a payload")
    version, _, rest = _run_token(context, principal).partition(".")
    payload = rest.partition(".")[0]
    if f"{version}." != AGENT_PREFIX or not payload:
        raise CredentialError("the run token is not a managed token")
    context.registry.register(payload, "agent_token")
    return payload


def _execution_id(principal: Principal) -> str:
    """The execution a tool or maintenance token names: the one the principal's seed issued."""
    return principal.execution_id or principal.run_id or principal.session_id


def _tool_token(context: RecipeContext, principal: Principal) -> str:
    token = local_token.issue_tool_api_token(
        _signing_key(context),
        managed_execution_id=_execution_id(principal),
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
        execution_id=_execution_id(principal),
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


def _grant_signing_secret(context: RecipeContext, deployment_token: str) -> str:
    """The run's grant signing secret, read from the run database and registered when read.

    It is the ``deployment_runtime.grant_signing_secret`` of the deployment the minted grant
    names, in the run database the run home's bootstrap names, as the daemon reads it. No
    message names the value.
    """
    import psycopg

    url = _run_database_url(context, "read the grant signing secret from")
    try:
        with psycopg.connect(url, autocommit=True) as connection:
            row = connection.execute(
                "SELECT grant_signing_secret FROM deployment_runtime WHERE deployment_token = %s",
                (deployment_token,),
            ).fetchone()
    except psycopg.Error as error:
        raise CredentialError("the run database's deployment row could not be read") from error
    secret = row[0] if row is not None else None
    if not isinstance(secret, str) or not secret:
        raise CredentialError("the run database holds no grant signing secret for the grant")
    context.registry.register(secret, "grant_signing_secret")
    return secret


def _flip_hex(text: str) -> str:
    """``text`` with its last hex digit's low bit flipped, so it differs in one digit."""
    if not text:
        raise CredentialError("the minted grant carries an empty value to change")
    return text[:-1] + format(int(text[-1], 16) ^ 1, "x")


def _changed_grant(grant: GrantBundle, form: str) -> GrantBundle:
    """The minted grant with the one field ``form`` names changed, not yet re-signed."""
    if form == "grant_wrong_deployment":
        deployment = grant.deployment.model_copy(
            update={"token": _flip_hex(grant.deployment.token)}
        )
        return grant.model_copy(update={"deployment": deployment})
    if form == "grant_wrong_schema":
        identity = grant.schema_identity
        schema = identity.model_copy(update={"latest_version": identity.latest_version + 1})
        return grant.model_copy(update={"schema_identity": schema})
    if form == "grant_wrong_api_contract":
        return grant.model_copy(update={"api_contract": grant.api_contract + 1})
    if form == "grant_stale_epoch":
        epoch = grant.deployment.fencing_epoch - 1
        deployment = grant.deployment.model_copy(update={"fencing_epoch": epoch})
        return grant.model_copy(update={"deployment": deployment})
    if form == "grant_expired":
        # Both times move back together, so the expiry falls before the original issue time.
        shift = grant.expires_at - grant.issued_at + EXPIRED_GRANT_MARGIN_SECONDS
        return grant.model_copy(
            update={"issued_at": grant.issued_at - shift, "expires_at": grant.expires_at - shift}
        )
    raise CredentialError(f"the invalid form {form!r} changes no grant field")


def _revoke_grant(context: RecipeContext, grant: GrantBundle) -> None:
    """Revoke the minted interactive grant's credential generation in the run database.

    The product's credential manager revokes the interactive principal the grant names, as the
    daemon does, so the daemon reads the revocation from the database. A grant with a credential
    generation was issued to the daemon's own machine, so the grant's machine is the one the
    binding is looked up under. A revoke that revoked nothing is refused rather than sent.
    """
    from gobby.storage.hub.postgres import PostgresHubDatabase
    from gobby.storage.managed_credentials import ManagedCredentialManager

    generation = getattr(grant.capabilities.postgres, "credential_generation", None)
    if grant.principal.kind != "interactive" or not isinstance(generation, int):
        raise CredentialError("the minted grant names no interactive credential generation")
    database = PostgresHubDatabase(_run_database_url(context, "revoke the grant in"))
    try:
        manager = ManagedCredentialManager(
            database=database,
            machine_id=uuid.UUID(grant.principal.machine_id),
            runtime_root=context.run_home.joinpath(*EXECUTIONS_DIR),
        )
        outcome = manager.revoke_interactive(
            deployment_token=grant.deployment.token,
            project_id=uuid.UUID(grant.principal.project_id),
            reason=GRANT_REVOKE_REASON,
            generation=generation,
        )
    finally:
        database.close()
    if not outcome.completed or outcome.revoked_count < 1:
        raise CredentialError(
            f"the revoke of the minted grant revoked nothing (failure {outcome.failure_code})"
        )


def _required_capability(context: RecipeContext, request: Mapping[str, Any] | None) -> str:
    """The capability the case's grant route requires, by name, refused off a grant route.

    The route is matched in the daemon's own grant route table, on the method and path the case
    sends, as the daemon matches it.
    """
    from gobby.servers.grant_auth import match_grant_route

    if request is None:
        raise CredentialError("the wrong-capability form needs the request whose route it targets")
    method = str(request.get("method", "GET")).upper()
    path = context.client.build_request(method, str(request.get("path", ""))).url.path
    route = match_grant_route(method, path)
    if route is None:
        raise CredentialError(f"{method} {path} is not a grant route: it requires no capability")
    return route.required.name


def _operation_set(operations: list[Any]) -> frozenset[str]:
    """Broker operations as a set: their order and repeats grant nothing."""
    return frozenset(json.dumps(operation, sort_keys=True) for operation in operations)


def _capability_forms(grant: GrantBundle) -> tuple[dict[str, Any], frozenset[str]]:
    """The grant's capabilities by name and its broker operations, operations as sets."""
    capabilities = grant.capabilities.model_dump(mode="json")
    operations = _operation_set(capabilities.pop("broker_operations"))
    forms = {
        name: {**value, "operations": _operation_set(value["operations"])}
        if "operations" in value
        else value
        for name, value in capabilities.items()
    }
    return forms, operations


def check_capability_removal(minted: GrantBundle, presented: GrantBundle) -> None:
    """Refuse ``presented`` unless it is ``minted`` with capabilities withdrawn and none added.

    Every capability ``presented`` holds must be the one ``minted`` holds or be unavailable, its
    broker operations must be among the minted ones, it must withdraw at least one capability or
    operation, and no field outside the capabilities, checksum and signature may differ.
    Operations compare as sets, so a reorder or a repeat neither adds nor withdraws one.
    """
    unsigned = {"capabilities", "payload_checksum", "signature"}
    rest = presented.model_dump(mode="json", exclude=unsigned)
    if rest != minted.model_dump(mode="json", exclude=unsigned):
        raise CredentialError("the changed grant alters a field outside its capabilities")
    before, before_operations = _capability_forms(minted)
    after, after_operations = _capability_forms(presented)
    if not after_operations <= before_operations:
        raise CredentialError(
            "the changed grant lists a broker operation the minted grant does not"
        )
    changed = sorted(name for name, value in after.items() if value != before[name])
    added = [name for name in changed if after[name].get("mode") != UNAVAILABLE_MODE]
    if added:
        raise CredentialError(
            f"the changed grant holds capabilities the mint did not issue: {added}"
        )
    if not changed and after_operations == before_operations:
        raise CredentialError("the changed grant withdraws no capability the minted grant holds")


def _withdrawn(grant: GrantBundle, name: str) -> GrantBundle:
    """The minted grant with the capability ``name`` made unavailable, not yet re-signed."""
    capabilities = GrantCapabilities.model_validate(
        {**grant.capabilities.model_dump(), name: {"mode": UNAVAILABLE_MODE}}
    )
    changed = grant.model_copy(update={"capabilities": capabilities})
    check_capability_removal(grant, changed)
    return changed


def _invalid_grant(
    context: RecipeContext, form: str, request: Mapping[str, Any] | None = None
) -> dict[str, str]:
    """The operator bearer with a minted grant changed as ``form`` names.

    A tampered grant keeps its payload and loses its signature; a re-signed grant changes one
    field and is signed again under the run's grant signing secret; a revoked grant is the
    minted grant after its revocation; the wrong-capability grant is the minted grant with the
    capability ``request``'s grant route requires made unavailable, re-signed. Each presented
    header is registered.
    """
    capability = _required_capability(context, request) if form == WRONG_CAPABILITY_FORM else None
    grant = decode_grant_header(_grant(context))
    if form == "grant_revoked":
        _revoke_grant(context, grant)
        presented = grant
    else:
        secret = _grant_signing_secret(context, grant.deployment.token)
        if form == "grant_tampered":
            presented = grant.model_copy(update={"signature": _flip_hex(grant.signature)})
            if signature_matches(presented, secret):
                raise CredentialError("the tampered grant still verifies")
        elif capability is not None:
            presented = sign_grant(_withdrawn(grant, capability), secret)
        else:
            presented = sign_grant(_changed_grant(grant, form), secret)
    header = encode_grant_header(presented)
    context.registry.register(header, "runtime_grant")
    return {**_bearer(context.operator), GRANT_HEADER: header}


def _principal_grant(
    context: RecipeContext, principal: Principal, run: Mapping[str, str], label: str | None
) -> str:
    """A grant the principal's own handshake issues, authenticated by its bound run token.

    The daemon binds an agent-run bearer only to a grant issued to that run, so the operator's
    handshake grant is never presented with it.
    """
    from tests.contracts.recorder_v3_support import HandshakeCaller, mint_runtime_grant

    caller = HandshakeCaller(
        credential=f"agent_run:{label}",
        headers=run,
        machine_id=_machine_id(context),
        project_id=principal.project_id or context.project_id,
    )
    header = mint_runtime_grant(context.client, operator=_bearer(context.operator), caller=caller)
    context.registry.register(header, "runtime_grant")
    return header


def _declared(
    client: httpx.Client, method: str, path: str, credential: str
) -> AbstractContextManager[None]:
    """Check the recipe's own request as a declared step of the client's bound case."""
    from tests.contracts.recorder_v3_support import declared_step

    return declared_step(client, method, path, credential)


def _set_cookie(response: httpx.Response) -> str:
    """The session cookie value a response sets, or empty when it sets none."""
    for header in response.headers.get_list("set-cookie"):
        jar: SimpleCookie = SimpleCookie()
        try:
            jar.load(header)
        except CookieError:
            continue
        morsel = jar.get(COOKIE_NAME)
        if morsel is not None and morsel.value:
            return morsel.value
    return ""


def _mint_link(
    context: RecipeContext, minting: Mapping[str, str], credential: str, *, kind: str
) -> str:
    """Mint a sign-in link with ``minting`` and return its token, registered as ``kind``.

    The request carries no Origin, as the daemon's loopback check requires.
    """
    client = context.client
    with _declared(client, "POST", SIGN_IN_LINK_PATH, credential):
        minted = client.post(SIGN_IN_LINK_PATH, headers=dict(minting))
    if minted.status_code != 200:
        raise CredentialError(f"the sign-in link mint answered HTTP {minted.status_code}")
    token = str(httpx.URL(str(minted.json().get("url", ""))).params.get("token", ""))
    if not token:
        raise CredentialError("the sign-in link names no token")
    context.registry.register(token, kind)
    return token


def _exchange(context: RecipeContext, token: str) -> str:
    """Exchange a sign-in link token and return the session cookie it sets, registered.

    The link's path is requested on the recipe's own client, so its port is the one the policy
    pins. The client's cookie jar is emptied afterwards: the recipe sends the cookie explicitly.
    """
    client = context.client
    with _declared(client, "GET", SIGN_IN_PATH, "none"):
        exchanged = client.get(SIGN_IN_PATH, params={"token": token})
    client.cookies.clear()
    cookie = _set_cookie(exchanged)
    if exchanged.status_code != 303 or not cookie:
        raise CredentialError(f"the sign-in exchange answered HTTP {exchanged.status_code}")
    context.registry.register(cookie, "session_cookie")
    return cookie


def _sign_in(context: RecipeContext, minting: Mapping[str, str], credential: str) -> str:
    """Mint a sign-in link with ``minting``, exchange it and return the cookie it sets."""
    token = _mint_link(context, minting, credential, kind="sign_in_link")
    return _exchange(context, token)


def _revoke(context: RecipeContext, cookie: str, credential: str) -> None:
    """Log the cookie's session out, as the web UI's sign-out does."""
    client = context.client
    with _declared(client, "POST", LOGOUT_PATH, credential):
        answer = client.post(
            LOGOUT_PATH,
            headers={"Cookie": f"{COOKIE_NAME}={cookie}", ORIGIN_HEADER: ALLOWED_ORIGIN},
        )
    client.cookies.clear()
    if answer.status_code != 200:
        raise CredentialError(f"the logout answered HTTP {answer.status_code}")


def _cookie_headers(context: RecipeContext, credential: Credential) -> dict[str, str]:
    """The cookie, revoked-cookie or browser recipe: a minted cookie sent with the allowed Origin.

    ``cookie`` is minted with the operator key, so it is an ordinary signed-in session;
    ``cookie_revoked`` is that cookie after its logout; ``browser`` is minted with the labelled
    principal's bound session credential, which the daemon answers with a confined cookie.
    """
    if credential.kind == "browser":
        principal = _principal(context, credential)
        minting = {
            **_bearer(_session_token(context, principal)),
            SESSION_HEADER: principal.session_id,
            CALLER_PROJECT_HEADER: principal.project_id or context.project_id,
        }
        cookie = _sign_in(context, minting, f"session:{credential.label}")
    else:
        cookie = _sign_in(context, _bearer(context.operator), "operator")
        if credential.kind == "cookie_revoked":
            _revoke(context, cookie, f"cookie_revoked:{credential.label}")
    return {"Cookie": f"{COOKIE_NAME}={cookie}", ORIGIN_HEADER: ALLOWED_ORIGIN}


def _run_database_url(context: RecipeContext, purpose: str) -> str:
    """The run database the run home's bootstrap names, refused when it names none."""
    from gobby.config.bootstrap_io import read_bootstrap_yaml

    url = read_bootstrap_yaml(context.run_home / "bootstrap.yaml").get("database_url")
    if not isinstance(url, str) or not url.startswith("postgresql://"):
        raise CredentialError(f"the run home's bootstrap names no run database to {purpose}")
    return url


def _minted_key(context: RecipeContext, label: str) -> str:
    """The key minted for ``label`` in the run database, minted once and registered.

    The key is minted through the product's key manager for the run's sole user and the run
    machine, in the database the run home's bootstrap names. ``api_key:<label>`` and
    ``machine:<label>`` send the same key.
    """
    name = f"minted:{label}"
    value = context.owned.get(name)
    if value is not None:
        return value
    from gobby.storage.api_keys import ApiKeyManager
    from gobby.storage.hub.postgres import PostgresHubDatabase
    from gobby.storage.users import LocalUserManager

    database = PostgresHubDatabase(_run_database_url(context, "mint a key in"))
    try:
        user = LocalUserManager(database).require_sole_user()
        value, _key = ApiKeyManager(database).mint(user.id, _machine_id(context), label)
    finally:
        database.close()
    context.registry.register(value, "api_key")
    context.owned[name] = value
    return value


def _signing_seat(context: RecipeContext) -> Principal:
    """The case's one seeded agent-run principal, which a signed invalid form signs as."""
    seats = [principal for principal in context.principals.values() if principal.run_id]
    if len(seats) != 1:
        raise CredentialError(
            f"a signed invalid form signs as one seeded agent-run principal; the case has {len(seats)}"
        )
    return seats[0]


def _reused_nonce(context: RecipeContext, request: Mapping[str, Any] | None) -> dict[str, str]:
    """A signed request whose nonce the daemon has already spent on the same request.

    The seat's signed request is sent once here, as the case sends it, and must be admitted;
    the case then sends the same headers again, so the daemon sees its own nonce reused.
    """
    headers = signed_headers(context, _signing_seat(context), request)
    sent = request or {}
    answer = context.client.request(
        str(sent.get("method", "GET")).upper(),
        str(sent.get("path", "")),
        params=sent.get("query") or {},
        headers={**headers, **dict(sent.get("headers") or {})},
        json=sent.get("body"),
    )
    if answer.status_code >= 400:
        raise CredentialError(
            f"the first send of the reused nonce answered HTTP {answer.status_code}"
        )
    return headers


def _invalid(
    context: RecipeContext, form: str, request: Mapping[str, Any] | None = None
) -> dict[str, str]:
    name = f"invalid:{form}"
    if form == "bearer_empty":
        # The scheme with no value: HTTP clients refuse a header value with trailing whitespace.
        return {AUTHORIZATION: "Bearer"}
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
        # A key of the real length, alphabet and checksum that matches no stored row: a
        # malformed one would be answered as an unparsable bearer, which is another case.
        return _bearer(_owned(context, name, api_key_format.generate))
    if form == "front_door_forged":
        return {FRONT_DOOR_HEADER: _owned(context, name)}
    if form == "break_glass_wrong":
        return {BREAK_GLASS_HEADER: _owned(context, name)}
    if form == "grant_foreign":
        return {GRANT_HEADER: _owned(context, name, lambda: secrets.token_urlsafe(48))}
    if form == "signed_bad_mac":
        headers = signed_headers(context, _signing_seat(context), request)
        # A MAC of the real one's shape (64 hex characters) under no key the daemon holds.
        headers[SIGNED_HEADERS[2]] = _owned(context, f"{name}:mac", lambda: secrets.token_hex(32))
        return headers
    if form == "signed_reused_nonce":
        return _reused_nonce(context, request)
    if form in INVALID_GRANT_FORMS:
        return _invalid_grant(context, form, request)
    raise CredentialError(f"the invalid form {form!r} has no recipe")


def signed_headers(
    context: RecipeContext,
    principal: Principal,
    request: Mapping[str, Any] | None,
) -> dict[str, str]:
    """A seat's signed request: a nonce the run's daemon issues and a MAC under the run's key.

    The payload and signature come from the principal's run token, minted with the run home's
    managed signing key. The nonce is asked of the run's own daemon on the recipe's client, as
    the seat asks it, and the MAC covers the method, path, query and body bytes the case sends.
    No bearer is sent. The nonce and the MAC are registered when they are made.
    """
    if request is None:
        raise CredentialError("the signed recipe needs the request it signs")
    method = str(request.get("method", "GET")).upper()
    built = context.client.build_request(
        method,
        str(request.get("path", "")),
        params=request.get("query") or {},
        json=request.get("body"),
    )
    path = built.url.path
    operation = signed_route_operation(method, path)
    if operation is None:
        raise CredentialError(f"{method} {path} is not a signed route")
    if not principal.run_id:
        raise CredentialError(f"principal {principal.label!r} has no agent run to sign for")
    version, _, rest = _run_token(context, principal).partition(".")
    payload, _, signature_text = rest.partition(".")
    if f"{version}." != AGENT_PREFIX or not payload or not signature_text:
        raise CredentialError("the run token is not a managed token")
    # The decoder drops or maps characters outside the URL-safe alphabet, so they are refused here.
    if URLSAFE_SEGMENT.fullmatch(signature_text) is None:
        raise CredentialError("the run token's signature segment is not URL-safe base64")
    try:
        signature = base64.urlsafe_b64decode(signature_text + "=" * (-len(signature_text) % 4))
    except (binascii.Error, ValueError) as error:
        raise CredentialError("the run token's signature segment is not base64") from error
    client = context.client
    with _declared(client, "POST", SIGNED_NONCE_PATH, "none"):
        answer = client.post(SIGNED_NONCE_PATH, json={"payload": payload})
    try:
        body = answer.json() if answer.status_code == 200 else None
    except ValueError as error:
        raise CredentialError("the signed-request nonce answer is not JSON") from error
    nonce = body.get("nonce") if isinstance(body, Mapping) else None
    if not isinstance(nonce, str) or not nonce:
        raise CredentialError(f"the signed-request nonce answered HTTP {answer.status_code}")
    context.registry.register(nonce, "signed_nonce")
    mac = signed_request_mac(
        derive_signed_request_key(signature),
        operation=operation,
        method=method,
        path=path,
        query=tuple(built.url.params.multi_items()),
        body=built.read(),
        nonce=nonce,
        encoded_payload=payload,
    )
    context.registry.register(mac, "signed_mac")
    return {
        **dict(zip(SIGNED_HEADERS, (payload, nonce, mac), strict=True)),
        SESSION_HEADER: principal.session_id,
        CALLER_PROJECT_HEADER: principal.project_id or context.project_id,
    }


def issued_headers(
    context: RecipeContext, label: str, request: Mapping[str, Any] | None
) -> dict[str, str]:
    """The bearer a family's issued token declaration names, minted at send time.

    The token is issued with the run's own key for the block, the one the provider edge serves
    as the key set the daemon fetches, over the wire body the case sends, so its body claims
    hold the values the daemon reads. Building the body sends nothing. The token is registered
    when it is made, so a recording holds only its placeholder.
    """
    declaration = context.issued_tokens.get(label)
    if declaration is None:
        raise CredentialError(f"no issued token {label!r} is declared")
    key = context.issued_keys.get(label)
    if key is None:
        raise CredentialError(f"the run holds no key for the issued token {label}")
    if request is None:
        raise CredentialError("the issued recipe needs the request its token is issued over")
    built = context.client.build_request(
        str(request.get("method", "POST")).upper(),
        str(request.get("path", "")),
        params=request.get("query") or {},
        json=request.get("body"),
    )
    try:
        token = issue_token(declaration, key, body=built.read(), now=int(time.time()))
    except ValueError as error:
        raise CredentialError(f"the issued token {label} cannot be issued: {error}") from error
    context.registry.register(token, ISSUED_TOKEN_KIND)
    return {str(declaration["header"]): str(declaration["value"]).replace("{token}", token)}


def credential_headers(
    credential: str,
    *,
    context: RecipeContext,
    request: Mapping[str, Any] | None = None,
) -> dict[str, str]:
    """The headers the credential's recipe sends; built values are registered as they are made.

    ``request`` is the case request a recipe signs: its method, path, query and body.
    """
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
        return _invalid(context, parsed.form or "", request)
    if kind in COOKIE_KINDS:
        return _cookie_headers(context, parsed)
    if kind == "machine" and parsed.label == BOOTSTRAP_LABEL:
        return _bearer(context.operator)
    if kind in MINTED_KEY_KINDS:
        return _bearer(_minted_key(context, parsed.label or ""))
    if kind == "issued":
        return issued_headers(context, parsed.label or "", request)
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
    if kind == "agent_run_expired":
        return {
            **_bearer(_expired_run_token(context, principal)),
            RUN_HEADER: principal.run_id or "",
            SESSION_HEADER: principal.session_id,
            **bound,
        }
    if kind in ("agent_run", "managed"):
        return {
            **_bearer(_run_token(context, principal)),
            RUN_HEADER: principal.run_id or "",
            SESSION_HEADER: principal.session_id,
            **bound,
        }
    if kind == "grant_for":
        run = {
            **_bearer(_run_token(context, principal)),
            RUN_HEADER: principal.run_id or "",
            SESSION_HEADER: principal.session_id,
            **bound,
        }
        return {**run, GRANT_HEADER: _principal_grant(context, principal, run, parsed.label)}
    if kind == "tool":
        return {
            **_bearer(_tool_token(context, principal)),
            EXECUTION_HEADER: _execution_id(principal),
            SESSION_HEADER: principal.session_id,
            **bound,
        }
    if kind == "maintenance":
        return _bearer(_maintenance_token(context, principal))
    if kind == "signed":
        return signed_headers(context, principal, request)
    raise CredentialError(f"the {kind} recipe mints through the daemon and is not built here")


def case_send_headers(case: Mapping[str, Any], *, context: RecipeContext) -> dict[str, str]:
    """The headers a case sends: its recipe's headers, then its template headers."""
    request = case.get("request")
    headers = credential_headers(
        str(case.get("credential", "none")),
        context=context,
        request=request if isinstance(request, Mapping) else None,
    )
    if isinstance(request, Mapping):
        headers.update(request.get("headers") or {})
    return headers


def query_recipe_values(query: Mapping[str, Any], *, context: RecipeContext) -> dict[str, Any]:
    """The request query with each sign-in token placeholder replaced by a token minted now.

    ``SIGN_IN_TOKEN_PLACEHOLDER`` takes a link minted with the operator key and left unexchanged;
    ``CONSUMED_SIGN_IN_TOKEN_PLACEHOLDER`` takes one the recipe has exchanged once. Each token,
    and the cookie an exchange sets, is registered as it is made. A mint or exchange that the
    daemon refuses raises CredentialError, so the case is never sent.
    """
    resolved = dict(query)
    for key, value in query.items():
        if value not in (SIGN_IN_TOKEN_PLACEHOLDER, CONSUMED_SIGN_IN_TOKEN_PLACEHOLDER):
            continue
        token = _mint_link(context, _bearer(context.operator), "operator", kind="sign_in_token")
        if value == CONSUMED_SIGN_IN_TOKEN_PLACEHOLDER:
            _exchange(context, token)
        resolved[key] = token
    return resolved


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
