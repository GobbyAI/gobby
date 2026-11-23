"""Run-local stub executables for the recorder daemon's isolated PATH.

A stub is a POSIX shell script written into the run's own ``path-bin``. It answers each argv it
is scripted for with fixed stdout, stderr and exit status, and appends every call it receives
to the run's stub call log, so a case can assert which commands the daemon ran. A stub never
shadows a tool the run links into ``path-bin`` or a binary the system PATH directories hold:
the stub must be the only match for its name.
"""

from __future__ import annotations

from collections.abc import Iterable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

STUB_LOG_NAME = "stub-calls.log"


class StubShadowError(ValueError):
    """A stub's name is already a run tool or a system binary, so the stub would not be alone."""


@dataclass(frozen=True)
class StubReply:
    """One scripted answer: ``argv`` (``None`` matches any argv), the output and the exit status."""

    argv: tuple[str, ...] | None
    stdout: str = ""
    stderr: str = ""
    exit_code: int = 0


@dataclass(frozen=True)
class StubExecutable:
    """A stub's name on PATH and its replies, tried in order; the first matching reply answers."""

    name: str
    replies: tuple[StubReply, ...]


def write_stubs(
    directory: Path,
    stubs: Sequence[StubExecutable],
    *,
    log: Path,
    reserved: Iterable[str] = (),
) -> tuple[Path, ...]:
    """Write each stub into ``directory`` and return the written paths.

    A name in ``reserved`` or found in the system PATH directories is refused with
    ``StubShadowError`` before any stub is written.
    """
    return ()


def read_stub_calls(log: Path) -> list[dict[str, Any]]:
    """Every call the stubs logged, in call order: ``{"name": <stub>, "argv": [<arg>, ...]}``."""
    return []
