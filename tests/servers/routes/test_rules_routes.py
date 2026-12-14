"""Tests for rule HTTP API routes.

Verifies rule-specific endpoints at /api/rules:
- GET /api/rules: list rules with event/group/enabled filters
- POST /api/rules: create a new rule (validates with RuleDefinitionBody)
- GET /api/rules/{name}: get rule by name
- PUT /api/rules/{name}: update rule fields
- DELETE /api/rules/{name}: soft-delete (bundled protected)
- PUT /api/rules/{name}/toggle: toggle enabled state
- GET /api/rules/groups: list distinct rule groups
"""

from __future__ import annotations

import json
import logging
from typing import Any, Literal
from unittest.mock import MagicMock, PropertyMock

import pytest
from starlette.testclient import TestClient

from gobby.config.app import DaemonConfig
from gobby.config.runtime import ConfigRuntime
from gobby.config.runtime_models import ConfigSnapshot
from gobby.storage.definitions.pipelines import PipelineDefinitionManager
from gobby.storage.definitions.rules import RuleDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from tests.servers.conftest import StubConfigRuntime, create_http_server

pytestmark = [pytest.mark.unit, pytest.mark.usefixtures("authenticated_http_requests")]


@pytest.mark.parametrize("operator", [False, True])
@pytest.mark.parametrize("operation", ["update", "bulk-toggle", "toggle", "delete"])
def test_guarded_rule_routes_use_authenticated_operator_identity(
    client: TestClient,
    def_manager: RuleDefinitionManager,
    monkeypatch: pytest.MonkeyPatch,
    operator: bool,
    operation: str,
) -> None:
    from gobby.servers.auth_service import AuthService
    from gobby.utils.local_token import AgentApiTokenClaims

    claims = AgentApiTokenClaims(
        "synthetic-session", "synthetic-project", "synthetic-machine", 1, 9999999999
    )
    monkeypatch.setattr(AuthService, "break_glass_admits", lambda _self, _request: operator)
    monkeypatch.setattr(
        AuthService, "_verified_agent_claims_for_token", lambda _self, _request, _token: claims
    )
    body: dict[str, Any] = {
        "event": "turn_start",
        "effects": [
            {
                "type": "set_variable",
                "variable": "project_policy",
                "value": {"security_paths": ["src/**"]},
            }
        ],
    }
    replacement: dict[str, Any] = {
        "event": "turn_start",
        "effects": [{"type": "set_variable", "variable": "ordinary", "value": 1}],
    }
    row = def_manager.create(
        name="synthetic-reserved-policy", definition_json=body, source="installed"
    )
    headers = {"Authorization": "Bearer synthetic-agent-token"}
    if operation == "update":
        response = client.put(
            f"/api/rules/{row.name}",
            headers=headers,
            json={"definition": replacement},
        )
    elif operation == "bulk-toggle":
        response = client.put(
            "/api/rules/bulk-toggle",
            headers=headers,
            json={"source": "installed", "enabled": False},
        )
    elif operation == "toggle":
        response = client.put(
            f"/api/rules/{row.name}/toggle", headers=headers, json={"enabled": False}
        )
    else:
        response = client.delete(f"/api/rules/{row.name}", headers=headers)
    if operator:
        assert response.status_code == 200, response.text
    elif operation == "bulk-toggle":
        assert response.status_code == 200
        assert response.json()["partial"] is True
        assert response.json()["count"] == 0
    else:
        assert response.status_code == 403, response.text
    current = def_manager.get(row.id, include_deleted=True)
    if not operator:
        assert current.definition_json == row.definition_json
        assert current.enabled is True
        assert current.deleted_at is None
    elif operation in {"bulk-toggle", "toggle"}:
        assert current.enabled is False
    elif operation == "delete":
        assert current.deleted_at is not None
    else:
        assert current.definition_json != row.definition_json


@pytest.fixture
def db(hub_db: HubDatabase) -> HubDatabase:
    return hub_db


