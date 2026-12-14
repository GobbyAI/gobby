"""Record activation inputs and answers from the Python implementation.

Sort _active_rule_names and other set results for stable output across hash
seeds. Keep raw definitions so Rust also checks normalization before hashing.
"""

from __future__ import annotations

import argparse
import json
from collections.abc import Callable
from copy import deepcopy
from pathlib import Path
from traceback import walk_tb
from typing import Any, cast
from unittest.mock import patch

import gobby.mcp_proxy.tools.apply_agent_definition as activation
import gobby.mcp_proxy.tools.apply_persona as persona
from gobby.storage.definitions.rules import RuleDefinitionRow
from gobby.storage.definitions.variables import SessionVariableDefaultRow
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.skills._models import Skill
from gobby.workflows import selectors
from gobby.workflows.agent_models import AgentDefinitionBody
from gobby.workflows.agent_resolver import _resolve_inherit

STAMP = "2026-01-01T00:00:00+00:00"
NO_DATABASE = cast(HubDatabase, None)


def selection(*include: str, exclude: tuple[str, ...] = ()) -> dict[str, list[str]]:
    return {"include": list(include), "exclude": list(exclude)}


def definition(workflows: dict[str, Any] | None = None, **fields: Any) -> dict[str, Any]:
    return {
        "name": "fixture-agent",
        "provider": "codex",
        "prompts": {"agent": "Fixture prompt"},
        "workflows": {"rule_selectors": selection(), **(workflows or {})},
        **fields,
    }


def body(raw: dict[str, Any], source: str | None = None) -> AgentDefinitionBody:
    return _resolve_inherit(AgentDefinitionBody.model_validate(raw), source)


def row(name: str, **fields: Any) -> dict[str, Any]:
    return {"id": f"{name}-id", "name": name, "created_at": STAMP, "updated_at": STAMP, **fields}


def skill(name: str, **fields: Any) -> dict[str, Any]:
    return row(name, description="Fixture skill", content="Fixture content", **fields)


def variable(name: str, value: Any, source: str = "installed", **fields: Any) -> dict[str, Any]:
    return row(
        name, enabled=True, enabled_pinned=False, default_value=value, source=source, **fields
    )


SKILLS = [
    skill(
        "fixture-alpha",
        source_type="local",
        metadata={"skillport": {"category": "alpha", "tags": ["port-tag"]}},
    ),
    skill(
        "fixture-beta",
        source_type="github",
        metadata={"gobby": {"category": "beta", "tags": ["local-tag"]}},
    ),
    skill(
        "fixture-fallback",
        metadata={"skillport": {"category": ""}, "gobby": {"category": "fallback"}},
    ),
    skill("fixture-bare"),
    skill("fixture-shared", id="duplicate-local-id", source_type="local"),
    skill("fixture-shared", id="duplicate-remote-id", source_type="github"),
]
RULES = [
    row(
        name,
        enabled=True,
        enabled_pinned=False,
        priority=10,
        definition_json={"event": "before_tool", "effects": [{"type": "block"}]},
        source="installed",
    )
    for name in ("fixture-rule-zeta", "fixture-rule-alpha")
]
VARIABLES = [
    variable("fixture_collision", "default collision", tags=["fixture-tag"]),
    variable("_fixture_default", 12),
    variable("_agent_blocked_tools", ["fixture-default-tool"]),
    variable("fixture_remote", 34, "project"),
    variable("fixture_shared", 1, id="duplicate-installed-id"),
    variable("fixture_shared", 2, "project", id="duplicate-project-id"),
]


def names(selected: set[str] | None) -> list[str] | None:
    return sorted(selected) if selected is not None else None


def skill_result(agent: AgentDefinitionBody, skills: list[Skill]) -> dict[str, Any]:
    return {
        "active": names(selectors.resolve_skills_for_agent(agent, skills)),
        "excluded": sorted(selectors.resolve_excluded_skills_for_agent(agent, skills)),
    }


