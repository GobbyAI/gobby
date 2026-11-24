"""Park or raise one recovery step of the genuine runner (plan 3.8, "Park bootstrap").

The full-daemon harness runs this script in the backend argv in place of
``readiness_bootstrap.py``, which it then runs unchanged. At process entry it writes
``<home>/recovery-booted`` and appends ``{"pid": <pid>}`` to ``<home>/recovery-boots.jsonl``, so
the file counts every worker the supervisor spawns. It reads ``<home>/recovery-park.json``
(``{"step": <slot>, "action": "park" | "raise"}``, or ``{}``) and replaces the slot's target on
its defining module or class, on every loaded module attribute that is the original, and on
every ``init_subsystems`` keyword default that is the original. A parked target writes
``<home>/recovery-parked`` and waits; a raising one writes ``<home>/recovery-raised`` and raises.
In every case ``gobby.worker.recovery._set_restart_recovery_ready`` is wrapped to write
``<home>/recovery-ready.json`` with the ``failed_steps`` it was called with.
"""

from __future__ import annotations

import asyncio
import functools
import importlib
import inspect
import json
import os
import sys
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[2]
BOOTED = "recovery-booted"
BOOTS = "recovery-boots.jsonl"
PARK = "recovery-park.json"
PARKED = "recovery-parked"
RAISED = "recovery-raised"
READY = "recovery-ready.json"
SUBSYSTEMS = "gobby.runner_lifecycle_subsystems"
READY_TARGET = ("gobby.worker.recovery", "_set_restart_recovery_ready")
# The Python leg's readiness is an inline assignment, so its park sits after the last call
# before it; the Rust leg's readiness op calls the helper.
TARGETS: dict[str, tuple[tuple[str, str, bool], ...]] = {
    "hook_inbox_drain": (("gobby.hooks.inbox", "drain_hook_inbox_barrier", False),),
    "hook_barrier_classification": (
        ("gobby.runner_hook_replay", "classify_hook_replay_barrier", False),
    ),
    "recovery_ready": (
        (SUBSYSTEMS, "_start_system_automation_loop", True),
        (*READY_TARGET, False),
    ),
}


def _signal(home: Path, name: str) -> None:
    (home / name).write_text(str(os.getpid()), encoding="utf-8")


def _park_sync(home: Path) -> None:
    _signal(home, PARKED)
    while True:
        time.sleep(0.1)


async def _park_async(home: Path) -> None:
    _signal(home, PARKED)
    while True:
        await asyncio.sleep(0.1)


def _directive(home: Path, action: str, after: bool) -> Callable[[Any], Any]:
    """A wrapper factory: park before the call (or after it), or raise instead of it."""

    def wrap(original: Any) -> Any:
        if inspect.iscoroutinefunction(original):

            @functools.wraps(original)
            async def directed_async(*args: Any, **kwargs: Any) -> Any:
                if action == "raise":
                    _signal(home, RAISED)
                    raise RuntimeError("recovery park raise")
                if after:
                    await original(*args, **kwargs)
                await _park_async(home)

            return directed_async

        @functools.wraps(original)
        def directed(*args: Any, **kwargs: Any) -> Any:
            if action == "raise":
                _signal(home, RAISED)
                raise RuntimeError("recovery park raise")
            if after:
                original(*args, **kwargs)
            _park_sync(home)

        return directed

    return wrap


def _record_ready(home: Path) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        def recorded(runner: Any, failed_steps: tuple[str, ...]) -> Any:
            payload = {"pid": os.getpid(), "failed_steps": list(failed_steps)}
            (home / READY).write_text(json.dumps(payload), encoding="utf-8")
            return original(runner, failed_steps)

        return recorded

    return wrap


def replace(module_name: str, qualified_name: str, make: Callable[[Any], Any]) -> None:
    """Replace a target in the three places the runner can reach it from."""
    owner: Any = importlib.import_module(module_name)
    members = qualified_name.split(".")
    for member in members[:-1]:
        owner = getattr(owner, member)
    original = getattr(owner, members[-1])
    wrapper = make(original)
    setattr(owner, members[-1], wrapper)
    for module in list(sys.modules.values()):
        namespace = getattr(module, "__dict__", None)
        if not isinstance(namespace, dict):
            continue
        for name, value in list(namespace.items()):
            if value is original:
                setattr(module, name, wrapper)
    subsystems = sys.modules.get(SUBSYSTEMS)
    defaults = getattr(getattr(subsystems, "init_subsystems", None), "__kwdefaults__", None)
    if isinstance(defaults, dict):
        for name, value in list(defaults.items()):
            if value is original:
                defaults[name] = wrapper


def install(home: Path) -> None:
    replace(*READY_TARGET, _record_ready(home))
    try:
        directive = json.loads((home / PARK).read_text(encoding="utf-8"))
    except FileNotFoundError:
        return
    step = directive.get("step")
    if not step:
        return
    action = directive["action"]
    if action not in {"park", "raise"}:
        raise RuntimeError(f"unknown recovery park action {action!r}")
    if step not in TARGETS:
        raise RuntimeError(f"no recovery park target for step {step!r}")
    for module_name, qualified_name, after in TARGETS[step]:
        replace(module_name, qualified_name, _directive(home, action, after))


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The recovery park bootstrap requires an isolated test process")
    home = Path(os.environ["GOBBY_HOME"])
    with (home / BOOTS).open("a", encoding="utf-8") as boots:
        boots.write(json.dumps({"pid": os.getpid()}) + "\n")
    _signal(home, BOOTED)
    install(home)
    sys.path.insert(0, str(REPO))
    from tests.e2e import readiness_bootstrap

    readiness_bootstrap.main()


if __name__ == "__main__":
    main()