@pytest.fixture
def def_manager(db: HubDatabase) -> RuleDefinitionManager:
    return RuleDefinitionManager(db)


def test_python_rule_inert_metadata_shape(
    client: TestClient, def_manager: RuleDefinitionManager
) -> None:
    """Description belongs to the update envelope, not the authored rule body."""
    name = "synthetic-rule2-inert-metadata"
    description = "{{ 'x' | regex_search( }}"
    definition = {
        "event": "task_close",
        "group": "synthetic-group",
        "when": "False",
        "effects": [{"type": "block", "reason": "synthetic"}],
    }
    nested = client.post(
        "/api/rules",
        json={"name": name, "definition": {**definition, "description": description}},
    )
    assert nested.status_code == 400, nested.json()
    assert def_manager.get_by_name(name) is None
    created = client.post("/api/rules", json={"name": name, "definition": definition})
    assert created.status_code == 201, created.json()
    before = def_manager.get_by_name(name)
    assert before is not None
    updated = client.put(f"/api/rules/{name}", json={"description": description})
    assert updated.status_code == 200, updated.json()
    assert updated.json()["rule"]["description"] == description
    after = def_manager.get_by_name(name)
    assert after is not None
    assert after.definition_json == before.definition_json
    assert after.description == description


@pytest.fixture
def client(db: HubDatabase) -> TestClient:
    server = create_http_server(database=db)
    config = DaemonConfig()
    server.services.config_runtime = StubConfigRuntime(
        ConfigSnapshot(
            revision=1,
            desired=config,
            active=config,
            row_revisions={},
            pending_restart_keys=frozenset(),
            failed_live_keys={},
            desired_values={},
            active_values={
                "rules.enforcement_enabled": True,
                "rules.aggregate_blocks": True,
            },
        )
    )
    return TestClient(server.app)


def _seed_rule(
    def_manager: RuleDefinitionManager,
    name: str = "test-rule",
    event: str = "before_tool",
    group: str = "test-group",
    enabled: bool = True,
    source: Literal["installed", "custom", "project"] = "installed",
    tags: list[str] | None = None,
) -> str:
    """Seed a rule in the database and return its ID."""
    body = {
        "event": event,
        "group": group,
        "effects": [{"type": "block", "reason": "test"}],
    }
    row = def_manager.create(
        name=name,
        definition_json=body,
        enabled=enabled,
        source=source,
        tags=tags,
    )
    return row.id


def _seed_invalid_rule(def_manager: RuleDefinitionManager) -> None:
    rule_id = _seed_rule(
        def_manager,
        name="invalid-rule",
        tags=["invalid-tag"],
    )
    # Model a corrupt persisted row without bypassing validation for normal writers.
    with def_manager.db.transaction() as conn:
        conn.execute(
            "UPDATE rule_definitions SET definition_json = %s WHERE id = %s",
            ('{"not": "a-rule"}', rule_id),
        )


# ═══════════════════════════════════════════════════════════════════════
# GET /api/rules
# ═══════════════════════════════════════════════════════════════════════


