"""A pilot case's preparation: its per-case seeds, its materialized request and its recipes.

A pilot case is one that seeds a project, a principal, a git history or a team, declares a
credential the landed recorder never sent, or holds a send-time placeholder. Its per-case
seeds run first, then its sql and http steps in order; every placeholder of its request, its
invocation and its http seed steps resolves against what the seeds produced; and its
credential's headers come from the recipe, minted from the run home at send time. A landed case
passes through unchanged, so its recording is the landed recorder's.
"""

from __future__ import annotations

import copy
import dataclasses
import json
import secrets
from collections.abc import Mapping
from dataclasses import dataclass, field
from typing import Any

import httpx

from tests.contracts import recorder_v3_credentials, recorder_v3_seeds
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.contracts.recorder_v3_seeds import Principal, SeededCase

LANDED_CREDENTIALS = frozenset({"none", "operator", "grant"})
PILOT_SEED_KINDS = recorder_v3_seeds.SEED_KINDS - recorder_v3_seeds.RUNTIME_SEED_KINDS
PLACEHOLDER_MARKERS = (
    "@session_id:",
    "@run_id:",
    "@fail_once_key@",
    recorder_v3_seeds.CHECKOUT_PLACEHOLDER,
    recorder_v3_seeds.RUN_PASSWORD_PLACEHOLDER,
    recorder_v3_credentials.SIGN_IN_TOKEN_PLACEHOLDER,
    recorder_v3_credentials.CONSUMED_SIGN_IN_TOKEN_PLACEHOLDER,
    recorder_v3_seeds.SECRET_VALUE_PLACEHOLDER,
    recorder_v3_seeds.RUN_PAYLOAD_MARKER,
)
RUN_TOKEN_LENGTH = 8
SECRET_VALUE_KIND = "secret_value"
# Bytes of randomness in a run-generated secret value: 48 hex characters, above the minimum.
SECRET_VALUE_BYTES = 24


@dataclass
class Prepared:
    """What a case sends: its resolved form, its recipe context, what its seeds produced and the
    run user's password its placeholders resolve to."""

    sent: dict[str, Any]
    context: recorder_v3_credentials.RecipeContext | None = None
    seeded: SeededCase = field(default_factory=SeededCase)
    password: str | None = field(default=None, repr=False)


def _seed_kind(step: Mapping[str, Any]) -> str:
    return "git" if "git" in step else next(iter(step), "")


def is_pilot(case: Mapping[str, Any]) -> bool:
    """Whether the case needs the pilot preparation."""
    if any(_seed_kind(step) in PILOT_SEED_KINDS for step in case.get("seed", []) or []):
        return True
    if str(case.get("credential", "none")) not in LANDED_CREDENTIALS:
        return True
    text = json.dumps(case)
    return any(marker in text for marker in PLACEHOLDER_MARKERS)


def run_token(run_name: str) -> str:
    """The run token seeds put into agent-run ids: the head of the run database's own token."""
    return run_name.rsplit("_", 1)[-1][:RUN_TOKEN_LENGTH]


def operator_token(operator: Mapping[str, str]) -> str:
    """The bootstrap key inside the operator bearer mapping."""
    value = next((v for k, v in operator.items() if k.lower() == "authorization"), "")
    return value.removeprefix("Bearer ").strip()


def resolve_step(step: Mapping[str, Any], prepared: Prepared, case_name: str) -> dict[str, Any]:
    """An http seed step with its placeholders resolved."""
    if prepared.context is None:
        return dict(step)
    resolved: dict[str, Any] = recorder_v3_seeds.resolve_placeholders(
        dict(step), seeded=prepared.seeded, case_name=case_name, password=prepared.password
    )
    return resolved


def prepare_case(
    run: Any,
    daemon: Any,
    case: Mapping[str, Any],
    *,
    client: httpx.Client,
    registry: SecretRegistry,
    operator: Mapping[str, str],
) -> Prepared:
    """Apply the case's per-case seeds and build what it sends; a landed case is left as it is."""
    if not is_pilot(case):
        return Prepared(sent=dict(case))
    name = str(case["name"])
    seeded = SeededCase()
    if any(_seed_kind(step) in PILOT_SEED_KINDS for step in case.get("seed", []) or []):
        from gobby.storage.hub.postgres import PostgresHubDatabase

        database = PostgresHubDatabase(run.url)
        try:
            seeded = recorder_v3_seeds.apply_case_seeds(
                case,
                database=database,
                run_root=daemon.home.parent,
                run_token=run_token(run.name),
                histories=getattr(daemon, "git_histories", {}) or {},
            )
        finally:
            database.close()
    # Only a case that names the run user's password reads it, and it is registered as a run
    # secret before anything can send it.
    password: str | None = None
    if recorder_v3_seeds.RUN_PASSWORD_PLACEHOLDER in json.dumps(case):
        password = str(getattr(daemon, "test_user_password", "") or "") or None
        if password is not None:
            registry.register(password, "test_user_password")
    if recorder_v3_seeds.SECRET_VALUE_PLACEHOLDER in json.dumps(case):
        # Registered before anything is sent; only the sent copy holds it, never the case.
        secret_value = secrets.token_hex(SECRET_VALUE_BYTES)
        registry.register(secret_value, SECRET_VALUE_KIND)
        seeded = dataclasses.replace(seeded, secret_value=secret_value)
    context = recorder_v3_credentials.RecipeContext(
        run_home=daemon.home,
        client=client,
        operator=operator_token(operator),
        registry=registry,
        principals=seeded.principals,
        project_id=seeded.project_id or "",
        issued_tokens=getattr(daemon, "issued_tokens", None) or {},
        issued_keys=getattr(daemon, "issued_keys", None) or {},
    )
    labels = recorder_v3_seeds.run_payload_labels(case)
    if labels:
        # Each payload is minted from the run home's key and registered before anything is sent.
        payloads = {
            label: recorder_v3_credentials.run_token_payload(
                context, _payload_principal(seeded, label, name)
            )
            for label in labels
        }
        seeded = dataclasses.replace(seeded, run_payloads=payloads)
    sent: dict[str, Any] = recorder_v3_seeds.resolve_placeholders(
        copy.deepcopy(dict(case)), seeded=seeded, case_name=name, password=password
    )
    request = sent.get("request")
    if isinstance(request, dict) and isinstance(request.get("query"), Mapping):
        request["query"] = recorder_v3_credentials.query_recipe_values(
            request["query"], context=context
        )
    return Prepared(sent=sent, context=context, seeded=seeded, password=password)


def _payload_principal(seeded: SeededCase, label: str, case_name: str) -> Principal:
    principal = seeded.principals.get(label)
    if principal is None:
        raise recorder_v3_seeds.SeedError(f"{case_name}: no seeded principal {label!r}")
    return principal


def case_headers(
    credential: str,
    *,
    context: recorder_v3_credentials.RecipeContext | None,
    landed: Any,
    request: Mapping[str, Any] | None = None,
) -> dict[str, str]:
    """The credential headers of one send: the recipe's for a pilot case, else the landed ones.

    ``request`` is the request the send carries, for a recipe that signs it.
    """
    if context is None or credential in LANDED_CREDENTIALS:
        headers: dict[str, str] = landed()
        return headers
    return recorder_v3_credentials.credential_headers(credential, context=context, request=request)
