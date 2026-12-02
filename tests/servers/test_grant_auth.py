"""Grant presentation helpers."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Literal

import pytest

from gobby.runtime_grants import RequiredCapability
from gobby.runtime_grants.schema import GrantBundle, GrantPrincipal
from gobby.servers.grant_auth import (
    _GRANT_ROUTES,
    AuthDecision,
    bearer_matches_grant,
    match_grant_route,
    present_or_reject,
)
from gobby.storage.hub.protocol import HubDatabase
from gobby.utils.local_token import AgentApiTokenClaims

pytestmark = pytest.mark.unit

MACHINE_ID = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
PROJECT_ID = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
EXECUTION_ID = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee"

PrincipalKind = Literal["interactive", "agent_run", "tool_chat", "maintenance"]


def _managed_claims(kind: str | None) -> AgentApiTokenClaims:
    return AgentApiTokenClaims(
        session_id=EXECUTION_ID,
        project_id=PROJECT_ID,
        machine_id=MACHINE_ID,
        iat=1_700_000_000,
        exp=1_700_003_600,
        managed_execution_id=EXECUTION_ID,
        kind=kind,
    )


def _principal(kind: PrincipalKind) -> GrantPrincipal:
    return GrantPrincipal(
        kind=kind,
        machine_id=MACHINE_ID,
        project_id=PROJECT_ID,
        execution_id=EXECUTION_ID,
        session_id=None,
    )


@pytest.mark.parametrize(
    ("token_kind", "principal_kind", "expected"),
    [
        ("maintenance", "maintenance", True),
        ("maintenance", "tool_chat", False),
        ("tool_chat", "tool_chat", True),
        ("tool_chat", "maintenance", False),
        (None, "tool_chat", True),
        (None, "maintenance", False),
        ("agent_run", "agent_run", False),
    ],
)
def test_bearer_matches_grant_binds_managed_execution_kind(
    token_kind: str | None, principal_kind: PrincipalKind, expected: bool
) -> None:
    """A managed_execution_id token matches only the grant kind its `kind` claim names."""
    matched = bearer_matches_grant(
        _principal(principal_kind),
        claims=_managed_claims(token_kind),
        local_machine_id=MACHINE_ID,
    )
    assert matched is expected


def test_bearer_matches_grant_agent_run_token_matches_only_agent_run_grant() -> None:
    claims = AgentApiTokenClaims(
        session_id="cccccccc-cccc-4ccc-8ccc-cccccccccccc",
        project_id=PROJECT_ID,
        machine_id=MACHINE_ID,
        iat=1_700_000_000,
        exp=1_700_003_600,
        agent_run_id=EXECUTION_ID,
    )
    assert bearer_matches_grant(_principal("agent_run"), claims=claims, local_machine_id=MACHINE_ID)
    assert not bearer_matches_grant(
        _principal("maintenance"), claims=claims, local_machine_id=MACHINE_ID
    )


class _NeverPresenter:
    """GrantPresenter that must not be reached when the header fails to decode."""

    def present(
        self,
        grant: GrantBundle,
        *,
        now: int | None = None,
        required: RequiredCapability | None = None,
    ) -> GrantBundle:
        raise AssertionError("present() must not run for an undecodable grant header")


def test_present_or_reject_does_not_leak_decode_errors() -> None:
    raw = "%%%not-a-grant%%%"
    decision = present_or_reject(_NeverPresenter(), raw, now=0, required=None)
    assert isinstance(decision, AuthDecision)
    assert decision.allowed is False
    assert decision.code == "invalid_signature"
    assert decision.message == "invalid grant"
    assert raw not in (decision.message or "")


def test_present_or_reject_refuses_signed_grant_carrying_image_extraction_capability() -> None:
    from tests.runtime_grants.support import (
        GOLDEN_SECRET,
        grant_header_for_wire,
        signed_wire_with_capability,
    )

    golden = Path(__file__).resolve().parents[1] / "runtime_grants/golden/direct_datastores.json"
    wire = json.loads(golden.read_bytes())
    raw = signed_wire_with_capability(wire, "vision_extract", {"mode": "daemon"}, GOLDEN_SECRET)
    decision = present_or_reject(
        _NeverPresenter(), grant_header_for_wire(raw), now=0, required=None
    )
    assert isinstance(decision, AuthDecision)
    assert decision.allowed is False
    assert decision.code == "invalid_signature"
    assert decision.status_code == 401
    assert decision.message == "invalid grant"


def test_removed_savings_route_has_no_grant_entry() -> None:
    # gcode's savings POST had no daemon handler; the reporting and its grant
    # entry are removed together (#25704), so the table names only served routes.
    assert match_grant_route("POST", "/api/admin/savings/record") is None


def test_grant_routes_carry_no_image_extraction_route() -> None:
    assert [entry.route for entry in _GRANT_ROUTES if "/vision/" in entry.route] == []
    assert match_grant_route("GET", "/api/llm/vision/status") is None
    assert match_grant_route("POST", "/api/llm/vision/extract") is None


def test_interactive_grant_through_forwarded_machine_is_refused(
    temp_db: HubDatabase, tmp_path: Path
) -> None:
    from gobby.runtime_grants import encode_grant_header
    from tests.servers.test_auth_service import (
        _GRANT_NOW,
        _OPERATOR_IDENTITY,
        _grant_auth_service,
        _grant_service,
        _request,
        _signed_presentation_grant,
    )

    service, headers = _grant_auth_service(temp_db, tmp_path)
    service.bind_runtime(
        grant_service=_grant_service(),
        local_machine_id="hub-machine",
        clock=lambda: _GRANT_NOW + 10,
        front_door_secret=_OPERATOR_IDENTITY["X-Gobby-Front-Door"],
    )
    grant = _signed_presentation_grant(machine_id="node-machine")
    headers.update(
        {
            "X-Gobby-Machine-Id": "node-machine",
            "X-Gobby-Runtime-Grant": encode_grant_header(grant),
        }
    )
    refused = service.authenticate(_request(headers, path="/api/llm/status"))
    assert refused.allowed is False
    assert refused.code == "session_requires_bound_credential"
    assert refused.status_code == 403
    forged = service.authenticate(
        _request(headers | {"X-Gobby-Machine-Id": "hub-machine"}, path="/api/llm/status")
    )
    assert forged.allowed is False
    assert forged.code == "session_requires_bound_credential"
    assert forged.status_code == 403
