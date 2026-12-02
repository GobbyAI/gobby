"""A fixture worker for the backend's periodic tests; never a production entry point.

It is ``recovery_worker.py`` with the three ``periodic.*`` ops added to its op table, so a
test sees every periodic frame the daemon writes. Each periodic call is recorded in
``ops.jsonl`` like a recovery op call and answered from ``fixture.json`` the same way. Their
default replies:

- ``periodic.schedule`` builds each group named in the script's ``"periodic_groups"`` list
  with one Python segment and a first run of 0.
- ``periodic.start`` answers ``started`` with no start wait.
- ``periodic.poll`` answers ``finished`` with ``ok`` true and a next delay of one hour.
"""

from __future__ import annotations

from typing import Any

import recovery_worker as base

from gobby.worker.ops import OPS, DomainOp

SCHEDULE = "periodic.schedule"
START = "periodic.start"
POLL = "periodic.poll"
HOUR_MS = 3_600_000


async def schedule(*, generation: int, bound_natives: list[str]) -> object:
    worker = base._worker()
    groups = [
        {"group": name, "first_run_ms": 0, "segments": [{"segment": 0, "kind": "python"}]}
        for name in worker.script.get("periodic_groups", [])
    ]
    params = {"generation": generation, "bound_natives": list(bound_natives)}
    return await worker.answer(SCHEDULE, params, {"groups": groups})


async def start(
    *, group: str, attempt: str, segment: int, deadline_ms: int | None, skip_scopes: list[str]
) -> object:
    params: dict[str, Any] = {
        "group": group,
        "attempt": attempt,
        "segment": segment,
        "deadline_ms": deadline_ms,
        "skip_scopes": list(skip_scopes),
    }
    return await base._worker().answer(START, params, {"status": "started", "start_wait_ms": 0})


async def poll(*, group: str, attempt: str, segment: int) -> object:
    params = {"group": group, "attempt": attempt, "segment": segment}
    default = {
        "status": "finished",
        "segment": segment,
        "ok": True,
        "error": None,
        "elapsed_ms": 0,
        "next_delay_ms": HOUR_MS,
        "skip_rest": False,
        "timed_out": False,
    }
    return await base._worker().answer(POLL, params, default)


# The real periodic ops' names and param specs, each served by this module's function.
PERIODIC_OPS = {
    name: DomainOp(name=name, func=f"{__name__}:{function}", params=OPS[name].params)
    for name, function in ((SCHEDULE, "schedule"), (START, "start"), (POLL, "poll"))
}


def main() -> None:
    # The base worker serves its module's op table, so the periodic ops join it there.
    base.SYNTHETIC_OPS.update(PERIODIC_OPS)
    base.main()


if __name__ == "__main__":
    main()
