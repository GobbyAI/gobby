"""Replay the RULE-2 Python oracle using the disposable v3 daemon and provider edge."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import pilot_replay, recorder_v3
from tests.contracts.recorder_v3 import V3_DIR

RULE2_DIR = Path(__file__).with_name("rule2")


def load_rows(group: str) -> list[dict[str, Any]]:
    """Load one checkpoint's ledger witnesses in capture order."""
    return [
        json.loads(line)
        for line in (RULE2_DIR / f"{group}.jsonl").read_text(encoding="utf-8").splitlines()
    ]


def test_rules_index_references_recorded_ledger_rows() -> None:
    rows = load_rows("rules")
    assert len({row["row"] for row in rows}) == 15
    assert len({row["case"] for row in rows}) == len(rows)
    for row in rows:
        case = recorder_v3.read_template(V3_DIR / f"{row.get('derived_from', row['case'])}.json")
        assert case["ledger_key"] == row["row"], row["case"]
        assert "response" in case, row["case"]


@pytest.mark.integration
@pytest.mark.parametrize("group", ["rules", "variables"])
def test_python_definition_recording(tmp_path: Path, group: str) -> None:
    rows = [row for row in load_rows(group) if "derived_from" not in row]
    assert len({row["row"] for row in rows}) == {"rules": 15, "variables": 12}[group]
    groups = pilot_replay.ReplayGroups(["catalog_tpl"], scratch=tmp_path)
    try:
        for row in rows:
            case = recorder_v3.read_template(V3_DIR / f"{row['case']}.json")
            assert case["name"] == row["case"]
            daemon = groups.daemon_for(case)
            pilot_replay.replay_case(case, daemon=daemon)
    finally:
        groups.close()


@pytest.mark.integration
def test_python_accepts_the_verbose_rule_pattern(tmp_path: Path) -> None:
    [row] = [row for row in load_rows("rules") if row["case"] == "synthetic_rule2_verbose"]
    template = recorder_v3.read_template(V3_DIR / "templates" / f"{row['derived_from']}.json")
    template["name"] = row["case"]
    body = template["request"]["body"]
    body["name"] = "synthetic-rule2-verbose"
    body["definition"]["effects"][0]["reason"] = row["source"]
    with pilot_replay.provider_edge(tmp_path) as edge:
        observed = recorder_v3.record_in_own_run(template, scratch=tmp_path, edge=edge)
    assert observed["response"]["status"] == row["python_status"]
    recorded = observed["response"]["body"]["rule"]
    assert recorded["name"] == body["name"]
    assert recorded["effects"][0]["reason"] == row["source"]


@pytest.mark.integration
def test_python_rule_create_effects(tmp_path: Path) -> None:
    """The HTTP row commits before its notification and broadcasts the stored identity."""
    from tests.contracts.recorder_daemon_v3 import own_run_daemon
    from tests.contracts.recorder_v3_captures import pg_notify_capture, ws_publish_capture

    name = "synthetic-rule2-effects"
    definition = {
        "event": "task_close",
        "when": "False",
        "effects": [{"type": "block", "reason": "synthetic"}],
    }
    channel = "gobby_definition_revisions"
    with pilot_replay.provider_edge(tmp_path) as edge, own_run_daemon(edge=edge) as (run, daemon):
        headers = daemon.operator_headers()
        with (
            httpx.Client(base_url=daemon.http_url, headers=headers, trust_env=False) as client,
            run.connect() as database,
            pg_notify_capture(run, [channel]) as notices,
            ws_publish_capture(
                f"ws://127.0.0.1:{daemon.ws_port}/", ["workflow_event"], headers=headers
            ) as events,
        ):
            response = client.post("/api/rules", json={"name": name, "definition": definition})
            assert response.status_code == 201, response.json()
            identifier = response.json()["rule"]["id"]
            row = database.execute(
                "SELECT id::text, definition_json FROM rule_definitions WHERE name = %s",
                (name,),
            ).fetchone()
            assert row is not None
            assert row[0] == identifier
            assert row[1]["event"] == definition["event"]
            revision_row = database.execute(
                "SELECT revision FROM definition_revisions WHERE domain = 'rules'"
            ).fetchone()
            assert revision_row is not None
            assert notices.drain() == [
                {"channel": channel, "payload": f"rules:{revision_row[0]}"},
            ]
            assert [(event["event"], event["definition_id"]) for event in events.drain()] == [
                ("rule_created", identifier),
            ]


