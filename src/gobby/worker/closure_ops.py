"""The interim closure-policy op for native closes (D41), dormant until bound.

The native closing transaction sends the snapshot, the caller's agent definition and the
effective rule rows it holds. The op rebuilds them and answers Python's decision. It runs
no query and reads no owner state. Domain modules are imported at call time, so importing
this module loads no other gobby module.
"""

from __future__ import annotations

import asyncio
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from gobby.tasks.closure_policy import ClosureDecision


async def evaluate_closure_policy(
    *, snapshot: dict[str, Any], agent: dict[str, Any], rules: object
) -> ClosureDecision:
    """Rebuild the held rows and evaluate them; invalid input raises instead of deciding."""
    from gobby.storage.definitions.rules import RuleDefinitionRow
    from gobby.tasks import closure_policy
    from gobby.workflows.agent_models import AgentDefinitionBody

    if not isinstance(rules, list):
        raise TypeError("rules must be a list of rule rows")
    return await asyncio.to_thread(
        closure_policy.evaluate_closure_policy,
        closure_policy.ClosureSnapshot.model_validate(snapshot),
        agent=AgentDefinitionBody.model_validate(agent),
        rules=[RuleDefinitionRow(**row) for row in rules],
    )
