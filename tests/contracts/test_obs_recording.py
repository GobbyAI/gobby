"""Coverage of the OBS rows selected by docs/port/map-v2.md."""

import json
import re
from collections.abc import Mapping
from datetime import UTC, datetime, tzinfo
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import Mock

import pytest
from fastapi import APIRouter, FastAPI
from httpx2 import Response
from starlette.testclient import TestClient

from gobby.feedback.storage import FeedbackReviewStore
from gobby.mcp_proxy.tools import metrics as metrics_tools
from gobby.servers.http import HTTPServer
from gobby.servers.routes import metrics as metrics_routes
from gobby.servers.routes.admin import _usage
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.metric_snapshots import MetricSnapshotStorage
from gobby.storage.token_events import TokenEvent, TokenEventStore
from gobby.utils.project_context import reset_project_context, set_project_context
from tests.contracts import http_corpus, pilot_family
from tests.servers.routes.test_browser_sign_in import managed_headers, sign_in_server

__all__ = ["managed_headers", "sign_in_server"]

CONTRACTS = Path(__file__).resolve().parent
OBS_CORPUS = CONTRACTS / "fixtures" / "obs" / "corpus.jsonl"
CALLER_CASES = OBS_CORPUS.with_name("caller_cases.jsonl")
REUSED_HEALTH_FIXTURES = ("health_ok.json", "health_backend_down.json")
FIXED_TIME = datetime(2026, 8, 1, 12, tzinfo=UTC)
FOREIGN_PROJECT = "0b5f0000-0000-4000-8000-000000000f00"
FOREIGN_SESSION = "0b5f0000-0000-4000-8000-000000000f01"

OWNED_ROWS = frozenset(
    {
        "HTTP GET /api/admin/config",
        "HTTP GET /api/admin/metrics",
        "HTTP GET /api/admin/stats",
        "HTTP GET /api/admin/status",
        "HTTP GET /api/admin/tokens/timeseries",
        "HTTP GET /api/admin/usage",
        "HTTP GET /api/admin/usage/ledger",
        "HTTP GET /api/feedback/entries",
        "HTTP GET /api/feedback/review/latest",
        "HTTP GET /api/feedback/review/{run_id}",
        "HTTP GET /api/feedback/review/{run_id}/observations",
        "HTTP GET /api/feedback/review/{run_id}/results",
        "HTTP GET /api/feedback/runs",
        "HTTP GET /api/feedback/status",
        "HTTP GET /api/metrics/current",
        "HTTP GET /api/metrics/snapshots",
        "HTTP GET /api/observations/unmodeled",
        "HTTP GET /api/traces",
        "HTTP GET /api/traces/{trace_id}",
        "HTTP POST /api/feedback/review",
        "MCP HTTP gobby:status",
        "MCP gobby-feedback:get_review_observations",
        "MCP gobby-feedback:get_review_results",
        "MCP gobby-feedback:submit_review",
        "MCP gobby-hub:hub_stats",
        "MCP gobby-metrics:cleanup_old_metrics",
        "MCP gobby-metrics:get_failing_tools",
        "MCP gobby-metrics:get_metrics_timeseries",
        "MCP gobby-metrics:get_provider_capacity",
        "MCP gobby-metrics:get_retention_stats",
        "MCP gobby-metrics:get_rule_metrics",
        "MCP gobby-metrics:get_session_tools",
        "MCP gobby-metrics:get_skill_metrics",
        "MCP gobby-metrics:get_tool_metrics",
        "MCP gobby-metrics:get_tool_success_rate",
        "MCP gobby-metrics:get_top_tools",
        "MCP gobby-metrics:get_usage_ledger",
        "MCP gobby-metrics:get_usage_report",
        "MCP gobby-metrics:reset_metrics",
        "MCP gobby-metrics:reset_tool_metrics",
    }
)


def _assert_operation_matches(row: str, case: Mapping[str, Any]) -> None:
    name = case["name"]
    assert case["ledger_key"] == row, name
    if row.startswith("HTTP "):
        _, method, route = row.split()
        request = case["request"]
        assert request["method"] == method, name
        pattern = re.sub(r"\\\{[^{}]+\\\}", "[^/]+", re.escape(route))
        assert re.fullmatch(pattern, request["path"]), name
    else:
        invocation = case["invocation"]
        transport = " HTTP" if invocation["transport"] == "http" else ""
        assert f"MCP{transport} {invocation['server']}:{invocation['tool']}" == row, name


