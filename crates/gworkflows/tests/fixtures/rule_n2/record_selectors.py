"""Record RULE-N2 selector rows from live Python (``src/gobby/workflows/selectors.py``).

Run from the repository root with the repository's interpreter:

    PYTHONPATH=src python crates/gworkflows/tests/fixtures/rule_n2/record_selectors.py

Each row names one shipped selector function and the request its native handler decodes; the
recorder makes the same call through Python and stores the result as ``expect``. Agents are
recorded as their validated ``AgentDefinitionBody`` dump, rule rows as ``RuleDefinitionRow``
data.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from gobby.storage.definitions.rules import RuleDefinitionRow
from gobby.workflows import selectors
from gobby.workflows.agent_models import AgentDefinitionBody

OUTPUT = Path(__file__).with_name("selectors.json")
AGENT_CLASS = "gobby.workflows.agent_models.AgentDefinitionBody"
ROW_CLASS = "gobby.storage.definitions.rules.RuleDefinitionRow"
MATCH_ENTRY = "gobby.workflows.selectors.rule_matches_agent"
EFFECTS = [{"type": "block", "reason": "fixture"}]


def rule(name: str, tags: list[str] | None, **definition: Any) -> dict[str, Any]:
    return {
        "id": f"{name}-id",
        "name": name,
        "enabled": True,
        "enabled_pinned": False,
        "priority": 10,
        "definition_json": {"event": "before_tool", "effects": EFFECTS, **definition},
        "source": "installed",
        "created_at": "2026-01-01T00:00:00+00:00",
        "updated_at": "2026-01-01T00:00:00+00:00",
        "tags": tags,
    }


def agent(rules: list[str], include: list[str], exclude: list[str]) -> dict[str, Any]:
    return {
        "name": "fixture-agent",
        "prompts": {"agent": "fixture prompt"},
        "workflows": {
            "rules": rules,
            "rule_selectors": {"include": include, "exclude": exclude},
        },
    }


RULES = [
    rule("fixture-baseline", ["default"]),
    rule("fixture-mandatory", ["example"], mandatory=True),
    rule("fixture-included", ["example"]),
    rule("fixture-excluded", ["example"]),
    rule("fixture-explicit", None),
    rule("fixture-scoped-out", ["example"], agent_scope=["!fixture-agent"]),
]
AGENTS = {
    "empty": agent([], [], []),
    "configured": agent(
        ["fixture-explicit", "fixture-excluded"],
        ["tag:example"],
        ["name:fixture-excluded", "name:fixture-mandatory"],
    ),
}


def body(data: dict[str, Any]) -> AgentDefinitionBody:
    return AgentDefinitionBody.model_validate(data)


def row(data: dict[str, Any]) -> RuleDefinitionRow:
    return RuleDefinitionRow(**data)


def rows() -> list[dict[str, Any]]:
    recorded: list[dict[str, Any]] = []
    for label, data in AGENTS.items():
        dumped = body(data).model_dump(mode="json")
        recorded.append(
            {
                "id": f"resolve-{label}",
                "handler": "resolve_rules_for_agent",
                "request": {"agent": dumped, "rules": RULES},
                "expect": sorted(
                    selectors.resolve_rules_for_agent(body(data), [row(r) for r in RULES])
                ),
            }
        )
        for data_rule in RULES:
            recorded.append(
                {
                    "id": f"matches-{label}-{data_rule['name']}",
                    "handler": "rule_matches_agent",
                    "request": {
                        "entry": MATCH_ENTRY,
                        "input": {"args": [None, None]},
                        "construct": [
                            {"index": 0, "class": AGENT_CLASS, "data": data},
                            {"index": 1, "class": ROW_CLASS, "data": data_rule},
                        ],
                    },
                    "expect": selectors.rule_matches_agent(body(data), row(data_rule)),
                }
            )
    for data_rule in RULES[:2]:
        recorded.append(
            {
                "id": f"mandatory-{data_rule['name']}",
                "handler": "is_mandatory_rule",
                "request": {"rule": data_rule},
                "expect": selectors.is_mandatory_rule(row(data_rule)),
            }
        )
    for label, agent_type in [
        ("absent", None),
        ("empty", ""),
        ("default", "default"),
        ("named", "fixture-agent"),
    ]:
        recorded.append(
            {
                "id": f"binds-{label}",
                "handler": "binds_named_definition",
                "request": {"agent_type": agent_type},
                "expect": selectors.binds_named_definition(agent_type),
            }
        )
    return recorded


def main() -> int:
    document = {"schema_version": 1, "rows": rows()}
    OUTPUT.write_text(json.dumps(document, indent=2) + "\n")
    for recorded in document["rows"]:
        print(f"{recorded['id']}: {json.dumps(recorded['expect'])}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
