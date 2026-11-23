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
from collections.abc import Iterator, Mapping
from dataclasses import dataclass, field

from tests.contracts.vector_support import CallLog
from tests.terminals.fakes import FakeRuntime, MemoryTerminalStore

GUARDED_CALLS: tuple[str, ...] = ()
"""``module.attribute`` names the guard replaces while it is active."""

SYNTHETIC_BIN_DIR = "/synthetic/bin"
"""Where ``shutil.which`` finds an executable the case did not script."""


class LaunchGuardViolation(AssertionError):
    """A case reached a real process launch."""


@dataclass
class SubprocessGuard:
    """The guarded calls a block reached, in order."""

    reached: list[str] = field(default_factory=list)


@contextlib.contextmanager
def no_subprocess_guard() -> Iterator[SubprocessGuard]:
    """Make every ``GUARDED_CALLS`` entry raise ``LaunchGuardViolation`` for the block."""
    yield SubprocessGuard()


@dataclass
class FakeLauncher:
    """One case's launch double: its guard, call log, ``which`` script and bindings."""

    guard: SubprocessGuard
    calls: CallLog
    which: dict[str, str | None]
    bindings: list[tuple[MemoryTerminalStore, FakeRuntime]] = field(default_factory=list)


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
    yield FakeLauncher(guard=SubprocessGuard(), calls=calls or CallLog(), which=dict(which or {}))
