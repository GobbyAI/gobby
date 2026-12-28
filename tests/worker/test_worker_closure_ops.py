"""Red D41: the dormant closure-policy worker op rebuilds what the native adapter sends.

The native closing transaction captures the snapshot, the caller's agent definition and
the effective rule rows under its own locks and sends them as JSON. The op rebuilds the
``ClosureSnapshot``, ``AgentDefinitionBody`` and ``RuleDefinitionRow`` values, runs
``evaluate_closure_policy`` and answers its ``ClosureDecision``. It runs no query and
reads no owner state. The tests cover synthetic inputs and recorded decisions.
"""

from __future__ import annotations

import asyncio
import copy
import inspect
import json
from pathlib import Path
from typing import Any

import pytest

from gobby.storage.definitions.rules import RuleDefinitionRow
from gobby.tasks.closure_policy import ClosureDecision, ClosureSnapshot, evaluate_closure_policy
from gobby.worker.encode import encode_value
from gobby.worker.gate import owner_scope
from gobby.worker.ops import OPS, resolve
from gobby.workflows.agent_models import AgentDefinitionBody

pytestmark = pytest.mark.unit

_OP = "evaluate_closure_policy"
_TASK = "d4100000-0000-4000-8000-000000000001"
_AUTHOR = "d4100000-0000-4000-8000-000000000002"
_SELECTED = "synthetic-closure"


class _NoOwnerState:
    """An owner whose every attribute read fails, so any runner or storage use raises."""

    def __getattr__(self, name: str) -> object:
        raise AssertionError(f"the closure op read owner state: {name}")


def _attestation() -> dict[str, Any]:
    return {
        "kind": "synthetic-implementation",
        "result": "approved",
        "summary": "Synthetic evidence.",
        "evidence": {},
        "reference": None,
        "supersedes_id": None,
        "idempotency_key": None,
        "id": "d4100000-0000-4000-8000-000000000010",
        "task_id": _TASK,
        "sequence": 1,
        "session_id": _AUTHOR,
        "agent_definition": "synthetic-author",
        "agent_definition_hash": "0" * 64,
        "agent_capabilities": [],
        "created_at": "2026-01-01T00:00:00Z",
    }


def _snapshot() -> dict[str, Any]:
    return {
        "event": "task_close",
        "task": {"id": _TASK},
        "caller": {"session_id": _AUTHOR},
        "reason": "done",
        "attestations": [_attestation()],
        "facts": {"synthetic_fact": True},
    }


def _agent() -> dict[str, Any]:
    body = AgentDefinitionBody.model_validate(
        {
            "name": "synthetic-author",
            "prompts": {"agent": "Synthetic."},
            "workflows": {"rule_selectors": {"include": [f"tag:{_SELECTED}"]}},
        }
    )
    return body.model_dump(mode="json")


def _rule(name: str, priority: int, *, tag: str, when: str | None = None) -> dict[str, Any]:
    definition: dict[str, Any] = {
        "event": "task_close",
        "effects": [{"type": "block", "reason": f"{name} blocks"}],
    }
    if when is not None:
        definition["when"] = when
    return {
        "id": f"d4100000-0000-4000-8000-0000000000{priority:02d}",
        "project_id": None,
        "name": name,
        "description": None,
        "enabled": True,
        "enabled_pinned": False,
        "priority": priority,
        "sources": [],
        "definition_json": definition,
        "source": "installed",
        "tags": [tag],
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00+00:00",
        "deleted_at": None,
    }


def _blocking_rules() -> list[dict[str, Any]]:
    return [
        _rule("synthetic-late", 30, tag=_SELECTED, when="facts.get('synthetic_fact')"),
        _rule("synthetic-unselected", 20, tag="synthetic-elsewhere"),
        _rule("synthetic-early", 10, tag=_SELECTED),
    ]


def _direct(
    snapshot: dict[str, Any], agent: dict[str, Any], rules: list[dict[str, Any]]
) -> ClosureDecision:
    """Python's in-process evaluation of the same inputs: the op's oracle."""
    return evaluate_closure_policy(
        ClosureSnapshot.model_validate(snapshot),
        agent=AgentDefinitionBody.model_validate(agent),
        rules=[RuleDefinitionRow(**copy.deepcopy(row)) for row in rules],
    )


def _call(params: dict[str, Any]) -> Any:
    """Decode ``params`` with the op's own specs, as the facade does, and run it."""
    op = OPS[_OP]
    assert params.keys() == op.params.keys()
    decoded = {key: spec.decode(params[key]) for key, spec in op.params.items()}

    async def run() -> Any:
        with owner_scope(_NoOwnerState()):
            answer = resolve(op)(**decoded)
            return await answer if inspect.isawaitable(answer) else answer

    return asyncio.run(run())


def test_op_declares_exactly_the_three_held_inputs() -> None:
    assert set(OPS[_OP].params) == {"snapshot", "agent", "rules"}


def test_op_answers_pythons_decision_with_ordered_blockers() -> None:
    snapshot, agent, rules = _snapshot(), _agent(), _blocking_rules()
    expected = _direct(snapshot, agent, rules)
    assert expected.allowed is False
    assert len(expected.blockers) == 2

    answer = _call({"snapshot": snapshot, "agent": agent, "rules": rules})

    assert answer == expected
    assert encode_value(answer) == {
        "_type": "ClosureDecision",
        "allowed": False,
        "blockers": list(expected.blockers),
        "policy_revision": expected.policy_revision,
        "snapshot_revision": expected.snapshot_revision,
    }


def test_op_replays_recorded_task_close_decisions() -> None:
    repo_root = Path(__file__).resolve().parents[2]
    captures = repo_root / "crates/gworkflows/tests/fixtures/closure_capture"
    replayed = 0

    for path in sorted(captures.glob("closure_*.json")):
        vector = json.loads(path.read_text(encoding="utf-8"))
        if vector["snapshot"]["event"] != "task_close":
            continue
        answer = _call({key: vector[key] for key in ("snapshot", "agent", "rules")})
        assert encode_value(answer) == {"_type": "ClosureDecision", **vector["expected"]}, vector[
            "case_id"
        ]
        replayed += 1

    assert replayed == 82


def test_op_allows_when_no_selected_rule_blocks() -> None:
    snapshot, agent = _snapshot(), _agent()
    rules = [
        _rule("synthetic-late", 30, tag=_SELECTED, when="not facts.get('synthetic_fact')"),
        _rule("synthetic-unselected", 20, tag="synthetic-elsewhere"),
    ]
    expected = _direct(snapshot, agent, rules)
    assert expected.allowed is True

    answer = _call({"snapshot": snapshot, "agent": agent, "rules": rules})

    assert answer == expected
    assert answer.blockers == ()


@pytest.mark.parametrize(
    ("target", "key", "value"),
    [
        ("snapshot", "unexpected", True),
        ("snapshot", "event", "task_reopen"),
        ("agent", "workflows", None),
        ("rule", "unexpected", True),
    ],
)
def test_invalid_inputs_fail_instead_of_deciding(target: str, key: str, value: object) -> None:
    snapshot, agent, rules = _snapshot(), _agent(), _blocking_rules()
    held: dict[str, Any] = {"snapshot": snapshot, "agent": agent, "rule": rules[0]}[target]
    held[key] = value

    with pytest.raises((TypeError, ValueError)):
        _call({"snapshot": snapshot, "agent": agent, "rules": rules})
