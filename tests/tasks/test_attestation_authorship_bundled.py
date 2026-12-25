"""Research-spike closure requires implementation and independent candidate review."""

from pathlib import Path
from typing import Any

import pytest
import yaml

from gobby.storage.definitions.rules import RuleDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.tasks import LocalTaskManager
from gobby.tasks.attestations import (
    AttestationSubmission,
    list_attestations,
    record_attestation,
)
from gobby.tasks.closure_policy import ClosureSnapshot, evaluate_closure_policy
from gobby.workflows.agent_models import AgentDefinitionBody
from tests.fixtures.agent_sessions import AgentSessions

pytestmark = pytest.mark.unit

_WORKFLOWS = Path(__file__).parents[2] / "src/gobby/install/shared/workflows"
# Row-level keys sync stores beside a rule body, not inside it.
_ROW_KEYS = {"description", "priority"}


def _yaml_files(subdir: str) -> list[dict[str, Any]]:
    return [
        yaml.safe_load(path.read_text()) for path in sorted((_WORKFLOWS / subdir).rglob("*.yaml"))
    ]


def _definitions() -> list[dict[str, Any]]:
    return _yaml_files("agents")


def _install_rules(db: HubDatabase, project_id: str, documents: list[dict[str, Any]]) -> None:
    """Store rule documents the way sync does: row keys beside the body."""
    manager = RuleDefinitionManager(db)
    for document in documents:
        for name, body in (document.get("rules") or {}).items():
            manager.create(
                name,
                {key: value for key, value in body.items() if key not in _ROW_KEYS},
                project_id=project_id,
                description=body.get("description"),
                priority=body.get("priority", 100),
                tags=document["tags"],
            )


def _research_spike_definition() -> dict[str, Any]:
    """The one bundled definition that writes only implementation, scoped to task types."""
    matches = [
        definition
        for definition in _definitions()
        if set(definition.get("task_attestation_writes") or []) == {"implementation"}
        and (definition.get("task_attestation_scope") or {}).get("task_types")
    ]
    assert len(matches) == 1, (
        "expected one bundled spike definition that writes only implementation"
    )
    return matches[0]


def _closure_documents_selected_by(definition: dict[str, Any]) -> list[dict[str, Any]]:
    """Closure rule documents that the definition selects by tag."""
    selected = {
        selector.removeprefix("tag:")
        for selector in definition["workflows"]["rule_selectors"]["include"]
        if selector.startswith("tag:")
    }
    return [
        document
        for document in _yaml_files("rules")
        if selected & set(document.get("tags") or [])
        and any(
            body.get("event") in ("task_close", "task_land")
            for body in (document.get("rules") or {}).values()
        )
    ]


def test_research_spike_closes_on_its_implementation_and_an_independent_review(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    project_id = sample_project["id"]
    spike = _research_spike_definition()
    documents = _closure_documents_selected_by(spike)
    _install_rules(temp_db, project_id, documents)
    seats = AgentSessions(temp_db, project_id)
    author = seats.add(
        spike["name"],
        definition_fields={
            "task_attestation_writes": spike["task_attestation_writes"],
            "task_attestation_kinds": spike.get("task_attestation_kinds") or {},
            "task_attestation_scope": spike["task_attestation_scope"],
            "workflows": {"rule_selectors": spike["workflows"]["rule_selectors"]},
        },
    )
    reviewer = seats.add("synthetic-reviewer", definition_fields={"task_attestation_writes": ["*"]})
    tasks = LocalTaskManager(temp_db)
    task = tasks.create_task(
        project_id,
        "Survey the options",
        task_type=spike["task_attestation_scope"]["task_types"][0],
        category=spike["task_close_scope"]["categories"][0],
        validation_criteria="Criteria hold.",
    )
    tasks.claim_task(task.id, author)
    candidate_sha = "b" * 40
    candidate = {"scheme": "git", "value": candidate_sha}
    record_attestation(
        temp_db,
        task_id=task.id,
        session_id=author,
        submission=AttestationSubmission(
            kind="implementation", result="approved", summary="Observed.", reference=candidate
        ),
    )
    rules = RuleDefinitionManager(temp_db).list_effective(project_id)
    closer = AgentDefinitionBody.model_validate(
        {
            "name": spike["name"],
            "prompts": {"agent": "Close the task."},
            "workflows": {
                "rule_selectors": {"include": spike["workflows"]["rule_selectors"]["include"]}
            },
        }
    )

    def closing_snapshot() -> ClosureSnapshot:
        return ClosureSnapshot(
            event="task_close",
            task={"id": task.id},
            attestations=tuple(list_attestations(temp_db, task.id)),
            # Provenance the daemon supplies for a candidate under a trusted project policy.
            # The candidate touches no security path, so no security approval is required.
            facts={
                "candidate_commit_sha": candidate_sha,
                "project_policy_available": True,
                "candidate_paths_available": True,
                "candidate_paths": [".gobby/plans/research/report.md"],
                "project_policy": {"security_paths": []},
            },
        )

    before = evaluate_closure_policy(closing_snapshot(), agent=closer, rules=rules)
    assert not before.allowed
    assert any("candidate review" in reason for reason in before.blockers)

    record_attestation(
        temp_db,
        task_id=task.id,
        session_id=reviewer,
        submission=AttestationSubmission(
            kind="independent-review", result="approved", summary="Observed.", reference=candidate
        ),
    )
    after = evaluate_closure_policy(closing_snapshot(), agent=closer, rules=rules)

    assert after.allowed, after.blockers
