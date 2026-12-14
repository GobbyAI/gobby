"""Record the values Python inserts for a synthetic agent step instance."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any
from unittest.mock import Mock

from gobby.storage.hub.protocol import Cursor, HubDatabase, Transaction
from gobby.workflows.agent_models import AgentDefinitionBody
from gobby.workflows.step_instances import AgentStepInstanceManager, build_step_instance

INSERT_COLUMNS = (
    "id",
    "session_id",
    "agent_step_workflow_id",
    "agent_name",
    "enabled",
    "current_step",
    "step_entered_at",
    "step_action_count",
    "total_action_count",
    "variables",
    "context_injected",
    "snapshot_json",
)
RETURNING_TIMESTAMP = "2026-01-01T00:00:00+00:00"


def record() -> dict[str, Any]:
    body = {
        "name": "fixture-step-agent",
        "prompts": {"agent": "Fixture prompt"},
        "workflows": {"rule_selectors": {}},
        "step_workflow": {
            "variables": {"fixture_ready": False, "fixture_options": {"limit": 3}},
            "exit_condition": "vars.fixture_complete",
            "steps": [
                {
                    "name": "fixture-collect",
                    "description": "Collect the fixture input.",
                    "allowed_tools": ["Read"],
                    "transitions": [{"to": "fixture-finish", "when": "vars.fixture_ready"}],
                },
                {
                    "name": "fixture-finish",
                    "status_message": "Finishing the fixture.",
                    "mcp_error_policy": "stay",
                },
            ],
        },
    }
    instance = build_step_instance(
        AgentDefinitionBody.model_validate(body),
        session_id="00000000-0000-4000-8000-000000000061",
        step_workflow_id="00000000-0000-4000-8000-000000000062",
    )
    inserted: dict[str, Any] = {}
    cursor = Mock(spec=Cursor)

    def execute(_sql: str, params: tuple[Any, ...]) -> Cursor:
        inserted.update(zip(INSERT_COLUMNS, params, strict=True))
        cursor.fetchone.return_value = {
            **inserted,
            "created_at": RETURNING_TIMESTAMP,
            "updated_at": RETURNING_TIMESTAMP,
        }
        return cursor

    txn = Mock(spec=Transaction)
    txn.execute.side_effect = execute
    AgentStepInstanceManager(Mock(spec=HubDatabase))._insert(txn, instance)
    inserted.pop("id")
    inserted["variables"] = json.loads(inserted["variables"])
    inserted["snapshot_json"] = json.loads(inserted["snapshot_json"])
    return {"body": body, "row": inserted}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    args.output.write_text(json.dumps(record(), indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