def skill_cases() -> list[dict[str, Any]]:
    cases = [
        ("filled", selection("source:local", "category:beta", exclude=("name:*shared",))),
        ("null", None),
        ("empty", selection()),
        ("name", selection("name:*bare")),
        ("source", selection("source:github")),
        ("tag", selection("tag:*-tag")),
        ("category-skillport", selection("category:alpha")),
        ("category-gobby", selection("category:beta")),
        ("category-fallback", selection("category:fallback")),
        ("group", selection("group:*")),
        ("missing-source-and-metadata", selection("source:*", exclude=("category:?*",))),
        ("exclude-duplicate-name", selection("source:local", exclude=("source:github",))),
    ]
    skills = [Skill(**item) for item in SKILLS]
    recorded = []
    for name, spec in cases:
        raw = definition({"skill_selectors": spec})
        expect = skill_result(body(raw), skills)
        recorded.append({"name": name, "body": raw, "skills": SKILLS, "expect": expect})
    return recorded


def variable_cases() -> list[dict[str, Any]]:
    cases = [
        ("filled", selection("tag:fixture-tag", "name:_fixture_*")),
        ("null", None),
        ("empty", selection()),
        ("exclude-wins", selection("*", exclude=("name:fixture_remote",))),
        ("group-empty", selection("group:*")),
        ("category-misses-empty", selection("category:x")),
        ("exclude-duplicate-name", selection("source:installed", exclude=("source:project",))),
    ]
    variables = [SessionVariableDefaultRow(**item) for item in VARIABLES]
    recorded = []
    for name, spec in cases:
        raw = definition({"variable_selectors": spec})
        expect = names(selectors.resolve_variables_for_agent(body(raw), variables))
        recorded.append({"name": name, "body": raw, "variables": VARIABLES, "expect": expect})
    return recorded


def pin_cases() -> list[dict[str, Any]]:
    minimal = {
        "name": "fixture-agent",
        "prompts": {"agent": "Fixture"},
        "workflows": {"rule_selectors": {}},
    }
    unicode_values = {"text": "café", "emoji": "🧪", "control": "\u0001", "slash": "/"}
    floats = [0.1, 1.0, 1e16, 1e-7, -0.0]
    integers = [2**53 + 1, 2**64 - 1, -(2**63)]
    inherit = definition(provider="inherit")
    cases = [
        ("minimal", minimal, None),
        (
            "steps-and-variables",
            definition(
                {"variables": {"fixture_value": {"nested": [True, None]}}},
                step_workflow={"steps": [{"name": "fixture-step"}], "variables": {"fixture": 5}},
            ),
            None,
        ),
        ("strings", definition({"variables": unicode_values}), None),
        ("floats", definition({"variables": {"numbers": floats}}), None),
        ("integers", definition({"variables": {"numbers": integers}}), None),
        ("inherit-codex", inherit, "codex"),
        ("inherit-other", inherit, "gemini"),
        ("inherit-missing", inherit, None),
        ("inherit-empty", inherit, ""),
        ("fixed-provider", definition(), "gemini"),
    ]
    recorded = []
    for name, raw, source in cases:
        resolved = body(raw, source)
        recorded.append(
            {
                "name": name,
                "body": raw,
                "cli_source": source,
                "provider": resolved.provider,
                "expect": activation.definition_pin(resolved),
            }
        )
    return recorded


