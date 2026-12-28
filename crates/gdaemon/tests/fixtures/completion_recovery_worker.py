"""Record completion frames and run real subscriber recovery against the test hub."""

import os
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast

import periodic_recovery_worker as periodic
import recovery_worker as base
import stop_worker

from gobby.runner_lifecycle_agents import _recover_agent_completion_subscribers_on_startup
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.worker.ops import OPS, DomainOp

if TYPE_CHECKING:
    from gobby.runner import GobbyRunner

EXISTING = "agents.deliver_existing_terminal_run"
COMPOSED = "agents.deliver_composed_terminal_run"


class CompletionWorker(stop_worker.StopWorker):
    async def answer(
        self, op: str, params: dict[str, Any], default: object, kind: str = "op"
    ) -> object:
        if op != base.COMPLETION:
            return await super().answer(op, params, default, kind)

        self.record({"kind": "op", "name": op, "params": params})
        if self.spawn == 2:
            await base._park("completion-recovery-parked", "completion-recovery-release")

        async def wake(session_id: str, _message: str, payload: dict[str, str]) -> dict[str, bool]:
            self.record({"kind": "subscriber_ack", "session_id": session_id, **payload})
            return {"delivered": True}

        database = PostgresHubDatabase(os.environ["DATABASE_URL"], lifecycle="runner")
        try:
            runner = SimpleNamespace(
                database=database, worker_form=True, wake_dispatcher=SimpleNamespace(wake=wake)
            )
            # The real recovery entry point uses only the three runner ports supplied here.
            return await _recover_agent_completion_subscribers_on_startup(
                cast("GobbyRunner", runner)
            )
        finally:
            database.close()


async def existing(*, run_id: str, message: str | None) -> object:
    return await base._worker().answer(EXISTING, {"run_id": run_id, "message": message}, True)


async def composed(*, run_id: str, result: object, message: str) -> object:
    params = {"run_id": run_id, "result": result, "message": message}
    return await base._worker().answer(COMPOSED, params, True)


if __name__ == "__main__":
    for name, function in ((EXISTING, "existing"), (COMPOSED, "composed")):
        base.SYNTHETIC_OPS[name] = DomainOp(
            name=name, func=f"{__name__}:{function}", params=OPS[name].params
        )
    base.serve = stop_worker.serve
    periodic.main(CompletionWorker)