class TestListRules:
    """GET /api/rules returns only rules with optional filters."""

    def test_startup_returns_retryable_503(self, db: HubDatabase) -> None:
        server = create_http_server(database=db)
        runtime = MagicMock(spec=ConfigRuntime)
        type(runtime).snapshot = PropertyMock(side_effect=RuntimeError("runtime starting"))
        server.services.config_runtime = runtime

        response = TestClient(server.app).get("/api/rules")

        assert response.status_code == 503
        assert response.json()["detail"]["code"] == "runtime_unavailable"
        assert response.json()["detail"]["retryable"] is True

    def test_list_all_rules(self, client: TestClient, def_manager: RuleDefinitionManager) -> None:
        _seed_rule(def_manager, name="rule-a")
        _seed_rule(def_manager, name="rule-b")

        resp = client.get("/api/rules")
        assert resp.status_code == 200
        data = resp.json()
        assert data["status"] == "success"
        assert data["count"] == 2
        names = [r["name"] for r in data["rules"]]
        assert "rule-a" in names
        assert "rule-b" in names

    def test_excludes_workflows(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="my-rule")
        PipelineDefinitionManager(def_manager.db).create(
            name="my-workflow",
            definition_json=json.dumps({"name": "my-workflow"}),
        )

        resp = client.get("/api/rules")
        data = resp.json()
        names = [r["name"] for r in data["rules"]]
        assert "my-rule" in names
        assert "my-workflow" not in names

    def test_filter_by_event(self, client: TestClient, def_manager: RuleDefinitionManager) -> None:
        _seed_rule(def_manager, name="before-rule", event="before_tool")
        _seed_rule(def_manager, name="stop-rule", event="stop")

        resp = client.get("/api/rules", params={"event": "before_tool"})
        data = resp.json()
        names = [r["name"] for r in data["rules"]]
        assert "before-rule" in names
        assert "stop-rule" not in names

    def test_filter_by_group(self, client: TestClient, def_manager: RuleDefinitionManager) -> None:
        _seed_rule(def_manager, name="alpha-rule", group="alpha")
        _seed_rule(def_manager, name="beta-rule", group="beta")

        resp = client.get("/api/rules", params={"group": "alpha"})
        data = resp.json()
        names = [r["name"] for r in data["rules"]]
        assert "alpha-rule" in names
        assert "beta-rule" not in names

    def test_filter_by_enabled(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="on-rule", enabled=True)
        _seed_rule(def_manager, name="off-rule", enabled=False)

        resp = client.get("/api/rules", params={"enabled": "true"})
        data = resp.json()
        names = [r["name"] for r in data["rules"]]
        assert "on-rule" in names
        assert "off-rule" not in names

    def test_empty_list(self, client: TestClient) -> None:
        resp = client.get("/api/rules")
        data = resp.json()
        assert data["status"] == "success"
        assert data["count"] == 0
        assert data["rules"] == []
        assert data["aggregate_blocks"] is True

    def test_skips_unparseable_rules(
        self,
        client: TestClient,
        def_manager: RuleDefinitionManager,
        caplog: pytest.LogCaptureFixture,
    ) -> None:
        _seed_rule(def_manager, name="valid-rule")
        _seed_invalid_rule(def_manager)

        with caplog.at_level(logging.WARNING):
            resp = client.get("/api/rules")

        assert resp.status_code == 200
        assert [rule["name"] for rule in resp.json()["rules"]] == ["valid-rule"]
        assert "invalid-rule" in caplog.text


class TestRulesCollectionSettings:
    """Collection settings are written through the generic config API."""

    def test_specialized_update_is_removed(self, client: TestClient) -> None:
        resp = client.put("/api/rules", json={"aggregate_blocks": False})

        assert resp.status_code == 405


# ═══════════════════════════════════════════════════════════════════════
# POST /api/rules
# ═══════════════════════════════════════════════════════════════════════


