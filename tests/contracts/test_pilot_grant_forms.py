"""Invalid runtime-grant forms of the pilot credential recipes.

Each form presents the operator bearer with a grant that the daemon refuses with one
grant_error_response code: a minted grant whose signature is tampered, a minted grant re-signed
under the run's grant signing secret with one field wrong, and a minted grant revoked after it
was minted. The signing secret lives in the run database the run home's bootstrap names, in a
deployment row on the isolated test hub; the handshake is a mock that issues through the
product's GrantService under that row, and the same service is the oracle for each refusal.
"""

from __future__ import annotations

import logging
import secrets
import time
import uuid
from collections.abc import Iterator
from dataclasses import dataclass
from pathlib import Path

import httpx
import psycopg
import pytest

from gobby.runtime_grants.handshake import decode_grant_header
from gobby.runtime_grants.schema import GrantPrincipal, PostgresDirect
from gobby.runtime_grants.service import DeploymentGrantContext, GrantRejection, GrantService
from gobby.runtime_grants.signing import signature_matches
from tests.contracts import recorder_v3, recorder_v3_credentials
from tests.contracts.recorder_v3_credentials import (
    AUTHORIZATION,
    GRANT_HEADER,
    Credential,
    CredentialError,
    RecipeContext,
)
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.runtime_grants.support import StaticRuntime, revision_snapshot

HANDSHAKE_PATH = "/api/runtime/handshake"
# Each invalid grant form and the grant_error_response code the daemon answers it with.
GRANT_FORM_CODES = {
    "grant_tampered": "invalid_signature",
    "grant_wrong_deployment": "wrong_deployment",
    "grant_wrong_schema": "wrong_schema",
    "grant_wrong_api_contract": "wrong_api_contract",
    "grant_stale_epoch": "stale_epoch",
    "grant_expired": "expired",
    "grant_revoked": "revoked",
}
# The forms a recipe builds by changing a minted grant, each refused before revocation is read.
CHANGED_FORMS = [form for form in GRANT_FORM_CODES if form != "grant_revoked"]
FENCING_EPOCH = 4
GRANT_TTL_SECONDS = 3600


@dataclass(frozen=True)
class SigningRun:
    """A run database holding one deployment row: its URL, token, epoch and signing secret."""

    url: str
    token: str
    epoch: int
    secret: str = ""


@pytest.fixture(scope="module")
def signing_run() -> Iterator[SigningRun]:
    """A per-run database on the isolated hub whose deployment row holds a generated secret."""
    with recorder_v3.open_run_database() as run:
        row = SigningRun(
            url=run.url,
            token=secrets.token_hex(8),
            epoch=FENCING_EPOCH,
            secret=secrets.token_urlsafe(32),
        )
        with psycopg.connect(run.url, autocommit=True) as connection:
            connection.execute(
                "CREATE TABLE deployment_runtime (deployment_token text NOT NULL,"
                " fencing_epoch bigint DEFAULT 0 NOT NULL, grant_signing_secret text NOT NULL,"
                " epoch_updated_at timestamp with time zone)"
            )
            connection.execute(
                "INSERT INTO deployment_runtime"
                " (deployment_token, fencing_epoch, grant_signing_secret, epoch_updated_at)"
                " VALUES (%s, %s, %s, now())",
                (row.token, row.epoch, row.secret),
            )
        yield row


def _service(run: SigningRun) -> GrantService:
    snapshot = revision_snapshot(
        1, host="falkor.test", password=None, qdrant_url="http://qdrant.test:6333", api_key=None
    )
    return GrantService(
        runtime=StaticRuntime(snapshot),
        context=DeploymentGrantContext(
            token=run.token, fencing_epoch=run.epoch, signing_secret=run.secret
        ),
    )


