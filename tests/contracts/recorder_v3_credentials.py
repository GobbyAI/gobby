"""Credential recipes: the headers a case's declared credential sends, minted at send time.

A credential is ``none``, ``operator``, ``grant``, ``break_glass``, ``<kind>:<label>`` or
``invalid:<form>``. Every value a recipe builds itself is generated with ``secrets``, holds at
least 24 characters and is registered when built; every other value is minted from keys of the
run home, never from ``Path.home()``. Template ``request.headers`` still apply last.
"""

from __future__ import annotations

import re
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import httpx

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


def parse_credential(name: str) -> Credential:
    """Parse a credential name, raising CredentialError for an unknown kind, form or label."""
    return Credential(kind="")


def credential_headers(credential: str, *, context: RecipeContext) -> dict[str, str]:
    """The headers the credential's recipe sends; built values are registered as they are made."""
    return {}


def case_send_headers(case: Mapping[str, Any], *, context: RecipeContext) -> dict[str, str]:
    """The headers a case sends: its recipe's headers, then its template headers."""
    return {}


def fixture_owned_secrets(context: RecipeContext) -> dict[str, str]:
    """Every fixture-owned secret of a run by name: each value-bearing recipe kind and form, the
    test user's password and the config secret value."""
    return {}
