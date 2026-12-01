"""Restart a case's owned launch while its fixtures stay open."""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping
from contextlib import AbstractContextManager, ExitStack, contextmanager, suppress
from dataclasses import dataclass, replace
from typing import TYPE_CHECKING, Any

import httpx
import psutil

from tests.contracts.pilot_teardown import is_resource_tracker
from tests.contracts.recorder_v3_seeds import wait_held
from tests.contracts.recorder_v3_support import RecorderError

if TYPE_CHECKING:
    from tests.contracts.recorder_daemon_v3 import RecorderDaemon

RESTART_KEY = "restart_daemon"


def restart_problem(step: object) -> str | None:
    if not isinstance(step, Mapping) or set(step) not in (
        {"fake", "count", "timeout_seconds"},
        {"qdrant", "timeout_seconds"},
    ):
        return "needs fake, count and timeout_seconds, or qdrant and timeout_seconds"
    timeout = step["timeout_seconds"]
    if type(timeout) not in (int, float) or not 0 < timeout <= 30:
        return "timeout_seconds must be greater than 0 and at most 30"
    if "qdrant" in step:
        return None if step["qdrant"] is True else "qdrant must be true"
    if not isinstance(step["fake"], str) or not step["fake"]:
        return "fake must be a nonempty name"
    if type(step["count"]) is not int or step["count"] < 1:
        return "count must be a positive integer"
    return None


@dataclass
class CaseBinding:
    """The case being recorded, with the daemon and client its later steps use."""

    daemon: Any
    client: httpx.Client
    case: Mapping[str, Any]


@contextmanager
def restartable_daemon[Daemon: RecorderDaemon](
    owned: Daemon,
    start: Callable[[], AbstractContextManager[Daemon]],
    kill: Callable[[Daemon], None],
) -> Iterator[Callable[[Daemon, Callable[[], None]], Daemon]]:
    """Own the replacement's context until the case exits."""
    with ExitStack() as launches:

        def restart(current: Daemon, drop: Callable[[], None]) -> Daemon:
            if current is not owned:
                raise RecorderError(f"daemon PID {current.pid} is not owned by this launch")
            kill(owned)
            drop()
            return launches.enter_context(start())

        yield restart


@contextmanager
def _relaunch[Daemon: RecorderDaemon](daemon: Daemon) -> Iterator[Daemon]:
    if daemon.launch is None:
        raise RecorderError("restart_daemon needs an owned isolated launch")
    _, start = daemon.launch
    with start() as instance:
        if instance is None:
            raise RecorderError("the replacement daemon did not start")
        yield replace(
            daemon,
            http_url=instance.http_url,
            ws_port=instance.ws_port,
            pid=instance.pid,
            launch=(instance, start),
        )


def _kill_launch(daemon: RecorderDaemon) -> None:
    if daemon.launch is None:
        raise RecorderError("restart_daemon needs an owned isolated launch")
    instance, _ = daemon.launch
    if daemon.pid != instance.process.pid or instance.process.poll() is not None:
        raise RecorderError(f"daemon PID {daemon.pid} is not an owned live process")
    root = psutil.Process(instance.process.pid)
    if instance.process.poll() is not None:
        raise RecorderError(f"owned daemon PID {daemon.pid} exited before the crash")
    children = root.children(recursive=True)
    victims = (root, *children)
    trackers = [process.pid for process in victims if is_resource_tracker(process)]
    assert trackers == [], f"owned daemon tree has resource tracker PIDs {trackers}"
    for process in victims:
        with suppress(psutil.NoSuchProcess):
            process.kill()
    instance.process.wait(timeout=20)
    _, alive = psutil.wait_procs(children, timeout=20)
    if alive:
        raise RecorderError(f"owned daemon children survived the crash: {[p.pid for p in alive]}")


def case_seed_step(
    step: Mapping[str, Any],
    binding: CaseBinding,
    cleanup: ExitStack,
    client_for: Callable[[Any], httpx.Client],
) -> bool:
    """Handle catalog seed steps that can replace the current case binding."""
    if RESTART_KEY not in step:
        return False
    from tests.contracts.catalog.daemon_cases import _fakes_of, qdrant_proxy_of
    from tests.contracts.recorder_v3_case import is_pilot

    case = binding.case
    if is_pilot(case):
        raise RecorderError(f"{case['name']}: {RESTART_KEY} cannot run in a pilot-prepared case")
    body = step[RESTART_KEY]
    if (problem := restart_problem(body)) is not None:
        raise RecorderError(f"{RESTART_KEY} {problem}")
    daemon = binding.daemon
    restart = cleanup.enter_context(
        restartable_daemon(daemon, lambda: _relaunch(daemon), _kill_launch)
    )
    if "fake" in body:
        fakes = _fakes_of(daemon)
        wait_held(body, fakes)
        drop = fakes[body["fake"]].drop_holds
    else:
        proxy = qdrant_proxy_of(daemon)
        if proxy is None:
            raise RecorderError("restart_daemon needs a disposable Qdrant proxy")
        if not proxy.wait_held(body["timeout_seconds"]):
            raise RecorderError("restart_daemon timed out waiting for the armed Qdrant hold")
        drop = proxy.drop_holds
    binding.daemon = restart(daemon, drop)
    binding.client = client_for(binding.daemon)
    return True
