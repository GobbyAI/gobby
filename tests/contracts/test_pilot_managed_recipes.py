"""Managed-execution seeds and run-token recipes of the pilot case format.

A tool or maintenance principal seed issues a login-capable managed execution through the
product, and the tool and maintenance recipes name that execution. The expired-run recipe mints
an agent-kind token past its expiry for a seeded live run, which the handshake's renewal seam
reads. The run-payload placeholder sends the payload segment of a seeded run's token, which the
signed-request nonce route takes. Seed tests use a per-run database on the isolated test hub and
drop every role the run issued; recipe tests read only a temporary run home.
"""

from __future__ import annotations

import secrets
import uuid
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import httpx
import pytest

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.managed_credential_types import resolve_auth_schema
from gobby.utils import local_token
from tests.contracts import (
    recorder_v3,
    recorder_v3_case,
    recorder_v3_credentials,
    recorder_v3_seeds,
)
from tests.contracts.pilot_policy import DECLARED_CLASS
from tests.contracts.recorder_daemon_v3 import _apply_schema
from tests.contracts.recorder_v3_credentials import (
    AUTHORIZATION,
    CALLER_PROJECT_HEADER,
    EXECUTION_HEADER,
    RUN_HEADER,
    SESSION_HEADER,
    CredentialError,
    RecipeContext,
)
from tests.contracts.recorder_v3_isolation import role_cleanup
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.contracts.recorder_v3_seeds import Principal, SeededCase, SeedError

EXPIRED_RUN = "agent_run_expired"
PAYLOAD_PLACEHOLDER = "@run_payload:seat@"


@contextmanager
def _run_database(tmp_path: Path) -> Iterator[tuple[PostgresHubDatabase, str]]:
    """A migrated per-run database and its run token; every role the run records is dropped."""
    home = tmp_path / "schema-home"
    home.mkdir(parents=True, exist_ok=True)
    with recorder_v3.open_run_database() as run:
        token = run.name.rsplit("_", 1)[1][: recorder_v3_case.RUN_TOKEN_LENGTH]
        with role_cleanup(run, run_token=token):
            _apply_schema(run.url, home)
            database = PostgresHubDatabase(run.url)
            try:
                yield database, token
            finally:
                database.close()


def _login_capable(database: PostgresHubDatabase, execution_id: str) -> bool:
    """Whether the product's own predicate counts the execution as login-capable."""
    row = database.fetchone(
        f"SELECT {resolve_auth_schema(database)}.managed_execution_is_login_capable(%s)"
        " AS login_capable",
        (execution_id,),
    )
    return row is not None and row["login_capable"] is True


@pytest.mark.parametrize("kind", ["tool", "maintenance"])
def test_a_managed_principal_seed_issues_a_login_capable_execution(
    tmp_path: Path, kind: str
) -> None:
    name = f"pilot_probe_{kind}_seat"
    case = {"name": name, "seed": [{"project": {}}, {"principal": {"kind": kind, "label": "seat"}}]}
    with _run_database(tmp_path) as (database, token):
        refusal: str | None = None
        try:
            seeded = recorder_v3_seeds.apply_case_seeds(
                case, database=database, run_root=tmp_path / "run", run_token=token
            )
        except SeedError as error:
            refusal = str(error)
            seeded = SeededCase()
        assert refusal is None, f"a {kind} principal seed is refused: {refusal}"
        principal = seeded.principals["seat"]
        assert principal.execution_id is not None, f"the {kind} seed issued no execution"
        assert principal.execution_id != principal.session_id, "the execution is the session"
        assert _login_capable(database, principal.execution_id), (
            f"the {kind} seed's execution is not login-capable"
        )


def _run_home(tmp_path: Path) -> tuple[Path, str]:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    return home, operator


def _context(home: Path, operator: str, **principals: Principal) -> RecipeContext:
    client = httpx.Client(transport=httpx.MockTransport(lambda _r: httpx.Response(200, json={})))
    return RecipeContext(
        run_home=home,
        client=client,
        operator=operator,
        registry=SecretRegistry(),
        principals=principals,
        project_id=str(uuid.uuid4()),
    )


def _key(home: Path) -> bytes:
    key = local_token.read_managed_signing_key(home / "bootstrap.yaml")
    assert key, "the run home holds no managed signing key"
    return key


def _claims(headers: dict[str, str], key: bytes) -> local_token.AgentApiTokenClaims | None:
    bearer = headers.get(AUTHORIZATION, "").removeprefix("Bearer ")
    return local_token.verify_agent_api_token(bearer, key)