class TestCreateRule:
    """POST /api/rules creates a validated rule."""

    def test_creates_rule(self, client: TestClient) -> None:
        body = {
            "name": "new-rule",
            "definition": {
                "event": "before_tool",
                "group": "test",
                "effects": [{"type": "block", "reason": "testing"}],
            },
        }
        resp = client.post("/api/rules", json=body)
        assert resp.status_code == 201
        data = resp.json()
        assert data["status"] == "success"
        assert data["rule"]["name"] == "new-rule"

    def test_rejects_invalid_definition(self, client: TestClient) -> None:
        body = {
            "name": "bad-rule",
            "definition": {"not_valid": True},
        }
        resp = client.post("/api/rules", json=body)
        assert resp.status_code == 400

    def test_rejects_duplicate_name(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="existing-rule")

        body = {
            "name": "existing-rule",
            "definition": {
                "event": "stop",
                "effects": [{"type": "block", "reason": "dup"}],
            },
        }
        resp = client.post("/api/rules", json=body)
        assert resp.status_code == 409

    def test_create_one_shot_persists_on_receipt(self, client: TestClient) -> None:
        resp = client.post(
            "/api/rules",
            json={
                "name": "http-once",
                "definition": {
                    "event": "turn_start",
                    "when": "not variables.get('shown')",
                    "effects": [
                        {"type": "inject_context", "template": "hello"},
                        {"type": "set_variable", "variable": "shown", "value": True},
                    ],
                },
            },
        )
        assert resp.status_code == 201
        effects = resp.json()["rule"]["effects"]
        assert [effect.get("delivery", "eager") for effect in effects] == [
            "on_receipt",
            "on_receipt",
        ]

    def test_create_ambiguous_one_shot_is_rejected(self, client: TestClient) -> None:
        resp = client.post(
            "/api/rules",
            json={
                "name": "http-maybe",
                "definition": {
                    "event": "turn_start",
                    "when": "not variables.get('guard')",
                    "effects": [
                        {"type": "inject_context", "template": "hello"},
                        {
                            "type": "set_variable",
                            "variable": "guard",
                            "value": True,
                            "when": "variables.get('other')",
                        },
                    ],
                },
            },
        )
        assert resp.status_code == 400
        assert "http-maybe" in resp.json()["detail"]


# ═══════════════════════════════════════════════════════════════════════
# GET /api/rules/{name}
# ═══════════════════════════════════════════════════════════════════════


class TestGetRule:
    """GET /api/rules/{name} returns full rule detail."""

    def test_returns_rule(self, client: TestClient, def_manager: RuleDefinitionManager) -> None:
        _seed_rule(def_manager, name="my-rule", event="stop", group="test")

        resp = client.get("/api/rules/my-rule")
        assert resp.status_code == 200
        data = resp.json()
        assert data["status"] == "success"
        assert data["rule"]["name"] == "my-rule"
        assert data["rule"]["event"] == "stop"
        assert data["rule"]["group"] == "test"

    def test_not_found(self, client: TestClient) -> None:
        resp = client.get("/api/rules/nonexistent")
        assert resp.status_code == 404

    def test_includes_enabled_status(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="disabled-rule", enabled=False)

        resp = client.get("/api/rules/disabled-rule")
        data = resp.json()
        assert data["rule"]["enabled"] is False


# ═══════════════════════════════════════════════════════════════════════
# PUT /api/rules/{name}
# ═══════════════════════════════════════════════════════════════════════


