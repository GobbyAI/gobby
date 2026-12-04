"""Stop-worker fixture with two generation-tagged lifecycle replies."""

from __future__ import annotations

import recovery_worker as base
import stop_worker

from gobby.worker.decode import Int, Literal, Str
from gobby.worker.ops import DomainOp


async def admit_managed_activation(
    *, method: str, raw_path: str, query_string: str, body: str, headers: str, budget_ms: int
) -> object:
    worker = base._worker()
    return await worker.answer(
        "admit_managed_activation",
        {
            "method": method,
            "raw_path": raw_path,
            "query_string": query_string,
            "body": body,
            "headers": headers,
            "budget_ms": budget_ms,
        },
        {"admitted": True, "spawn": worker.spawn},
    )


async def restart_notice(*, notice: str, timeout_seconds: str) -> object:
    worker = base._worker()
    return await worker.answer(
        "restart_notice",
        {"notice": notice, "timeout_seconds": timeout_seconds},
        {"queued": True, "spawn": worker.spawn},
    )


if __name__ == "__main__":
    base.SYNTHETIC_OPS.update(
        {
            "admit_managed_activation": DomainOp(
                name="admit_managed_activation",
                func="__main__:admit_managed_activation",
                params={
                    "method": Str(),
                    "raw_path": Str(),
                    "query_string": Str(),
                    "body": Str(),
                    "headers": Str(),
                    "budget_ms": Int(),
                },
            ),
            "restart_notice": DomainOp(
                name="restart_notice",
                func="__main__:restart_notice",
                # The production decoders, so the supervisor's own BACK is recorded too.
                params={"notice": Literal(values=("back",)), "timeout_seconds": Str()},
            ),
        }
    )
    stop_worker.main()