@pytest.mark.integration
def test_python_rule_admission_order_and_disable_exemption(tmp_path: Path) -> None:
    from psycopg.types.json import Jsonb

    from tests.contracts.recorder_daemon_v3 import own_run_daemon

    name = "synthetic-rule2-invalid-stored"
    definition = {
        "event": "task_close",
        "when": "assistant_response_matches_any(['('], regex=True)",
        "effects": [{"type": "block", "reason": "synthetic"}],
    }
    over_cap = "a" * 2049
    malformed = {
        **definition,
        "effects": [{"type": "block", "reason": "{{ 'a' | regex_search('" + over_cap + "') }}"}],
    }
    with pilot_replay.provider_edge(tmp_path) as edge, own_run_daemon(edge=edge) as (run, daemon):
        with run.connect() as database:
            database.execute(
                "INSERT INTO rule_definitions (id, name, definition_json) "
                "VALUES (gen_random_uuid(), %s, %s)",
                (name, Jsonb(definition)),
            )
        with httpx.Client(
            base_url=daemon.http_url, headers=daemon.operator_headers(), trust_env=False
        ) as client:
            detail = f"/api/rules/{name}"
            create = client.post(
                "/api/rules", json={"name": "synthetic-rule2-rejected", "definition": malformed}
            )
            assert create.status_code == 400, create.json()
            assert "when" in create.json()["detail"]
            assert "2048" not in create.json()["detail"]
            update = client.put(detail, json={"definition": malformed})
            assert update.status_code == 400, update.json()
            assert "2048" in update.json()["detail"]
            disable = client.put(detail, json={"enabled": False})
            assert disable.status_code == 200, disable.json()
            enable = client.put(f"{detail}/toggle", json={"enabled": True})
            assert enable.status_code == 400, enable.json()
            assert "when" in enable.json()["detail"]
        with run.connect() as database:
            row = database.execute(
                "SELECT definition_json, enabled, enabled_pinned FROM rule_definitions "
                "WHERE name = %s",
                (name,),
            ).fetchone()
            assert row == (definition, False, True)


@pytest.mark.integration
def test_python_rule_mcp_template_round_trip(tmp_path: Path) -> None:
    import yaml

    from tests.contracts.recorder_daemon_v3 import own_run_daemon

    name = "synthetic-rule2-export"
    definition = {
        "event": "task_close",
        "when": "False",
        "effects": [{"type": "block", "reason": "synthetic"}],
    }
    with pilot_replay.provider_edge(tmp_path) as edge, own_run_daemon(edge=edge) as (run, daemon):
        path = daemon.home / "workflows" / "rules" / f"{name}.yaml"
        with httpx.Client(
            base_url=daemon.http_url, headers=daemon.operator_headers(), trust_env=False
        ) as client:
            route = "/api/mcp/gobby-workflows/tools"
            created = client.post(
                f"{route}/create_rule",
                json={"name": name, "definition": definition, "make_template": True},
            )
            assert created.status_code == 200, created.json()
            assert created.json()["success"] is True
            rule = created.json()["result"]["rule"]
            assert rule["name"] == name
            exported = yaml.safe_load(path.read_text(encoding="utf-8"))["rules"][name]
            assert exported["event"] == "task_close"
            assert exported["effects"] == definition["effects"]
            with run.connect() as database:
                row = database.execute(
                    "SELECT id::text, source, definition_json -> 'effects' "
                    "FROM rule_definitions WHERE name = %s AND deleted_at IS NULL",
                    (name,),
                ).fetchone()
                assert row == (rule["id"], "custom", definition["effects"])

            effects = [{"type": "block", "reason": "synthetic updated"}]
            updated = client.post(
                f"{route}/update_rule",
                json={
                    "name": name,
                    "definition": {**definition, "effects": effects},
                    "make_template": True,
                },
            )
            assert updated.status_code == 200, updated.json()
            assert updated.json()["success"] is True
            updated_rule = updated.json()["result"]["rule"]
            assert updated_rule["id"] == rule["id"]
            assert updated_rule["effects"] == effects
            exported = yaml.safe_load(path.read_text(encoding="utf-8"))["rules"][name]
            assert exported["effects"] == effects
            with run.connect() as database:
                row = database.execute(
                    "SELECT id::text, definition_json -> 'effects' "
                    "FROM rule_definitions WHERE name = %s AND deleted_at IS NULL",
                    (name,),
                ).fetchone()
                assert row == (rule["id"], effects)

            removed = client.post(f"{route}/delete_rule", json={"name": name})
            assert removed.status_code == 200, removed.json()
            assert removed.json()["success"] is True
            assert removed.json()["result"] == {"deleted": {"id": rule["id"], "name": name}}
            assert not path.exists()
            with run.connect() as database:
                row = database.execute(
                    "SELECT id::text, deleted_at IS NOT NULL "
                    "FROM rule_definitions WHERE name = %s",
                    (name,),
                ).fetchone()
                assert row == (rule["id"], True)