class TestUpdateRule:
    """PUT /api/rules/{name} updates rule fields."""

    def test_update_one_shot_persists_on_receipt(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="http-editable")
        resp = client.put(
            "/api/rules/http-editable",
            json={
                "definition": {
                    "event": "turn_start",
                    "when": "not variables.get('shown')",
                    "effects": [
                        {"type": "inject_context", "template": "hello"},
                        {"type": "set_variable", "variable": "shown", "value": True},
                    ],
                }
            },
        )
        assert resp.status_code == 200
        effects = resp.json()["rule"]["effects"]
        assert [effect.get("delivery", "eager") for effect in effects] == [
            "on_receipt",
            "on_receipt",
        ]

    def test_update_priority(self, client: TestClient, def_manager: RuleDefinitionManager) -> None:
        _seed_rule(def_manager, name="my-rule")

        resp = client.put("/api/rules/my-rule", json={"priority": 5})
        assert resp.status_code == 200
        data = resp.json()
        assert data["status"] == "success"
        assert data["rule"]["priority"] == 5

    def test_update_description(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="my-rule")

        resp = client.put("/api/rules/my-rule", json={"description": "Updated"})
        data = resp.json()
        assert data["rule"]["description"] == "Updated"

    def test_update_unparseable_definition_is_rejected(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_invalid_rule(def_manager)

        resp = client.put("/api/rules/invalid-rule", json={"priority": 9})

        assert resp.status_code == 400
        assert "Field required" in resp.json()["detail"]
        current = def_manager.get_by_name("invalid-rule")
        assert current is not None
        assert current.priority != 9

    def test_renames_rule(self, client: TestClient, def_manager: RuleDefinitionManager) -> None:
        rule_id = _seed_rule(def_manager, name="my-rule")

        resp = client.put("/api/rules/my-rule", json={"name": "renamed-rule"})

        assert resp.status_code == 200
        data = resp.json()
        assert data["rule"]["name"] == "renamed-rule"
        assert def_manager.get(rule_id).name == "renamed-rule"
        assert client.get("/api/rules/my-rule").status_code == 404
        assert client.get("/api/rules/renamed-rule").status_code == 200

    def test_rename_collision_check_is_rule_scoped(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="my-rule")
        PipelineDefinitionManager(def_manager.db).create(
            name="workflow-name",
            definition_json=json.dumps({"steps": []}),
            source="installed",
        )

        resp = client.put("/api/rules/my-rule", json={"name": "workflow-name"})

        assert resp.status_code == 200
        assert resp.json()["rule"]["name"] == "workflow-name"

    def test_rejects_rule_name_collision(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="my-rule")
        _seed_rule(def_manager, name="existing-rule")

        resp = client.put("/api/rules/my-rule", json={"name": "existing-rule"})

        assert resp.status_code == 409

    def test_rejects_bundled_rule_rename(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        rule_id = _seed_rule(def_manager, name="bundled-rule", tags=["gobby"])

        resp = client.put("/api/rules/bundled-rule", json={"name": "custom-name"})

        assert resp.status_code == 400
        assert resp.json()["detail"] == "Bundled template rules cannot be renamed"
        assert def_manager.get(rule_id).name == "bundled-rule"

    def test_renames_and_updates_definition(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        rule_id = _seed_rule(def_manager, name="my-rule")

        resp = client.put(
            "/api/rules/my-rule",
            json={
                "name": "renamed-rule",
                "definition": {
                    "name": "body-name-is-row-metadata-only",
                    "event": "stop",
                    "group": "updated-group",
                    "effects": [{"type": "block", "reason": "updated"}],
                    "description": "From YAML",
                    "enabled": False,
                    "priority": 7,
                    "tags": ["yaml"],
                },
            },
        )

        assert resp.status_code == 200
        data = resp.json()
        assert data["rule"]["name"] == "renamed-rule"
        assert data["rule"]["event"] == "stop"
        assert data["rule"]["group"] == "updated-group"
        assert data["rule"]["enabled"] is False
        assert data["rule"]["priority"] == 7
        assert data["rule"]["description"] == "From YAML"

        stored_body = def_manager.get(rule_id).definition_json
        assert "name" not in stored_body
        assert stored_body["event"] == "stop"
        assert stored_body["group"] == "updated-group"

    def test_explicit_metadata_overrides_definition_metadata(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="my-rule")

        resp = client.put(
            "/api/rules/my-rule",
            json={
                "description": "Explicit",
                "priority": 9,
                "definition": {
                    "event": "stop",
                    "effects": [{"type": "block", "reason": "updated"}],
                    "description": "Embedded",
                    "priority": 7,
                },
            },
        )

        assert resp.status_code == 200
        assert resp.json()["rule"]["description"] == "Explicit"
        assert resp.json()["rule"]["priority"] == 9

    def test_not_found(self, client: TestClient) -> None:
        resp = client.put("/api/rules/nonexistent", json={"priority": 5})
        assert resp.status_code == 404

    def test_no_fields(self, client: TestClient, def_manager: RuleDefinitionManager) -> None:
        _seed_rule(def_manager, name="my-rule")

        resp = client.put("/api/rules/my-rule", json={})
        assert resp.status_code == 400

    def test_update_failure_logs_rule_context(
        self,
        client: TestClient,
        def_manager: RuleDefinitionManager,
        monkeypatch: pytest.MonkeyPatch,
        caplog: pytest.LogCaptureFixture,
    ) -> None:
        row_id = _seed_rule(def_manager, name="my-rule")

        def fail_update(
            _self: RuleDefinitionManager,
            _definition_id: str,
            **_fields: object,
        ) -> object:
            raise RuntimeError("write failed")

        monkeypatch.setattr(RuleDefinitionManager, "update", fail_update)

        with caplog.at_level(logging.ERROR, logger="gobby.servers.routes.rules"):
            resp = client.put("/api/rules/my-rule", json={"priority": 5})

        assert resp.status_code == 500
        assert row_id in caplog.text
        assert "my-rule" in caplog.text
        assert "write failed" in caplog.text


# ═══════════════════════════════════════════════════════════════════════
# DELETE /api/rules/{name}
# ═══════════════════════════════════════════════════════════════════════


class TestDeleteRule:
    """DELETE /api/rules/{name} soft-deletes (bundled protected)."""

    def test_deletes_custom_rule(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="custom-rule", tags=["user"])

        resp = client.delete("/api/rules/custom-rule")
        assert resp.status_code == 200
        data = resp.json()
        assert data["status"] == "success"

    def test_protects_bundled_rule(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="bundled-rule", tags=["gobby", "default"])

        resp = client.delete("/api/rules/bundled-rule")
        assert resp.status_code == 403

    def test_force_deletes_bundled(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        _seed_rule(def_manager, name="bundled-rule", tags=["gobby", "default"])

        resp = client.delete("/api/rules/bundled-rule", params={"force": "true"})
        assert resp.status_code == 200

    def test_not_found(self, client: TestClient) -> None:
        resp = client.delete("/api/rules/nonexistent")
        assert resp.status_code == 404


# ═══════════════════════════════════════════════════════════════════════
# PUT /api/rules/{name}/toggle
# ═══════════════════════════════════════════════════════════════════════


class TestToggleRule:
    """PUT /api/rules/{name}/toggle toggles enabled state."""

    def test_disable_rule(self, client: TestClient, def_manager: RuleDefinitionManager) -> None:
        _seed_rule(def_manager, name="my-rule", enabled=True)

        resp = client.put("/api/rules/my-rule/toggle", json={"enabled": False})
        assert resp.status_code == 200
        data = resp.json()
        assert data["status"] == "success"
        assert data["rule"]["enabled"] is False

    def test_enable_rule(self, client: TestClient, def_manager: RuleDefinitionManager) -> None:
        _seed_rule(def_manager, name="my-rule", enabled=False)

        resp = client.put("/api/rules/my-rule/toggle", json={"enabled": True})
        data = resp.json()
        assert data["rule"]["enabled"] is True

    def test_not_found(self, client: TestClient) -> None:
        resp = client.put("/api/rules/nonexistent/toggle", json={"enabled": True})
        assert resp.status_code == 404


class TestProjectScopedNameLookup:
    """Name-addressed endpoints reach a project's rule when given its project_id."""

    def test_project_rule_reachable_and_preferred(
        self, client: TestClient, def_manager: RuleDefinitionManager
    ) -> None:
        from uuid import uuid4

        from gobby.storage.projects import LocalProjectManager

        project_id = LocalProjectManager(def_manager.db).create(f"rules-{uuid4()}").id
        global_id = _seed_rule(def_manager, name="shared", source="custom")
        body = {"event": "turn_start", "effects": [{"type": "observe", "message": "x"}]}
        project_row = def_manager.create(
            name="shared", definition_json=body, source="custom", project_id=project_id
        )
        scope = {"project_id": project_id}

        assert client.get("/api/rules/shared").json()["rule"]["id"] == global_id
        assert client.get("/api/rules/shared", params=scope).json()["rule"]["id"] == (
            project_row.id
        )

        toggled = client.put("/api/rules/shared/toggle", params=scope, json={"enabled": False})
        assert toggled.status_code == 200
        assert def_manager.get(project_row.id).enabled is False
        assert def_manager.get(global_id).enabled is True

        updated = client.put("/api/rules/shared", params=scope, json={"priority": 7})
        assert updated.status_code == 200
        assert def_manager.get(project_row.id).priority == 7

        deleted = client.delete("/api/rules/shared", params=scope)
        assert deleted.json()["deleted"]["id"] == project_row.id
        remaining = def_manager.get_by_name("shared", project_id=project_id)
        assert remaining is not None
        assert remaining.id == global_id


class TestBulkToggleRules:
    """PUT /api/rules/bulk-toggle updates matching rules best-effort."""

    def test_continues_after_single_rule_update_failure(
        self,
        client: TestClient,
        def_manager: RuleDefinitionManager,
        monkeypatch: pytest.MonkeyPatch,
    ) -> None:
        failing_rule_id = _seed_rule(def_manager, name="installed-a", source="installed")
        successful_rule_id = _seed_rule(def_manager, name="installed-b", source="installed")
        project_rule_id = _seed_rule(def_manager, name="project-a", source="project")
        original_update = RuleDefinitionManager.update

        def flaky_update(
            manager: RuleDefinitionManager,
            definition_id: str,
            **fields: Any,
        ) -> Any:
            if definition_id == failing_rule_id:
                raise RuntimeError("row update failed")
            return original_update(manager, definition_id, **fields)

        monkeypatch.setattr(RuleDefinitionManager, "update", flaky_update)

        response = client.put(
            "/api/rules/bulk-toggle",
            json={"source": "installed", "enabled": False},
        )

        assert response.status_code == 200
        assert response.json() == {
            "status": "success",
            "count": 1,
            "failures": [
                {
                    "rule_id": failing_rule_id,
                    "rule_name": "installed-a",
                    "source": "installed",
                    "error": "row update failed",
                }
            ],
            "partial": True,
        }
        assert def_manager.get(failing_rule_id).enabled is True
        assert def_manager.get(successful_rule_id).enabled is False
        assert def_manager.get(project_rule_id).enabled is True


# ═══════════════════════════════════════════════════════════════════════
# GET /api/rules/groups
# ═══════════════════════════════════════════════════════════════════════


class TestListGroups:
    """GET /api/rules/groups returns distinct rule groups."""

    def test_returns_groups(self, client: TestClient, def_manager: RuleDefinitionManager) -> None:
        _seed_rule(def_manager, name="rule-a", group="alpha")
        _seed_rule(def_manager, name="rule-b", group="beta")
        _seed_rule(def_manager, name="rule-c", group="alpha")

        resp = client.get("/api/rules/groups")
        assert resp.status_code == 200
        data = resp.json()
        assert data["status"] == "success"
        assert set(data["groups"]) == {"alpha", "beta"}

    def test_empty_groups(self, client: TestClient) -> None:
        resp = client.get("/api/rules/groups")
        data = resp.json()
        assert data["groups"] == []

    @pytest.mark.parametrize("endpoint", ["groups", "tags"])
    def test_skips_unparseable_rules(
        self,
        endpoint: str,
        client: TestClient,
        def_manager: RuleDefinitionManager,
        caplog: pytest.LogCaptureFixture,
    ) -> None:
        _seed_rule(def_manager, name="valid-rule", group="valid-group", tags=["valid-tag"])
        _seed_invalid_rule(def_manager)

        with caplog.at_level(logging.WARNING):
            resp = client.get(f"/api/rules/{endpoint}")

        assert resp.status_code == 200
        assert "invalid-rule" in caplog.text
        assert "invalid-tag" not in resp.json()[endpoint]
