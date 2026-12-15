"""Fixture-only backend: the readiness bootstrap with every closure evaluation recorded.

The isolated replay daemon runs this in place of ``tests/e2e/readiness_bootstrap.py``. It
wraps ``evaluate_closure_policy`` where ``prepare_closure`` calls it, inside the closure
transaction, and appends the evaluator's exact inputs and its decision to the run home's
capture file. The wrapper calls through unchanged, reads nothing and writes nothing else.
"""

from __future__ import annotations

import dataclasses
import json
import os
import runpy
import sys
import threading
from datetime import datetime
from pathlib import Path
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from gobby.storage.definitions.rules import RuleDefinitionRow
    from gobby.tasks.closure_policy import ClosureDecision, ClosureSnapshot
    from gobby.workflows.agent_models import AgentDefinitionBody

CAPTURE_NAME = "closure_capture.jsonl"
READINESS_BOOTSTRAP = Path(__file__).resolve().parents[2] / "e2e" / "readiness_bootstrap.py"


def rule_row(row: RuleDefinitionRow) -> dict[str, Any]:
    """Every field of a rule row, datetimes in ISO form, nulls kept."""
    return {field.name: _plain(getattr(row, field.name)) for field in dataclasses.fields(row)}


def _plain(value: object) -> object:
    return value.isoformat() if isinstance(value, datetime) else value


def install(capture: Path) -> None:
    """Record every closure evaluation of this process to ``capture``."""
    from gobby.tasks import closure_snapshot
    from gobby.tasks.closure_policy import evaluate_closure_policy as evaluate

    lock = threading.Lock()

    def recording(
        snapshot: ClosureSnapshot,
        *,
        agent: AgentDefinitionBody,
        rules: list[RuleDefinitionRow],
    ) -> ClosureDecision:
        decision = evaluate(snapshot, agent=agent, rules=rules)
        record = {
            "snapshot": snapshot.model_dump(mode="json"),
            "agent": agent.model_dump(mode="json"),
            "rules": [rule_row(row) for row in rules],
            "decision": {
                "allowed": decision.allowed,
                "blockers": list(decision.blockers),
                "policy_revision": decision.policy_revision,
                "snapshot_revision": decision.snapshot_revision,
            },
        }
        line = json.dumps(record, sort_keys=True, ensure_ascii=False)
        with lock, capture.open("a", encoding="utf-8") as stream:
            stream.write(line + "\n")
        return decision

    # prepare_closure resolves this module global at each call (closure_snapshot.py:268).
    vars(closure_snapshot)["evaluate_closure_policy"] = recording


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("Closure capture requires an isolated test process")
    sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "src"))
    install(Path(os.environ["GOBBY_HOME"]) / CAPTURE_NAME)
    runpy.run_path(str(READINESS_BOOTSTRAP), run_name="__main__")


if __name__ == "__main__":
    main()
