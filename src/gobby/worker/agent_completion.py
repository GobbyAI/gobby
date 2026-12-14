"""The worker ops the native completion deliverer calls for terminal agent runs.

Each op resolves the database and completion registry from the worker's current owner,
so the wire carries only the run, and delivers under the terminal delivery shield. While
delivery admission is closed the op raises, so the caller keeps the run and rereads it
later instead of taking a refusal for a delivered run.
"""

from __future__ import annotations

from typing import Any

from gobby.agents import terminal_delivery
from gobby.storage.agents import LocalAgentRunManager
from gobby.worker.gate import current_owner


async def deliver_existing_terminal_run(run_id: str, message: str | None) -> bool:
    """Reread a terminal run and deliver it; false when it is missing or not terminal."""
    owner = current_owner()
    database = owner.database

    async def operation() -> bool:
        return await terminal_delivery.deliver_existing_terminal_run_unshielded(
            db=database,
            agent_run_manager=LocalAgentRunManager(database),
            completion_registry=getattr(owner, "completion_registry", None),
            run_id=run_id,
            run_db=terminal_delivery.run_terminal_delivery_offload,
            message=message,
        )

    return await terminal_delivery.shielded_terminal_delivery(
        run_id, operation, raise_if_closed=True
    )


async def deliver_composed_terminal_run(
    run_id: str, result: dict[str, Any] | None, message: str
) -> None:
    """Deliver a composed terminal result to the run's subscribers and clean the run up."""
    owner = current_owner()

    async def operation() -> None:
        await terminal_delivery.deliver_and_cleanup_terminal_run(
            db=owner.database,
            completion_registry=getattr(owner, "completion_registry", None),
            run_id=run_id,
            result=result,
            message=message,
            run_db=terminal_delivery.run_terminal_delivery_offload,
        )

    await terminal_delivery.shielded_terminal_delivery(run_id, operation, raise_if_closed=True)