def _caller_cases() -> list[dict[str, Any]]:
    return [json.loads(line) for line in CALLER_CASES.read_text(encoding="utf-8").splitlines()]


def test_obs_recording_covers_owned_rows() -> None:
    try:
        lines = OBS_CORPUS.read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        lines = []

    entries = [json.loads(line) for line in lines if line.strip()]
    recorded_rows = {entry["ledger_key"] for entry in entries}
    missing_rows = OWNED_ROWS - recorded_rows
    assert not missing_rows, "Missing OBS recordings:\n" + "\n".join(sorted(missing_rows))
    assert recorded_rows == OWNED_ROWS
    assert len(entries) == len(recorded_rows), "Each OBS row needs one index entry"

    caller_cases = _caller_cases()
    for case in caller_cases:
        if case["credential"] == "browser":
            if case.get("response", {}).get("code") != "browser_authority_refused":
                assert case.get("classification") in {
                    "d84_confined_filter",
                    "python_parity",
                    "s3_pending_waiver",
                }, case["name"]
                assert re.fullmatch(r"src/gobby/.+\.py:\d+", case.get("source", "")), case["name"]

    cases = {
        case["name"]: case for case in [*pilot_family.family_cases("obs", "obs_mcp"), *caller_cases]
    }
    referenced: set[str] = set()
    for entry in entries:
        row = entry["ledger_key"]
        assert entry["cases"], row
        for name in entry["cases"]:
            assert name in cases, f"{row} references missing case {name}"
            assert name not in referenced, f"Duplicate OBS recording {name}"
            referenced.add(name)
            _assert_operation_matches(row, cases[name])
    assert referenced == cases.keys()

    for filename in REUSED_HEALTH_FIXTURES:
        fixture = json.loads((CONTRACTS / "http" / filename).read_text(encoding="utf-8"))
        assert fixture["family"] == "health", filename
        assert fixture["request"]["method"] == "GET", filename
        assert fixture["request"]["path"] == "/api/health", filename


def _assert_response(case: Mapping[str, Any], response: Response) -> None:
    name = case["name"]
    body = response.json()
    if "base_case" in case:
        base_name = case["base_case"]
        base = json.loads((pilot_family.V3_DIR / f"{base_name}.json").read_text(encoding="utf-8"))
        assert base["ledger_key"] == case["ledger_key"], name
        expected = base["response"]
        actual = {"status": response.status_code, "headers": expected["headers"], "body": body}
        for header, value in expected["headers"].items():
            assert response.headers[header] == value, name
        masked = http_corpus.apply_masks({"response": actual}, base.get("mask", []))
        assert masked["response"] == expected, name
        return

    expected = case["response"]
    assert response.status_code == expected["status"], name
    if "code" in expected:
        assert body["code"] == expected["code"], name
    if "projection" in expected:
        projection = expected["projection"]
        for field in projection["path"]:
            body = body[field]
        assert body == projection["value"], name


def _seed_foreign_obs(database: HubDatabase) -> None:
    with database.transaction() as conn:
        for seed in ("obs_mcp_feedback_runs.sql", "obs_traces_spans.sql"):
            conn.execute((pilot_family.V3_DIR / "seeds" / seed).read_text(encoding="utf-8"))
    TokenEventStore(database).record(
        TokenEvent(
            session_id=FOREIGN_SESSION,
            project_id=FOREIGN_PROJECT,
            message_id="synthetic-obs-foreign",
            source="claude",
            origin="transcript",
            model=None,
            input_tokens=10,
            output_tokens=5,
            cache_creation_tokens=0,
            cache_read_tokens=0,
            event_at=FIXED_TIME,
            api_calls=1,
        )
    )


