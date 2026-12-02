"""Invalid runtime-grant forms of the pilot credential recipes.

Each form presents the operator bearer with a grant that the daemon refuses with one
grant_error_response code: a minted grant whose signature is tampered, a minted grant re-signed
under the run's grant signing secret with one field wrong, a minted grant re-signed with the
capability its route requires withdrawn, and a minted grant revoked after it was minted. The
signing secret lives in the run database the run home's bootstrap names, in a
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
from gobby.runtime_grants.schema import (
    AIDaemonCapability,
    AIUnavailableCapability,
    BrokeredCapability,
    BrokerOperation,
    GrantBundle,
    GrantPrincipal,
    PostgresDirect,
)
from gobby.runtime_grants.service import (
    DeploymentGrantContext,
    GrantRejection,
    GrantService,
    RequiredCapability,
)
from gobby.runtime_grants.signing import signature_matches
from gobby.servers.grant_auth import match_grant_route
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
    "grant_wrong_capability": "wrong_capability",
}
WRONG_CAPABILITY = "grant_wrong_capability"
# The forms a recipe builds by changing a minted grant, each refused before revocation is read
# and with no request to target: the wrong-capability form is refused only on a grant route.
CHANGED_FORMS = [
    form for form in GRANT_FORM_CODES if form not in ("grant_revoked", WRONG_CAPABILITY)
]
# Grant routes whose required capability the mock handshake issues, each as (method, path).
CAPABILITY_ROUTES = [
    ("POST", "/api/llm/generate"),
    ("POST", "/api/llm/chat/completions"),
    ("GET", "/api/llm/status"),
    ("POST", "/api/code-index/graph/clear"),
]
# Requests the wrong-capability form cannot target: none, a route outside the grant route table,
# and a grant route whose required capability the mock handshake issues as unavailable.
UNTARGETABLE_REQUESTS = {
    "no_request": None,
    "not_a_grant_route": {"method": "GET", "path": "/api/runtime/config"},
    "capability_not_issued": {"method": "GET", "path": "/api/llm/vision/status"},
}
# A broker operation no minted grant lists.
EXTRA_OPERATION = BrokerOperation(name="synthetic_operation", method="POST", path="/synthetic")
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


def _issue(service: GrantService) -> GrantBundle:
    """An interactive grant issued through the product's service, as the handshake issues it."""
    now = int(time.time())
    return service.issue(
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


def _handshake(
    service: GrantService, issued: list[GrantBundle] | None = None
) -> httpx.MockTransport:
    """A handshake that issues an interactive grant through the product's service.

    Each grant it issues is appended to ``issued`` when a list is given.
    """

    def answer(request: httpx.Request) -> httpx.Response:
        if request.method != "POST" or request.url.path != HANDSHAKE_PATH:
            return httpx.Response(404, json={})
        grant = _issue(service)
        if issued is not None:
            issued.append(grant)
        return httpx.Response(200, json={"grant": grant.model_dump(mode="json")})

    return httpx.MockTransport(answer)


def _context(
    run: SigningRun,
    tmp_path: Path,
    service: GrantService,
    issued: list[GrantBundle] | None = None,
) -> RecipeContext:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    bootstrap = home / "bootstrap.yaml"
    bootstrap.write_text(f"api_key: {operator}\ndatabase_url: {run.url}\n")
    bootstrap.chmod(0o600)
    client = httpx.Client(transport=_handshake(service, issued), base_url="http://127.0.0.1:47302")
    return RecipeContext(run_home=home, client=client, operator=operator, registry=SecretRegistry())


def _code(
    service: GrantService, header: str, required: RequiredCapability | None = None
) -> str | None:
    """The rejection code the service answers the presented header with, or None."""
    try:
        grant = decode_grant_header(header)
    except ValueError:
        return "malformed"
    try:
        service.present(grant, now=int(time.time()), required=required)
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


def _wrong_capability(
    context: RecipeContext, sent: dict[str, str] | None
) -> tuple[dict[str, str], str | None]:
    """The wrong-capability form's headers for the request ``sent``, or the recipe's refusal."""
    try:
        headers = recorder_v3_credentials.credential_headers(
            f"invalid:{WRONG_CAPABILITY}", context=context, request=sent
        )
    except CredentialError as error:
        return {}, str(error)
    return headers, None


@pytest.mark.parametrize(("method", "path"), CAPABILITY_ROUTES)
def test_the_wrong_capability_form_withdraws_the_capability_its_route_requires(
    signing_run: SigningRun, tmp_path: Path, method: str, path: str
) -> None:
    route = match_grant_route(method, path)
    assert route is not None, f"{method} {path} is not a grant route"
    service = _service(signing_run)
    issued: list[GrantBundle] = []
    context = _context(signing_run, tmp_path, service, issued)
    headers, refusal = _wrong_capability(context, {"method": method, "path": path})
    assert refusal is None, f"the wrong-capability recipe is refused on {method} {path}: {refusal}"
    assert len(issued) == 1, f"the recipe minted {len(issued)} grants, not one"
    minted = issued[0]
    # Each comparison is made before its assert, so a failure prints no run-generated value.
    is_operator = headers.get(AUTHORIZATION) == f"Bearer {context.operator}"
    assert is_operator, "the wrong-capability form does not present the operator bearer"
    header = headers.get(GRANT_HEADER, "")
    code = _code(service, header, route.required)
    assert code == "wrong_capability", f"{method} {path} answers the form {code}"
    unrequired = _code(service, header)
    assert unrequired is None, (
        f"the form's grant is refused {unrequired} with no capability required"
    )
    presented = decode_grant_header(header)
    resigned = signature_matches(presented, signing_run.secret)
    assert resigned, "the form's grant is not signed under the run's grant signing secret"
    before = minted.capabilities.model_dump(mode="json")
    after = presented.capabilities.model_dump(mode="json")
    changed = sorted(name for name in before if before[name] != after[name])
    assert changed == [route.required.name], f"the form changes the capabilities {changed}"
    withdrawn = after[route.required.name].get("mode")
    assert withdrawn == "unavailable", f"the withdrawn capability's mode is {withdrawn}"
    unsigned = {"capabilities", "payload_checksum", "signature"}
    same_rest = minted.model_dump(mode="json", exclude=unsigned) == presented.model_dump(
        mode="json", exclude=unsigned
    )
    assert same_rest, "the form changes a grant field outside its capabilities"
    values = {entry.value for entry in context.registry.entries()}
    is_registered = header in values and signing_run.secret in values
    assert is_registered, "the form leaves its grant or the signing secret unregistered"


@pytest.mark.parametrize("sent_name", list(UNTARGETABLE_REQUESTS))
def test_the_wrong_capability_form_refuses_a_request_it_cannot_target(
    signing_run: SigningRun, tmp_path: Path, sent_name: str
) -> None:
    _credential, parse_refusal = _parsed(f"invalid:{WRONG_CAPABILITY}")
    assert parse_refusal is None, f"invalid:{WRONG_CAPABILITY} is refused: {parse_refusal}"
    issued: list[GrantBundle] = []
    context = _context(signing_run, tmp_path, _service(signing_run), issued)
    _headers, refusal = _wrong_capability(context, UNTARGETABLE_REQUESTS[sent_name])
    assert refusal is not None, f"the wrong-capability form is built for {sent_name}"
    if sent_name != "capability_not_issued":
        assert not issued, f"the form minted a grant before refusing {sent_name}"


def test_a_capability_change_that_withdraws_nothing_or_adds_one_is_refused(
    signing_run: SigningRun, tmp_path: Path
) -> None:
    check = getattr(recorder_v3_credentials, "check_capability_removal", None)
    assert check is not None, "the recipe module has no capability removal check"
    issued: list[GrantBundle] = []
    context = _context(signing_run, tmp_path, _service(signing_run), issued)
    recorder_v3_credentials.credential_headers("grant", context=context)
    assert len(issued) == 1, f"the grant recipe minted {len(issued)} grants, not one"
    minted = issued[0]
    issued_vision = minted.capabilities.vision_extract.mode
    assert issued_vision == "unavailable", "the mock handshake issues the vision capability"

    def changed(grant: GrantBundle, **capabilities: object) -> GrantBundle:
        return grant.model_copy(
            update={"capabilities": grant.capabilities.model_copy(update=capabilities)}
        )

    withdrawn = changed(minted, text_generate=AIUnavailableCapability())
    refused_changes = {
        "unchanged": minted,
        "adds": changed(minted, vision_extract=AIDaemonCapability()),
        "withdraws_and_adds": changed(withdrawn, vision_extract=AIDaemonCapability()),
        "adds_an_operation": changed(
            withdrawn,
            broker_operations=(*minted.capabilities.broker_operations, EXTRA_OPERATION),
        ),
        "changes_another_field": withdrawn.model_copy(
            update={"api_contract": minted.api_contract + 1}
        ),
    }
    built: list[str] = []
    for name, presented in refused_changes.items():
        try:
            check(minted, presented)
        except CredentialError:
            continue
        built.append(name)
    assert not built, f"the capability removal check accepts {built}"
    try:
        check(minted, withdrawn)
    except CredentialError as error:
        pytest.fail(f"the check refuses a grant with one capability withdrawn: {error}")


# A signing run that no database holds: the service issues and checks grants in memory only.
OFFLINE_RUN = SigningRun(
    url="", token=secrets.token_hex(8), epoch=FENCING_EPOCH, secret=secrets.token_urlsafe(32)
)
NO_OP_REFUSAL = "withdraws no capability"


def _brokered_graph(grant: GrantBundle) -> BrokeredCapability:
    graph = grant.capabilities.falkordb
    assert isinstance(graph, BrokeredCapability), "the mint does not broker the graph store"
    return graph


def _offline_minted() -> GrantBundle:
    """A minted grant from the product's service with no run database and a brokered graph."""
    minted = _issue(_service(OFFLINE_RUN))
    assert len(minted.capabilities.broker_operations) > 1, "the mint lists one broker operation"
    assert len(_brokered_graph(minted).operations) > 1, "the mint brokers one graph operation"
    return minted


def _with_capabilities(grant: GrantBundle, **capabilities: object) -> GrantBundle:
    return grant.model_copy(
        update={"capabilities": grant.capabilities.model_copy(update=capabilities)}
    )


def _reordered_graph(grant: GrantBundle) -> GrantBundle:
    graph = _brokered_graph(grant)
    reversed_graph = graph.model_copy(update={"operations": tuple(reversed(graph.operations))})
    return _with_capabilities(grant, falkordb=reversed_graph)


def _refusal(minted: GrantBundle, presented: GrantBundle) -> str | None:
    try:
        recorder_v3_credentials.check_capability_removal(minted, presented)
    except CredentialError as error:
        return str(error)
    return None


def test_a_capability_change_that_only_reorders_or_duplicates_operations_is_a_no_op() -> None:
    minted = _offline_minted()
    operations = minted.capabilities.broker_operations
    no_op_changes = {
        "reorders_broker_operations": _with_capabilities(
            minted, broker_operations=tuple(reversed(operations))
        ),
        "duplicates_a_broker_operation": _with_capabilities(
            minted, broker_operations=(*operations, operations[0])
        ),
        "reorders_a_brokered_capability": _reordered_graph(minted),
    }
    misjudged = {
        name: refusal
        for name, presented in no_op_changes.items()
        if NO_OP_REFUSAL not in (refusal := _refusal(minted, presented) or "")
    }
    assert not misjudged, f"a reorder or duplicate is not refused as a no-op: {misjudged}"


def test_a_withdrawal_alongside_a_reorder_is_accepted() -> None:
    minted = _offline_minted()
    withdrawn = _with_capabilities(minted, text_generate=AIUnavailableCapability())
    accepted_changes = {
        "withdraws_one": withdrawn,
        "withdraws_and_reorders_broker_operations": _with_capabilities(
            withdrawn, broker_operations=tuple(reversed(minted.capabilities.broker_operations))
        ),
        "withdraws_and_reorders_a_brokered_capability": _reordered_graph(withdrawn),
    }
    refused = {
        name: refusal
        for name, presented in accepted_changes.items()
        if (refusal := _refusal(minted, presented)) is not None
    }
    assert not refused, f"the check refuses a withdrawal whose operations are reordered: {refused}"