def changes_result(
    agent: AgentDefinitionBody,
    skills: list[Skill],
    rules: list[dict[str, Any]],
    variables: list[dict[str, Any]],
    defaults: dict[str, Any],
    spawned: bool,
) -> dict[str, Any]:
    with (
        patch.object(activation, "resolve_session_project_id", return_value="fixture-project"),
        patch.object(activation, "load_variable_defaults", return_value=defaults),
    ):
        changes, active_rules, active_skills = activation.build_definition_changes(
            agent,
            "fixture-session",
            NO_DATABASE,
            enabled_rules=[RuleDefinitionRow(**item) for item in rules],
            all_skills=skills,
            enabled_variables=[SessionVariableDefaultRow(**item) for item in variables],
            is_spawned=spawned,
        )
    changes["_active_rule_names"] = sorted(changes["_active_rule_names"])
    return {
        "changes": changes,
        "active_rules": sorted(active_rules),
        "active_skills": names(active_skills),
    }


def change_cases() -> list[dict[str, Any]]:
    filled = definition(
        {
            "rule_selectors": selection("name:fixture-rule-*"),
            "skill_selectors": selection("source:local", exclude=("name:*shared",)),
            "variable_selectors": selection("source:installed", exclude=("source:project",)),
            "skill_format": "full",
            "variables": {"fixture_collision": "definition wins", "step_workflow_complete": True},
        },
        step_workflow={"steps": [{"name": "fixture-step"}]},
        blocked_tools=["fixture-blocked-tool"],
        blocked_mcp_tools=["fixture-server:fixture-tool"],
    )
    reserved = definition(
        {
            "variables": {
                "_fixture_reserved": "skip",
                "_seat_procedure": "Fixture procedure",
                "_seat_references": ["fixture-reference"],
                "is_spawned_agent": False,
            }
        }
    )
    empty = definition({"skill_selectors": selection(), "variable_selectors": selection()})
    workflow_only = deepcopy(filled)
    del workflow_only["workflows"]["variables"]["step_workflow_complete"]
    cases = [
        ("filled-with-steps", filled, False),
        ("step-completion-from-workflow-alone", workflow_only, False),
        ("null-selectors-omitted-blocked-tools", definition(), False),
        ("empty-selectors", empty, False),
        ("spawned", definition(), True),
        ("reserved-names-and-spawned-override", reserved, True),
    ]
    defaults = {item["name"]: item["default_value"] for item in VARIABLES}
    skills = [Skill(**item) for item in SKILLS]
    return [
        {
            "name": name,
            "body": raw,
            "skills": SKILLS,
            "rules": RULES,
            "variables": VARIABLES,
            "defaults": defaults,
            "spawned": spawned,
            "expect": changes_result(body(raw), skills, RULES, VARIABLES, defaults, spawned),
        }
        for name, raw, spawned in cases
    ]


def persona_result(agent: AgentDefinitionBody, skills: list[Skill]) -> dict[str, Any]:
    def context(
        agent_body: AgentDefinitionBody, _db: HubDatabase, *, cli_source: str
    ) -> tuple[str, set[str] | None]:
        return "Fixture persona prompt", selectors.resolve_skills_for_agent(agent_body, skills)

    with patch.object(persona, "build_session_persona_context", context):
        changes, active_skills = persona.build_session_persona_changes(agent, NO_DATABASE)
    return {"changes": changes, "active_skills": names(active_skills)}


def persona_cases() -> list[dict[str, Any]]:
    cases = [("filled", selection("category:alpha")), ("null", None), ("empty", selection())]
    skills = [Skill(**item) for item in SKILLS]
    recorded = []
    for name, spec in cases:
        raw = definition(
            {"skill_selectors": spec, "skill_format": "full"},
            surfaces=["persona"],
            prompts={"persona": "Fixture persona prompt"},
        )
        expect = persona_result(body(raw), skills)
        recorded.append({"name": name, "body": raw, "skills": SKILLS, "expect": expect})
    return recorded


def observe(call: Callable[..., dict[str, Any]], *args: Any) -> dict[str, Any]:
    try:
        return {"result": call(*args)}
    except (AttributeError, TypeError) as error:
        for frame, _ in walk_tb(error.__traceback__):
            if frame.f_code is selectors._match_skill.__code__:
                return {"error": type(error).__name__, "skill": frame.f_locals["skill"].name}
        raise


