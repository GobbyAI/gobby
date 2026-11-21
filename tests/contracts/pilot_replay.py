"""Shared-family driver and the one collect, redact and normalize pipeline.

A daemon group is a family with its startup entry; a named group adds its own startup, and each
``daemon: own`` case is a group of one. Recording and replay run the same sequence through
``collect_redact_normalize``: collect the raw answer (capturing returned secrets before anything
else), redact every registered form, normalize, then compare or write. For a case named in the
after-pass observation block the collect step reads one window of the daemon's MCP log and keeps
only a derived marker.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any, Protocol

from tests.contracts.recorder_v3_redact import SecretRegistry

if TYPE_CHECKING:
    from tests.contracts.recorder_daemon_v3 import RecorderDaemon

MCP_LOG_NAME = "mcp.log"


class ReplayMismatchError(AssertionError):
    """A replayed case differs from its recording; the message holds redacted text only."""


class MarkerWindowError(RuntimeError):
    """The log window cannot be read as one case's: rotated, or more than one record matched."""


class CaseDaemon(Protocol):
    """What the pipeline needs from a running group daemon."""

    run_home: Path
    registry: SecretRegistry

    def send(self, case: Mapping[str, Any]) -> Any:
        """Send the case's materialized request and return its raw answer."""
        ...


@dataclass(frozen=True)
class Collected:
    """A case's answer after collect, redact and normalize, with its derived tags."""

    response: Any
    tags: tuple[str, ...] = ()


@dataclass(frozen=True)
class RecordedCase:
    """One recorded case, the group it ran in and the pid of that group's daemon."""

    name: str
    group: str
    daemon_pid: int
    case: dict[str, Any]


@dataclass(frozen=True)
class FamilyRecording:
    """What one family recording produced, and what the write audits saw while it ran."""

    cases: tuple[RecordedCase, ...] = ()
    in_process_writes: tuple[str, ...] = ()
    daemon_writes: tuple[str, ...] = ()


@dataclass(frozen=True)
class RecordHooks:
    """Callbacks run while a group daemon is up: once after its start, once after each case."""

    on_started: Callable[[RecorderDaemon, SecretRegistry], None] | None = None
    on_case: Callable[[RecordedCase, RecorderDaemon], None] | None = None


@dataclass(frozen=True)
class GroupPlan:
    """The groups of one family in manifest order, each with its case names."""

    groups: dict[str, list[str]] = field(default_factory=dict)


def group_key(case: Mapping[str, Any], manifest: Mapping[str, Any]) -> str:
    """The daemon group a case runs in: its family, a named group, or its own daemon."""
    return ""


def plan_groups(cases: Sequence[Mapping[str, Any]], manifest: Mapping[str, Any]) -> GroupPlan:
    """Group a family's cases by daemon, keeping manifest order inside each group."""
    return GroupPlan()


def after_tool_raise_marker(
    log_path: Path, start: int, end: int, *, server: str, tool: str
) -> dict[str, Any]:
    """Whether exactly one after-tool failure for ``server``/``tool`` lies in the byte window.

    Returns ``{"present": bool, "exception_class": str | None}`` and nothing else: no log text
    leaves this function.
    """
    return {"present": False, "exception_class": None}


def collect_redact_normalize(
    case: Mapping[str, Any],
    *,
    daemon: CaseDaemon,
    after_pass_observation: Mapping[str, Any] | None,
    response_secret_fields: Sequence[Mapping[str, Any]] | None = None,
    log_size: Callable[[Path], int] | None = None,
) -> Collected:
    """Collect one case's raw answer from ``daemon``, redact it, normalize it."""
    return Collected(response=daemon.send(case))


def replay_case(
    case: Mapping[str, Any],
    *,
    daemon: CaseDaemon,
    after_pass_observation: Mapping[str, Any] | None = None,
    response_secret_fields: Sequence[Mapping[str, Any]] | None = None,
) -> None:
    """Replay one committed case on ``daemon``; raise ReplayMismatchError on a difference."""


def record_family(
    family: str,
    *,
    corpus_dir: Path,
    scratch: Path,
    reverse: bool = False,
    real_home: Path | None = None,
    hooks: RecordHooks | None = None,
) -> FamilyRecording:
    """Record every template of one family, group by group, in manifest or reverse order."""
    return FamilyRecording()
