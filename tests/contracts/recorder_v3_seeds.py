"""Per-case seeds for pilot cases: a project, principals, a git history and a claim-flow team.

Seeds run after readiness and before the before-snapshots. Every id is derived from the case
name, so a case's project, session refs and agent-run ids are the same in every run; agent-run
ids also carry the run token, because managed role names derive from them and roles are
cluster-wide. Templates name principals by label and the send path resolves the placeholders.
"""

from __future__ import annotations

import uuid
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase

PILOT_NS = uuid.UUID("5d1e0c6a-2b47-4f0e-9a3c-7e1f2d4b6a80")
SEED_KINDS = frozenset({"http", "sql", "project", "principal", "git", "team"})


class SeedError(ValueError):
    """A seed step is unknown or cannot be applied."""


@dataclass(frozen=True)
class Principal:
    """One seeded principal of a case."""

    label: str
    kind: str
    session_id: str
    session_ref: str
    run_id: str | None = None


@dataclass(frozen=True)
class SeededCase:
    """What a case's seeds produced: its project, its checkout and its principals by label."""

    project_id: str | None = None
    checkout: Path | None = None
    principals: Mapping[str, Principal] = field(default_factory=dict)


def case_project_id(case_name: str) -> str:
    """The fixed project id of a case."""
    return ""


def agent_run_id(case_name: str, label: str, *, run_token: str) -> str:
    """The canonical hyphenated run id of an agent-run principal."""
    return ""


def apply_case_seeds(
    case: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    run_root: Path,
    run_token: str,
) -> SeededCase:
    """Apply the case's project, principal, git and team seeds in order."""
    return SeededCase()


def resolve_placeholders(value: Any, *, seeded: SeededCase, case_name: str) -> Any:
    """Resolve ``@run_id:<label>@``, ``@session_id:<label>@`` and ``@fail_once_key@`` in a copy."""
    return value
