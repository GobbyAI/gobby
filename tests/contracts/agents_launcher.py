"""The reusable fake CLI launcher for the in-process agents vector families.

- ``no_subprocess_guard``: for a block, every process-launch entry point in ``GUARDED_CALLS``
  raises ``LaunchGuardViolation`` and is noted in ``SubprocessGuard.reached``; the originals
  are restored on exit.
- ``fake_launcher``: one case's launch double. Inside it the guard is active, each
  ``SpawnRequest`` built without a runtime registry is bound to a ``FakeRuntime`` and an
  in-memory terminal store through ``bind_spawn_runtime``, the SRT preflight is a logged
  no-op, and ``shutil.which`` answers from a script and is logged. A launch the code under
  test reached and swallowed still fails the case when the block exits.
"""

from __future__ import annotations

import contextlib
import importlib
import os
import shutil
from collections.abc import Callable, Iterator, Mapping
from dataclasses import dataclass, field
from typing import Any

from gobby.agents import srt_runtime
from gobby.agents.spawn_models import SpawnRequest
from tests.contracts.vector_support import CallLog
from tests.terminals.fakes import FakeRuntime, MemoryTerminalStore, bind_spawn_runtime

GUARDED_CALLS: tuple[str, ...] = (
    "subprocess.Popen",
    "subprocess.run",
    "subprocess.call",
    "subprocess.check_call",
    "subprocess.check_output",
    "os.execl",
    "os.execle",
    "os.execlp",
    "os.execlpe",
    "os.execv",
    "os.execve",
    "os.execvp",
    "os.execvpe",
    "os.posix_spawn",
    "os.posix_spawnp",
    "os.system",
    "os.kill",
    "os.killpg",
    "asyncio.create_subprocess_exec",
    "asyncio.create_subprocess_shell",
    "asyncio.subprocess.create_subprocess_exec",
    "asyncio.subprocess.create_subprocess_shell",
    "gobby.utils.spawn.run",
    "gobby.utils.spawn.popen",
    "gobby.utils.spawn.create_subprocess_exec",
    "gobby.utils.spawn.create_session_exec",
)
"""``module.attribute`` names the guard replaces while it is active: launches and signals."""

SYNTHETIC_BIN_DIR = "/synthetic/bin"
"""Where ``shutil.which`` finds an executable the case did not script."""


class LaunchGuardViolation(AssertionError):
    """A case reached a real process launch."""


@dataclass
class SubprocessGuard:
    """The guarded calls a block reached, in order."""

    reached: list[str] = field(default_factory=list)


def _patch(stack: contextlib.ExitStack, target: object, attribute: str, value: object) -> None:
    """Set ``target.attribute`` to ``value`` until ``stack`` closes, then restore it."""
    original = getattr(target, attribute)
    setattr(target, attribute, value)
    stack.callback(setattr, target, attribute, original)


def _refusal(guard: SubprocessGuard, name: str) -> Callable[..., Any]:
    """A stand-in that notes ``name`` was reached and raises before any process starts.

    It raises synchronously, so an awaited asyncio entry point fails at the call too.
    """

    def refuse(*_args: object, **_kwargs: object) -> Any:
        guard.reached.append(name)
        raise LaunchGuardViolation(f"a vector case reached the process launch {name}")

    return refuse


@contextlib.contextmanager
def no_subprocess_guard() -> Iterator[SubprocessGuard]:
    """Make every ``GUARDED_CALLS`` entry raise ``LaunchGuardViolation`` for the block."""
    guard = SubprocessGuard()
    with contextlib.ExitStack() as stack:
        for name in GUARDED_CALLS:
            module_name, attribute = name.rsplit(".", 1)
            module = importlib.import_module(module_name)
            if hasattr(module, attribute):
                _patch(stack, module, attribute, _refusal(guard, name))
        yield guard


@dataclass
class FakeLauncher:
    """One case's launch double: its guard, call log, ``which`` script and bindings."""

    guard: SubprocessGuard
    calls: CallLog
    which: dict[str, str | None]
    bindings: list[tuple[MemoryTerminalStore, FakeRuntime]] = field(default_factory=list)


def _scripted_which(launcher: FakeLauncher) -> Callable[..., str | None]:
    """``shutil.which`` answered from the launcher's script and logged by name only."""

    def which(
        cmd: str | os.PathLike[str], mode: int = os.F_OK | os.X_OK, path: object = None
    ) -> str | None:
        del mode, path
        name = os.fspath(cmd)
        launcher.calls.record("shutil", "which", (name,))
        if name in launcher.which:
            return launcher.which[name]
        return f"{SYNTHETIC_BIN_DIR}/{name}"

    return which


def _binding_init(launcher: FakeLauncher, original: Callable[..., None]) -> Callable[..., None]:
    """``SpawnRequest.__init__`` that binds a fake runtime when the request has no registry."""

    def init(self: SpawnRequest, *args: Any, **kwargs: Any) -> None:
        original(self, *args, **kwargs)
        if self.terminal_runtime_registry is None:
            launcher.bindings.append(bind_spawn_runtime(self))

    return init


def _preflight_no_op(launcher: FakeLauncher) -> Callable[..., Any]:
    """The SRT preflight as a logged no-op with no host-specific arguments."""

    async def preflight(*_args: object, **_kwargs: object) -> None:
        launcher.calls.record("srt_runtime", "preflight")

    return preflight


@contextlib.contextmanager
def fake_launcher(
    *,
    which: Mapping[str, str | None] | None = None,
    calls: CallLog | None = None,
) -> Iterator[FakeLauncher]:
    """Run a case with no real launch; see the module docstring for what it replaces.

    ``which`` maps an executable name to its answer (``None`` for absent); any other name
    resolves under ``SYNTHETIC_BIN_DIR``. ``calls`` is the case's call log, a new one when
    omitted. Exiting raises ``LaunchGuardViolation`` when the guard recorded a reached call.
    """
    with no_subprocess_guard() as guard, contextlib.ExitStack() as stack:
        launcher = FakeLauncher(
            guard=guard,
            calls=calls if calls is not None else CallLog(),
            which=dict(which or {}),
        )
        _patch(stack, shutil, "which", _scripted_which(launcher))
        _patch(stack, srt_runtime, "_preflight_srt", _preflight_no_op(launcher))
        _patch(stack, SpawnRequest, "__init__", _binding_init(launcher, SpawnRequest.__init__))
        yield launcher
    if guard.reached:
        raise LaunchGuardViolation(
            "the case reached and swallowed process launches: " + ", ".join(guard.reached)
        )