@pytest.mark.integration
def test_python_confined_rule_reads(tmp_path: Path) -> None:
    """Capture the existing distinction between list scope, aggregates, and detail."""
    from psycopg.types.json import Jsonb

    from tests.contracts.recorder_daemon_v3 import own_run_daemon
    from tests.contracts.recorder_v3_case import prepare_case
    from tests.contracts.recorder_v3_credentials import credential_headers
    from tests.contracts.recorder_v3_redact import SecretRegistry

    name = "synthetic-rule2-browser"
    foreign = "2a400000-0000-4000-8000-000000000102"
    credential = "browser:caller"
    request = {"method": "GET", "path": "/api/rules", "query": {}, "headers": {}}
    case = {
        "name": name,
        "kind": "http",
        "credential": credential,
        "request": request,
        "seed": [
            {"project": {}},
            {"principal": {"kind": "session", "label": "caller", "agent": "synthetic-browser"}},
        ],
    }
    with pilot_replay.provider_edge(tmp_path) as edge, own_run_daemon(edge=edge) as (run, daemon):
        with httpx.Client(base_url=daemon.http_url, trust_env=False) as client:
            prepared = prepare_case(
                run,
                daemon,
                case,
                client=client,
                registry=SecretRegistry(),
                operator=daemon.operator_headers(),
            )
            assert prepared.context is not None
            claim = prepared.context.project_id
            headers = credential_headers(credential, context=prepared.context)
            with run.connect() as database:
                database.execute(
                    "INSERT INTO projects (id, name) VALUES (%s, %s)", (foreign, "foreign-project")
                )
                for rule, project, group in [
                    (name, None, "visible-global"),
                    (name, claim, "visible-project"),
                    ("synthetic-foreign-sentinel", foreign, "foreign-sentinel"),
                ]:
                    body = {
                        "event": "task_close",
                        "group": group,
                        "when": "False",
                        "effects": [{"type": "block", "reason": "synthetic"}],
                    }
                    database.execute(
                        "INSERT INTO rule_definitions (id, name, project_id, tags, definition_json) "
                        "VALUES (gen_random_uuid(), %s, %s, %s, %s)",
                        (rule, project, Jsonb([group]), Jsonb(body)),
                    )
            for params in ({}, {"project_id": claim}):
                response = client.get("/api/rules", headers=headers, params=params)
                assert response.status_code == 200, response.json()
                groups = {row["group"] for row in response.json()["rules"]}
                assert {"visible-global", "visible-project"} <= groups
                assert ("foreign-sentinel" in groups) is (not params)
                for field in ("groups", "tags"):
                    response = client.get(f"/api/rules/{field}", headers=headers, params=params)
                    assert response.status_code == 200, response.json()
                    assert {"visible-global", "visible-project", "foreign-sentinel"} <= set(
                        response.json()[field]
                    )
            for params, group in (
                ({}, "visible-global"),
                ({"project_id": claim}, "visible-project"),
            ):
                response = client.get(f"/api/rules/{name}", headers=headers, params=params)
                assert response.status_code == 200, response.json()
                assert response.json()["rule"]["group"] == group
            mismatch = client.get(
                f"/api/rules/{name}", headers=headers, params={"project_id": foreign}
            )
            assert mismatch.status_code == 403, mismatch.json()
            assert mismatch.json() == {"error": "Browser project mismatch"}