def malformed_cases() -> list[dict[str, Any]]:
    bad = {"skillport": None, "gobby": None}
    category = selection("category:*")
    tag = selection("tag:*")
    match = selection("tag:match")
    cases: list[tuple[str, Any, dict[str, list[str]] | None]] = [
        ("category-null-skillport", bad, category),
        ("category-nonobject-skillport", {"skillport": []}, category),
        ("category-missing-with-bad-fallback", {"gobby": []}, category),
        ("category-nontext", {"skillport": {"category": 1}}, category),
        ("category-null-final", {"gobby": {"category": None}}, category),
        (
            "category-unused-bad-fallback",
            {"skillport": {"category": "ok"}, "gobby": None},
            category,
        ),
        ("tag-bad-gobby", {"gobby": None}, tag),
        ("tag-bad-skillport", {"gobby": {"tags": ["match"]}, "skillport": []}, match),
        ("tag-null", {"gobby": {"tags": None}}, tag),
        ("tag-number", {"skillport": {"tags": 1}}, tag),
        ("tag-bool", {"gobby": {"tags": False}}, tag),
        ("tag-nontext-before-match", {"gobby": {"tags": [None, "match"]}}, match),
        (
            "tag-nontext-after-match",
            {"gobby": {"tags": ["match"]}, "skillport": {"tags": [None]}},
            match,
        ),
        ("tag-text", {"gobby": {"tags": "xy"}}, selection("tag:y")),
        ("tag-object", {"skillport": {"tags": {"match": None}}}, match),
        ("nonobject-metadata", ["ignored"], category),
        ("name-skips-metadata", bad, selection("name:*")),
        ("source-skips-metadata", bad, selection("source:local")),
        ("null-skips-metadata", bad, None),
        ("first-match-skips-metadata", bad, selection("name:*", "category:*")),
        ("exclusion-reads-first", bad, selection("name:*", exclude=("tag:*",))),
        ("first-exclusion-skips-metadata", bad, selection("name:*", exclude=("name:*", "tag:*"))),
    ]
    for label, empty in (
        ("null", None),
        ("string", ""),
        ("zero", 0),
        ("false", False),
        ("list", []),
        ("object", {}),
    ):
        metadata = {"skillport": {"category": empty}, "gobby": None}
        cases.append((f"category-{label}-uses-bad-fallback", metadata, category))

    row_cases = [
        (name, [skill("fixture-malformed", source_type="local", metadata=metadata)], spec)
        for name, metadata, spec in cases
    ]
    rows_with_two_failures = [
        skill("fixture-include-bad", metadata={"gobby": {"tags": None}}),
        skill("fixture-exclude-bad", metadata={"skillport": None}),
    ]
    exclusion_first = selection("tag:*", exclude=("category:fixture-never",))
    row_cases.extend(
        [
            ("exclude-before-include", rows_with_two_failures, exclusion_first),
            ("exclude-before-include-reversed", rows_with_two_failures[::-1], exclusion_first),
        ]
    )

    recorded = []
    for index, (name, rows, spec) in enumerate(row_cases):
        raw = definition({"skill_selectors": spec})
        agent = body(raw)
        skills = [Skill(**item) for item in rows]
        expect = {"skills": observe(skill_result, agent, skills)}
        if index == 0:
            expect["changes"] = observe(changes_result, agent, skills, [], [], {}, False)
            expect["persona"] = observe(persona_result, agent, skills)
        recorded.append({"name": name, "body": raw, "skills": rows, "expect": expect})
    return recorded


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    fixture = {
        "skills": skill_cases(),
        "variables": variable_cases(),
        "pins": pin_cases(),
        "changes": change_cases(),
        "persona": persona_cases(),
        "malformed": malformed_cases(),
    }
    args.output.write_text(
        json.dumps(fixture, indent=2, ensure_ascii=True) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
