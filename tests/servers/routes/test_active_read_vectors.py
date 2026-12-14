"""Record stable Python config GET responses for the native reader."""

from __future__ import annotations

import json
from pathlib import Path
from types import SimpleNamespace
from typing import cast

import pytest
from fastapi import APIRouter, FastAPI
from fastapi.testclient import TestClient

from gobby.config.runtime import ApplyFailure
from gobby.config.values import ConfigValuesService
from gobby.servers.http import HTTPServer
from gobby.servers.routes.configuration_context import ConfigurationRouteContext
from gobby.servers.routes.configuration_tool_approvals import register_tool_approval_routes
from gobby.servers.routes.configuration_ui_settings import register_ui_setting_routes
from gobby.servers.routes.configuration_values import register_value_routes
from tests.contracts import pilot_scan
from tests.servers.routes.test_config_values_api import (
    _FakeMutations,
    _FakeRuntime,
    _snapshot,
    _UnstartedRuntime,
)

pytestmark = pytest.mark.unit

FIXTURE = (
    Path(__file__).resolve().parents[3] / "crates/gruntime/tests/fixtures/active_read_vectors.json"
)
ROUTES = ("values", "ui-settings", "tool-approvals/global")


def _responses(runtime: _FakeRuntime | _UnstartedRuntime) -> dict[str, object]:
    service = ConfigValuesService(runtime=runtime, mutations=_FakeMutations())
    services = SimpleNamespace(config_runtime=runtime, config_values_service=service)
    context = ConfigurationRouteContext(cast(HTTPServer, SimpleNamespace(services=services)))
    app = FastAPI()
    router = APIRouter(prefix="/api/config")
    register_value_routes(router, context)
    register_ui_setting_routes(router, context)
    register_tool_approval_routes(router, context)
    app.include_router(router)
    result: dict[str, object] = {}
    with TestClient(app) as client:
        for route in ROUTES:
            response = client.get(f"/api/config/{route}")
            result[route] = {"status": response.status_code, "body": response.json()}
    return result


def build_vectors() -> list[dict[str, object]]:
    desired: dict[str, object] = {
        "websocket.ping_interval": 17.0,
        "ai.generation.endpoints.sample.model": "model-a",
        "ui_settings.theme": "dark",
        "ui_settings.fontSize": 18,
        "tool_approvals.global_rules": ["tool:Read"],
        "unknown_fixture_key": "excluded",
    }
    active: dict[str, object] = {
        **desired,
        "websocket.ping_interval": 13.0,
        "ui_settings.theme": "light",
        "ui_settings.fontSize": None,
        "ui_settings.sttEnabled": False,
        "ui_settings.selectedProjectId": "",
        "ui_settings.unknown": "excluded",
        "tool_approvals.global_rules": [" tool:Read ", "", "tool:Read", "tool:Glob"],
    }
    cases: list[tuple[str, dict[str, object], dict[str, object]]] = [
        ("diverged", desired, active),
        ("empty", {}, {}),
        ("empty-approvals", {}, {"tool_approvals.global_rules": []}),
        ("wrong-approval-type", {}, {"tool_approvals.global_rules": "invalid"}),
        ("non-string-approvals", {}, {"tool_approvals.global_rules": [7, False, None, " 7 "]}),
    ]
    rows: list[dict[str, object]] = []
    for name, desired_values, active_values in cases:
        pending = frozenset({"websocket.enabled"}) if name == "diverged" else frozenset()
        failed = (
            {"websocket.ping_interval": ApplyFailure(6, "fixture", frozenset(), "private-detail")}
            if name == "diverged"
            else {}
        )
        snapshot = _snapshot(
            7,
            desired_values=desired_values,
            active_values=active_values,
            pending_restart_keys=pending,
            failed_live_keys=failed,
        )
        state = {
            "desired_values": desired_values,
            "active_values": active_values,
            "desired_overrides": {},
            "pending_restart_keys": sorted(pending),
            "failed_live_keys": {
                key: {"revision": failure.revision, "subscriber": failure.subscriber}
                for key, failure in failed.items()
            },
            "desired_bindings": {},
            "active_bindings": {},
        }
        rows.append(
            {
                "name": name,
                "revision": 7,
                "state": state,
                "responses": _responses(_FakeRuntime(snapshot)),
            }
        )
    rows.append({"name": "missing", "responses": _responses(_UnstartedRuntime())})
    return rows


def render_vectors() -> str:
    return json.dumps(build_vectors(), indent=2, ensure_ascii=False) + "\n"


def test_active_read_vectors_match_python() -> None:
    assert FIXTURE.read_text(encoding="utf-8") == render_vectors()
    assert not (findings := pilot_scan.scan_dirs([FIXTURE])), findings


@pytest.mark.parametrize(
    ("synthetic_input", "is_set"),
    [
        ("synthetic-read-redaction-marker", False),
        ("$secret:fixture_qdrant", True),
        ("${GOBBY_FIXTURE_SECRET}", False),
    ],
)
def test_active_values_redact_synthetic_secrets(synthetic_input: str, is_set: bool) -> None:
    # These inputs and masked results stay in memory, outside the corpus recording.
    flat: dict[str, object] = {
        "databases.qdrant.api_key": synthetic_input,
        "voice.openai_compatible_audio": [{"provider": "example", "api_key": synthetic_input}],
    }
    snapshot = _snapshot(7, desired_values=flat, active_values=flat)
    answer = _responses(_FakeRuntime(snapshot))["values"]
    projection = {
        "databases": {"qdrant": {"api_key": "********" if is_set else None}},
        "voice": {"openai_compatible_audio": [{"provider": "example", "api_key": "********"}]},
    }
    assert answer == {
        "status": 200,
        "body": {
            "revision": 7,
            "desired": projection,
            "active": projection,
            "secret_set": {"databases.qdrant.api_key": {"desired": is_set, "active": is_set}},
            "pending_restart_keys": [],
            "failed_live_keys": {},
        },
    }
    assert synthetic_input not in json.dumps(answer)


if __name__ == "__main__":
    FIXTURE.write_text(render_vectors(), encoding="utf-8")