@pytest.mark.integration
def test_python_variable_export_roots_and_update_presence(tmp_path: Path) -> None:
    from contextlib import closing

    import yaml

    from gobby.mcp_proxy.tools.workflows._variables import update_variable
    from gobby.storage.definitions.variables import SessionVariableDefaultManager
    from gobby.storage.hub.postgres import PostgresHubDatabase
    from tests.contracts.recorder_daemon_v3 import own_run_daemon

    name = "synthetic_rule2_export"
    route = "/api/mcp/gobby-workflows/tools"
    project = tmp_path / "project"
    dev = tmp_path / "dev"
    (dev / "src" / "gobby" / "install" / "shared").mkdir(parents=True)
    (dev / "pyproject.toml").write_text('[project]\nname = "gobby"\n', encoding="utf-8")
    project.mkdir()
    project_yaml = project / ".gobby" / "workflows" / "variables" / f"{name}.yaml"
    with pilot_replay.provider_edge(tmp_path) as edge, own_run_daemon(edge=edge) as (run, daemon):
        global_dir = daemon.home / "workflows" / "variables"
        global_yaml = global_dir / f"{name}.yaml"
        with httpx.Client(
            base_url=daemon.http_url, headers=daemon.operator_headers(), trust_env=False
        ) as client:
            created = client.post(
                f"{route}/create_variable",
                json={"name": name, "value": "3", "project_path": str(project)},
            )
            assert created.status_code == 200, created.json()
            assert created.json()["success"] is True, created.json()
            assert yaml.safe_load(project_yaml.read_text(encoding="utf-8"))["value"] == "3"
            assert not global_yaml.exists()
            updated = client.post(f"{route}/update_variable", json={"name": name})
            assert updated.status_code == 200, updated.json()
            assert updated.json()["result"]["variable"]["value"] == "3"
            null_update = client.post(
                f"{route}/update_variable", json={"name": name, "value": None}
            )
            assert null_update.json()["error_code"] == "INVALID_ARGUMENTS", null_update.json()
            with closing(PostgresHubDatabase(run.url)) as database:
                manager = SessionVariableDefaultManager(database)
                handler_result = update_variable(manager, name, value=None)
                assert handler_result["variable"]["value"] == "3"
            assert not global_yaml.exists()
            updated = client.post(
                f"{route}/update_variable",
                json={"name": name, "value": "9", "make_template": True},
            )
            assert updated.status_code == 200, updated.json()
            assert updated.json()["result"]["variable"]["value"] == "9"
            assert yaml.safe_load(global_yaml.read_text(encoding="utf-8"))["value"] == "9"
            assert yaml.safe_load(project_yaml.read_text(encoding="utf-8"))["value"] == "3"
            removed = client.post(f"{route}/delete_variable", json={"name": name})
            assert removed.json()["success"] is True
            assert not global_yaml.exists()
            assert project_yaml.exists()

            response = client.post(
                f"{route}/create_variable",
                json={"name": f"{name}_dev", "value": "1", "project_path": str(dev)},
            )
            assert response.json()["success"] is True
            assert not (dev / ".gobby" / "workflows" / "variables").exists()

            blocked = f"{name}_failed_file"
            (global_dir / f"{blocked}.yaml").mkdir()
            response = client.post(
                f"{route}/create_variable",
                json={"name": blocked, "value": "4", "make_template": True},
            )
            assert response.json()["success"] is True
            assert (global_dir / f"{blocked}.yaml").is_dir()
            with run.connect() as database:
                row = database.execute(
                    "SELECT default_value FROM session_variable_defaults "
                    "WHERE name = %s AND deleted_at IS NULL",
                    (blocked,),
                ).fetchone()
                assert row == ("4",)

            bundled = f"{name}_bundled"
            with run.connect() as database:
                database.execute(
                    "INSERT INTO session_variable_defaults (id, name, default_value, source, tags) "
                    "VALUES (gen_random_uuid(), %s, '2', 'installed', '[\"gobby\"]')",
                    (bundled,),
                )
            response = client.post(f"{route}/create_variable", json={"name": bundled, "value": "8"})
            assert response.json()["success"] is False
            assert "conflicts with a bundled" in response.json()["error"]
            response = client.post(
                f"{route}/update_variable",
                json={"name": bundled, "description": "Changed.", "make_template": True},
            )
            assert response.json()["success"] is True
            assert not (global_dir / f"{bundled}.yaml").exists()
            protected = client.post(f"{route}/delete_variable", json={"name": bundled})
            assert protected.json()["success"] is False
            forced = client.post(f"{route}/delete_variable", json={"name": bundled, "force": True})
            assert forced.json()["success"] is True