def _registered(context: RecipeContext, headers: dict[str, str]) -> bool:
    bearer = headers.get(AUTHORIZATION, "").removeprefix("Bearer ")
    return bearer in {entry.value for entry in context.registry.entries()}


def test_the_tool_and_maintenance_recipes_name_the_seeded_execution(tmp_path: Path) -> None:
    home, operator = _run_home(tmp_path)
    session = str(uuid.uuid4())
    execution = str(uuid.uuid4())
    plain = Principal("plain", "session", session, "#1")
    seat = Principal("seat", "tool", session, "#1", execution_id=execution)
    context = _context(home, operator, plain=plain, seat=seat)
    key = _key(home)
    fallback = recorder_v3_credentials.credential_headers("tool:plain", context=context)
    assert fallback[EXECUTION_HEADER] == session, "a session principal's tool recipe changed"
    tool = recorder_v3_credentials.credential_headers("tool:seat", context=context)
    claims = _claims(tool, key)
    assert tool[EXECUTION_HEADER] == execution, "the tool recipe does not name the execution"
    assert claims is not None and claims.managed_execution_id == execution, (
        "the tool token does not name the seeded execution"
    )
    maintenance = recorder_v3_credentials.credential_headers("maintenance:seat", context=context)
    claims = _claims(maintenance, key)
    assert claims is not None and claims.managed_execution_id == execution, (
        "the maintenance token does not name the seeded execution"
    )


def test_the_expired_run_recipe_mints_an_expired_agent_token_for_the_live_run(
    tmp_path: Path,
) -> None:
    home, operator = _run_home(tmp_path)
    seat = Principal(
        "seat", "agent_run", str(uuid.uuid4()), "#1", run_id=str(uuid.uuid4()), project_id=None
    )
    context = _context(home, operator, seat=seat)
    key = _key(home)
    refusal: str | None = None
    headers: dict[str, str] = {}
    try:
        headers = recorder_v3_credentials.credential_headers(f"{EXPIRED_RUN}:seat", context=context)
    except CredentialError as error:
        refusal = str(error)
    assert refusal is None, f"the expired-run recipe is refused: {refusal}"
    bearer = headers.get(AUTHORIZATION, "").removeprefix("Bearer ")
    expired = local_token.verify_expired_agent_api_token(bearer, key)
    assert expired is not None, "the recipe's token is not a verified token past its expiry"
    assert (expired.agent_run_id, expired.kind) == (seat.run_id, "agent_run"), (
        "the expired token does not name the seeded run as an agent-run token"
    )
    assert local_token.classify_agent_api_token(bearer, key) == "capability_expired"
    assert DECLARED_CLASS[EXPIRED_RUN] == "agent_run", "the send policy reads another wire class"
    identity = {name: headers.get(name) for name in (RUN_HEADER, SESSION_HEADER)}
    assert identity == {RUN_HEADER: seat.run_id, SESSION_HEADER: seat.session_id}
    assert headers.get(CALLER_PROJECT_HEADER) == context.project_id, "the project is not named"
    assert _registered(context, headers), "the expired token is not registered"


def test_a_run_payload_placeholder_sends_the_seats_run_token_payload(tmp_path: Path) -> None:
    home, operator = _run_home(tmp_path)
    seat = Principal("seat", "agent_run", str(uuid.uuid4()), "#1", run_id=str(uuid.uuid4()))
    context = _context(home, operator, seat=seat)
    payload = recorder_v3_credentials.run_token_payload(context, seat)
    verified = local_token.verify_managed_payload(payload, _key(home))
    assert verified is not None, "the payload is not a run token payload under the run's key"
    assert verified[0].agent_run_id == seat.run_id, "the payload does not name the seat's run"
    registered = payload in {entry.value for entry in context.registry.entries()}
    assert registered, "the payload is not registered"
    seeded = SeededCase(principals={"seat": seat}, run_payloads={"seat": payload})
    body = {"payload": PAYLOAD_PLACEHOLDER}
    template: dict[str, Any] = {"name": "pilot_probe_nonce", "request": {"body": body}}
    sent = recorder_v3_seeds.resolve_placeholders(
        template, seeded=seeded, case_name="pilot_probe_nonce"
    )
    assert sent["request"]["body"] == {"payload": payload}, "the placeholder is not resolved"
    assert body == {"payload": PAYLOAD_PLACEHOLDER}, "the case changed"
    assert recorder_v3_case.is_pilot(template), "a run-payload case is not prepared as a pilot"