@pytest.mark.integration
def test_obs_record_confined_browser(
    sign_in_server: HTTPServer,
    managed_headers: dict[str, str],
    hub_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _seed_foreign_obs(hub_db)
    MetricSnapshotStorage(hub_db).save_snapshot({"synthetic_sample": 4})
    feedback = SimpleNamespace(store=FeedbackReviewStore(hub_db))
    monkeypatch.setattr(sign_in_server.services, "feedback_review_service", feedback)
    monkeypatch.setattr(metrics_routes, "get_all_metrics", lambda: {"synthetic_sample": 4})

    with TestClient(
        sign_in_server.app, base_url="http://127.0.0.1:43210", client=("127.0.0.1", 50000)
    ) as client:
        link = client.post("/api/auth/sign-in-link", headers=managed_headers)
        assert link.status_code == 200
        assert client.get(link.json()["url"], follow_redirects=False).status_code == 303
        for case in _caller_cases():
            if case["credential"] != "browser":
                continue
            if "invocation" in case:
                tool = case["invocation"]
                response = client.post(
                    "/api/mcp/tools/call",
                    json={
                        "server_name": tool["server"],
                        "tool_name": tool["tool"],
                        "arguments": {},
                    },
                )
            else:
                request = case["request"]
                query = case.get("query", {})
                if "base_case" in case:
                    base_name = case["base_case"]
                    base = json.loads(
                        (pilot_family.V3_DIR / f"{base_name}.json").read_text(encoding="utf-8")
                    )
                    assert request == {name: base["request"][name] for name in ("method", "path")}
                    query = base["request"]["query"]
                response = client.request(request["method"], request["path"], params=query)
            _assert_response(case, response)


@pytest.mark.integration
def test_obs_record_usage_ledger_bearer(
    sign_in_server: HTTPServer,
    managed_headers: dict[str, str],
    hub_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _seed_foreign_obs(hub_db)
    monkeypatch.setattr(_usage, "get_project_context", lambda: None)
    router = APIRouter(prefix="/api/admin")
    _usage.register_usage_routes(router, sign_in_server)
    backend = FastAPI()
    backend.include_router(router)
    cases = {case["name"]: case for case in _caller_cases()}
    agent = cases["obs_gap_ledger_agent_refused"]
    params = {"session_id": FOREIGN_SESSION}
    with TestClient(
        sign_in_server.app, base_url="http://127.0.0.1:43210", client=("127.0.0.1", 50000)
    ) as client:
        response = client.get(agent["request"]["path"], headers=managed_headers, params=params)
        _assert_response(agent, response)

    # Exercise the Python route without front-door admission for the D18 observation.
    unverified = cases["obs_gap_ledger_unverified"]
    with TestClient(backend) as client:
        response = client.get(
            unverified["request"]["path"],
            headers={"Authorization": "Bearer synthetic-unverified"},
            params=params,
        )
        _assert_response(unverified, response)


class _FixedClock:
    @staticmethod
    def now(tz: tzinfo) -> datetime:
        return FIXED_TIME.astimezone(tz)


def test_obs_record_metrics_arguments_under_project_dispatch(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(metrics_tools, "datetime", _FixedClock)
    manager = Mock(
        **{
            "get_metrics.return_value": {},
            "get_top_tools.return_value": [],
            "get_failing_tools.return_value": [],
            "get_tool_success_rate.return_value": 0.5,
        }
    )
    events = Mock(
        **{
            "get_session_tool_breakdown.return_value": [],
            "get_rule_stats.return_value": [],
            "get_skill_stats.return_value": [],
            "get_timeseries.return_value": {},
        }
    )
    stores = {"manager": manager, "events": events}
    registry = metrics_tools.create_metrics_registry(manager, event_store=events)
    dispatch = set_project_context({"id": "0b5f0000-0000-4000-8000-000000000a00"})
    try:
        for case in _caller_cases():
            if case["credential"] != "agent_project_dispatch":
                continue
            tool = registry.get_tool(case["invocation"]["tool"])
            assert tool is not None, case["name"]
            result = tool(**case["arguments"])
            assert result["success"] == case["response"]["success"], case["name"]
            observed = [
                {
                    "target": target,
                    "call": method,
                    "args": list(args),
                    "kwargs": {
                        key: value.isoformat() if isinstance(value, datetime) else value
                        for key, value in kwargs.items()
                    },
                }
                for target, store in stores.items()
                for method, args, kwargs in store.mock_calls
            ]
            assert observed == case["effects"], case["name"]
            for store in stores.values():
                store.reset_mock()
    finally:
        reset_project_context(dispatch)