@pytest.mark.integration
def test_python_variable_known_bad_mutations(tmp_path: Path) -> None:
    from tests.contracts.recorder_daemon_v3 import own_run_daemon

    name = "synthetic_rule2_tombstone"
    with pilot_replay.provider_edge(tmp_path) as edge, own_run_daemon(edge=edge) as (run, daemon):
        with run.connect() as database:
            database.execute(
                "INSERT INTO session_variable_defaults (id, name, default_value, deleted_at) "
                "VALUES (gen_random_uuid(), %s, '5', now())",
                (name,),
            )
            database.execute(
                "CREATE FUNCTION reject_rule2_variable_insert() RETURNS trigger LANGUAGE plpgsql "
                "AS $$ BEGIN IF NEW.name = 'synthetic_rule2_tombstone' "
                "AND NEW.default_value = to_jsonb('7'::text) THEN "
                "RAISE EXCEPTION 'fixture insert failure'; "
                "END IF; RETURN NEW; END $$"
            )
            database.execute(
                "CREATE TRIGGER reject_rule2_variable_insert "
                "BEFORE INSERT ON session_variable_defaults "
                "FOR EACH ROW EXECUTE FUNCTION reject_rule2_variable_insert()"
            )
        with httpx.Client(
            base_url=daemon.http_url, headers=daemon.operator_headers(), trust_env=False
        ) as client:
            for reserved in ("_agent_type", "enforce_example"):
                created = client.post("/api/variables", json={"name": reserved, "value": 1})
                assert created.status_code == 200, created.json()
                row_id = created.json()["variable"]["id"]
                updated = client.put(f"/api/variables/{row_id}", json={"value": None})
                assert updated.status_code == 200, updated.json()
                assert updated.json()["variable"]["value"] is None
            response = client.post(
                "/api/mcp/gobby-workflows/tools/create_variable", json={"name": name, "value": "7"}
            )
            assert response.is_error or response.json()["success"] is False
            assert response.json().get("error_code") != "INVALID_ARGUMENTS", response.json()
        with run.connect() as database:
            row = database.execute(
                "SELECT id FROM session_variable_defaults WHERE name = %s", (name,)
            ).fetchone()
            assert row is None


@pytest.mark.integration
def test_python_variable_confined_list_leaks_without_selector(tmp_path: Path) -> None:
    from psycopg.types.json import Jsonb

    from tests.contracts.recorder_daemon_v3 import own_run_daemon
    from tests.contracts.recorder_v3_case import prepare_case
    from tests.contracts.recorder_v3_credentials import credential_headers
    from tests.contracts.recorder_v3_redact import SecretRegistry

    route = "/api/variables"
    credential = "browser:caller"
    foreign = "2a400000-0000-4000-8000-000000000102"
    case = {
        "name": "synthetic_rule2_variable_browser",
        "kind": "http",
        "credential": credential,
        "request": {"method": "GET", "path": route, "query": {}, "headers": {}},
        "seed": [
            {"project": {}},
            {"principal": {"kind": "session", "label": "caller", "agent": "synthetic-browser"}},
        ],
    }
    with pilot_replay.provider_edge(tmp_path) as edge, own_run_daemon(edge=edge) as (run, daemon):
        with httpx.Client(base_url=daemon.http_url, trust_env=False) as client:
            prepared = prepare_case(
                run,
                daemon,
                case,
                client=client,
                registry=SecretRegistry(),
                operator=daemon.operator_headers(),
            )
            assert prepared.context is not None
            claim = prepared.context.project_id
            headers = credential_headers(credential, context=prepared.context)
            with run.connect() as database:
                database.execute(
                    "INSERT INTO projects (id, name) VALUES (%s, %s)", (foreign, "foreign-project")
                )
                for suffix, project, source in (
                    ("global", None, "installed"),
                    ("project", claim, "project"),
                    ("foreign", foreign, "project"),
                ):
                    database.execute(
                        "INSERT INTO session_variable_defaults "
                        "(id, name, project_id, default_value, source) "
                        "VALUES (gen_random_uuid(), %s, %s, %s, %s)",
                        (f"synthetic_rule2_{suffix}", project, Jsonb('{"legacy": 1}'), source),
                    )
            for params, expected in (
                ({}, {"global", "project", "foreign"}),
                ({"project_id": claim}, {"global", "project"}),
            ):
                response = client.get(route, params=params, headers=headers)
                assert response.status_code == 200, response.json()
                rows = response.json()["variables"]
                assert response.json()["count"] == len(rows)
                assert {row["name"] for row in rows} == {
                    f"synthetic_rule2_{suffix}" for suffix in expected
                }
                assert all(row["value"] == {"legacy": 1} for row in rows)
            response = client.get(route, params={"project_id": foreign}, headers=headers)
            assert response.status_code == 403, response.json()
            assert response.json() == {"error": "Browser project mismatch"}