def _handshake(service: GrantService) -> httpx.MockTransport:
    """A handshake that issues an interactive grant through the product's service."""

    def answer(request: httpx.Request) -> httpx.Response:
        if request.method != "POST" or request.url.path != HANDSHAKE_PATH:
            return httpx.Response(404, json={})
        now = int(time.time())
        grant = service.issue(
            principal=GrantPrincipal(
                kind="interactive",
                machine_id=str(uuid.uuid4()),
                project_id=str(uuid.uuid4()),
                execution_id=None,
                session_id=None,
            ),
            postgres=PostgresDirect(
                mode="direct",
                dsn=f"postgresql://role:{secrets.token_urlsafe(24)}@127.0.0.1:5432/gobby",
                role_name="gobby_interactive_1",
                credential_generation=3,
                valid_until=now + GRANT_TTL_SECONDS,
            ),
            now=now,
            ttl_seconds=GRANT_TTL_SECONDS,
        )
        return httpx.Response(200, json={"grant": grant.model_dump(mode="json")})

    return httpx.MockTransport(answer)


def _context(run: SigningRun, tmp_path: Path, service: GrantService) -> RecipeContext:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    bootstrap = home / "bootstrap.yaml"
    bootstrap.write_text(f"api_key: {operator}\ndatabase_url: {run.url}\n")
    bootstrap.chmod(0o600)
    client = httpx.Client(transport=_handshake(service), base_url="http://127.0.0.1:47302")
    return RecipeContext(run_home=home, client=client, operator=operator, registry=SecretRegistry())


def _code(service: GrantService, header: str) -> str | None:
    """The rejection code the service answers the presented header with, or None."""
    try:
        grant = decode_grant_header(header)
    except ValueError:
        return "malformed"
    try:
        service.present(grant, now=int(time.time()))
    except GrantRejection as error:
        return error.code
    return None


def _parsed(name: str) -> tuple[Credential | None, str | None]:
    try:
        return recorder_v3_credentials.parse_credential(name), None
    except CredentialError as error:
        return None, str(error)


@pytest.mark.parametrize("form", list(GRANT_FORM_CODES))
def test_an_invalid_grant_form_is_a_declared_form(form: str) -> None:
    parsed, refusal = _parsed(f"invalid:{form}")
    assert refusal is None, f"invalid:{form} is refused: {refusal}"
    assert parsed == Credential(kind="invalid", form=form), f"invalid:{form} does not parse"


@pytest.mark.parametrize("form", CHANGED_FORMS)
def test_an_invalid_grant_form_is_refused_with_its_code(
    signing_run: SigningRun, tmp_path: Path, form: str, caplog: pytest.LogCaptureFixture
) -> None:
    service = _service(signing_run)
    context = _context(signing_run, tmp_path, service)
    minted = recorder_v3_credentials.credential_headers("grant", context=context)
    assert _code(service, minted[GRANT_HEADER]) is None, "the run's service refuses a minted grant"
    refusal: str | None = None
    headers: dict[str, str] = {}
    with caplog.at_level(logging.DEBUG):
        try:
            headers = recorder_v3_credentials.credential_headers(f"invalid:{form}", context=context)
        except CredentialError as error:
            refusal = str(error)
    assert refusal is None, f"the invalid:{form} recipe is refused: {refusal}"
    # Each comparison is made before its assert, so a failure prints no run-generated value.
    is_operator = headers.get(AUTHORIZATION) == f"Bearer {context.operator}"
    assert is_operator, f"invalid:{form} does not present the operator bearer"
    presented = headers.get(GRANT_HEADER, "")
    code = _code(service, presented)
    assert code == GRANT_FORM_CODES[form], f"invalid:{form} is answered {code}"
    resigned = signature_matches(decode_grant_header(presented), signing_run.secret)
    assert resigned is (form != "grant_tampered"), (
        f"invalid:{form} is not signed as its form requires (signed under the run secret: "
        f"{resigned})"
    )
    values = {entry.value for entry in context.registry.entries()}
    is_registered = presented in values and signing_run.secret in values
    assert is_registered, f"invalid:{form} leaves its grant or the signing secret unregistered"
    leaked = signing_run.secret in caplog.text or any(
        signing_run.secret in value for value in headers.values()
    )
    assert not leaked, f"invalid:{form} logs or sends the run's grant signing secret"
