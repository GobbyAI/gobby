"""AG-1 recorder checks: observe Python through isolated synthetic launch doubles."""

from __future__ import annotations

import json
import os
from pathlib import Path
from unittest.mock import AsyncMock, Mock

import pytest

from gobby.mcp_proxy.tools.spawn_agent._provider_resolution import (
    incompatible_spawn_model_provider_after_recollect,
)
from gobby.providers.capabilities.resolve import CapabilityResolver
from tests.contracts import agents_launch_corpus, pilot_family
from tests.contracts.agents_launch_recorder import RECORD_ENV
from tests.contracts.test_corpus_agents_mcp import (
    HASH_FILE,
    _schema_cases,
    _schema_tool,
    schema_hash,
)

pytestmark = pytest.mark.unit

CONTRACTS = Path(__file__).resolve().parent
LAUNCH_CASES = CONTRACTS / "agents_launch" / "cases" / "ag1_spawn.json"
GATE_CASE = CONTRACTS / "ag1_refresh_gate.json"


def test_spawn_recorder_uses_fake_provider() -> None:
    document = json.loads(LAUNCH_CASES.read_text())
    recording = os.environ.get(RECORD_ENV) == "1"
    # replay_case installs the strict subprocess guard and fake terminal runtime.
    # Provision the isolated test schema before any guarded replay.
    with agents_launch_corpus.hub_schema():
        for case in document["cases"]:
            observed = agents_launch_corpus.replay_case(case)
            reply = observed["result"]["spawn"]
            launches = [item for item in observed["launches"] if item["create_calls"]]
            case_id = case["id"]
            if case_id.endswith("-refused"):
                assert reply["success"] is False
                assert launches == [], f"{case_id}: refusal reached the fake launcher"
            else:
                assert reply["success"] is True, reply
                assert len(launches) == 1, case_id
                assert launches[0]["create_calls"] == 1
                assert "<case>/bin/claude" in launches[0]["request"]["command"]
                if case_id == "ag1-claim-task":
                    assert (
                        observed["rows"]["tasks"][0]["claimed_by_session_id"]
                        == reply["child_session_id"]
                    )
                elif case_id == "ag1-unclaimed-task":
                    assert observed["rows"]["tasks"][0]["claimed_by_session_id"] is None
                elif case_id == "ag1-resume-expired":
                    assert reply["child_session_id"] == "@session:seat@"
            if recording:
                case["expect"] = observed
            else:
                assert observed == case["expect"], case_id
    if recording:
        agents_launch_corpus.write_document(LAUNCH_CASES, document)


@pytest.mark.asyncio
async def test_ag1_refresh_recording() -> None:
    resolver = Mock(spec=CapabilityResolver)
    resolver.find_model.return_value = object()
    resolver.providers_for_model.return_value = ()
    resolver.has_authoritative_provider_catalog.return_value = True
    refresher = Mock()
    refresher.refresh_provider = AsyncMock(return_value=True)
    hit = await incompatible_spawn_model_provider_after_recollect(
        provider="claude", model="synthetic-listed-model", resolver=resolver, refresher=refresher
    )
    assert hit is None
    refresher.refresh_provider.assert_not_awaited()

    resolver.find_model.return_value = None
    miss = await incompatible_spawn_model_provider_after_recollect(
        provider="claude", model="synthetic-missing-model", resolver=resolver, refresher=refresher
    )
    refresher.refresh_provider.assert_awaited_once_with("claude")
    assert miss is not None
    observed = {"hit": None, "miss": miss.to_response(), "refresh": ["claude"]}
    if os.environ.get(RECORD_ENV) == "1":
        agents_launch_corpus.write_document(GATE_CASE, observed)
    else:
        assert observed == json.loads(GATE_CASE.read_text())


def test_ag1_schema_hashes_follow_recording() -> None:
    cases = pilot_family.family_cases("agents_mcp")
    rows = []
    for (server, name), case in sorted(_schema_cases(cases).items()):
        schema = _schema_tool(case)
        assert schema is not None, name
        rows.append({"tool": f"{server}:{name}", "sha256": schema_hash(schema)})
    if os.environ.get(RECORD_ENV) == "1":
        HASH_FILE.write_text(json.dumps(rows, indent=2) + "\n")
    else:
        assert rows == json.loads(HASH_FILE.read_text())


def test_ag1_http_admission_refusals_have_no_effects() -> None:
    cases = {case["name"]: case for case in pilot_family.family_cases("agents_http")}
    expected = {
        "agents_http_admission_post_agents_spawn_none": "missing_auth",
        "agents_http_admission_post_agents_spawn_agent_token": "route_not_permitted",
        "agents_http_admission_post_agents_spawn_own_session_token": "route_not_permitted",
    }
    for name, code in expected.items():
        case = cases[name]
        assert case["response"]["status"] == 401
        assert case["response"]["body"]["code"] == code
        assert {entry["table"] for entry in case["db_delta"]} >= {
            "agent_runs",
            "sessions",
            "terminals",
        }
        for entry in case["db_delta"]:
            assert entry["recorded"] == {"added": [], "removed": [], "changed": []}, name
