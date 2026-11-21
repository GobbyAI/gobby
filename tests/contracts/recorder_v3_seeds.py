"""Per-case seeds for pilot cases: a project, principals, a git history and a claim-flow team.

Seeds run after readiness and before the before-snapshots. Every id is derived from the case
name, so a case's project, session refs and agent-run ids are the same in every run; agent-run
ids also carry the run token, because managed role names derive from them and roles are
cluster-wide. Templates name principals by label and the send path resolves the placeholders.
"""

from __future__ import annotations

import json
import re
import secrets
import uuid
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.recorder_v3_support import E2E_MACHINE_ID

PILOT_NS = uuid.UUID("5d1e0c6a-2b47-4f0e-9a3c-7e1f2d4b6a80")
SEED_KINDS = frozenset({"http", "sql", "project", "principal", "git", "team"})
PRINCIPAL_KINDS = frozenset({"session", "agent_run"})
HOME_NAME = ".gobby-home"


def _machine() -> str:
    """The machine the seeds are bound to, which owns the rows a seed writes."""
    from gobby.utils import machine_id as module

    machine = module._cached_machine_id
    if not machine:
        raise SeedError("seeds run only inside a bound run machine")
    return machine


@contextmanager
def _bound_machine(machine: str) -> Iterator[None]:
    """Make ``machine`` the process's machine id while seeds run, without reading any home.

    The storage managers resolve the local machine through the process's machine-id cache; with
    the cache set, no machine-id file under any Gobby home is read or created.
    """
    from gobby.utils import machine_id as module

    with module._cache_lock:
        previous = module._cached_machine_id
        module._cached_machine_id = machine
    try:
        yield
    finally:
        with module._cache_lock:
            module._cached_machine_id = previous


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
    return str(uuid.uuid5(PILOT_NS, case_name))


def agent_run_id(case_name: str, label: str, *, run_token: str) -> str:
    """The canonical hyphenated run id of an agent-run principal."""
    return str(uuid.UUID(hex=run_token + uuid.uuid5(PILOT_NS, f"{case_name}/{label}").hex[8:]))


def apply_case_seeds(
    case: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    run_root: Path,
    run_token: str,
    machine_id: str = E2E_MACHINE_ID,
) -> SeededCase:
    """Apply the case's project, principal, git and team seeds in order, as the run's machine."""
    with _bound_machine(machine_id):
        return _apply_case_seeds(case, database=database, run_root=run_root, run_token=run_token)


def _apply_case_seeds(
    case: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    run_root: Path,
    run_token: str,
) -> SeededCase:
    name = str(case["name"])
    project_id: str | None = None
    checkout: Path | None = None
    principals: dict[str, Principal] = {}
    for order, step in enumerate(case.get("seed", []) or []):
        if not isinstance(step, Mapping) or ("git" not in step and len(step) != 1):
            raise SeedError(f"{name}: seed step {order} is not one seed object")
        kind, body = ("git", step) if "git" in step else next(iter(step.items()))
        if kind not in SEED_KINDS:
            raise SeedError(f"{name}: unknown seed kind {kind!r}")
        if kind in ("http", "sql"):
            continue
        if kind == "project":
            project_id, checkout = _seed_project(name, body, database=database, run_root=run_root)
        elif kind == "principal":
            if project_id is None:
                project_id, checkout = _seed_project(name, {}, database=database, run_root=run_root)
            principal = _seed_principal(
                name, body, database=database, project_id=project_id, run_token=run_token
            )
            principals[principal.label] = principal
        else:
            raise SeedError(f"{name}: the {kind} seed is applied by the family that declares it")
    return SeededCase(project_id=project_id, checkout=checkout, principals=principals)


def _ensure_machine(database: PostgresHubDatabase) -> None:
    """Insert the seeding machine and its owner when the run database lacks them."""
    from gobby.identity import hash_password
    from tests.fixtures.postgres import TEST_USER_EMAIL, TEST_USER_ID, TEST_USER_NAME

    with database.transaction() as connection:
        connection.execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)"
            " ON CONFLICT (id) DO NOTHING",
            (
                TEST_USER_ID,
                TEST_USER_EMAIL,
                TEST_USER_NAME,
                hash_password(secrets.token_urlsafe(32)),
            ),
        )
        connection.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES (%s, %s) ON CONFLICT (id) DO NOTHING",
            (_machine(), TEST_USER_ID),
        )


def _seed_project(
    name: str, body: Any, *, database: PostgresHubDatabase, run_root: Path
) -> tuple[str, Path]:
    from gobby.storage.project_checkouts import LocalProjectCheckoutManager
    from gobby.storage.projects import LocalProjectManager

    project_id = case_project_id(name)
    checkout = run_root / HOME_NAME / "projects" / name
    _ensure_machine(database)
    (checkout / ".gobby").mkdir(parents=True, exist_ok=True)
    marker: dict[str, Any] = {"id": project_id, "name": name}
    policy = body.get("policy") if isinstance(body, Mapping) else None
    if policy:
        marker["task_protection_policy"] = dict(policy)
    (checkout / ".gobby" / "project.json").write_text(json.dumps(marker), encoding="utf-8")
    LocalProjectManager(database).create(
        name, str(checkout), machine_id=_machine(), project_id=project_id
    )
    LocalProjectCheckoutManager(database).register(_machine(), project_id, str(checkout))
    return project_id, checkout


def _seed_principal(
    name: str,
    body: Any,
    *,
    database: PostgresHubDatabase,
    project_id: str,
    run_token: str,
) -> Principal:
    from gobby.storage.agents import LocalAgentRunManager
    from gobby.storage.sessions import SessionManager
    from gobby.workflows.state_manager import SessionVariableManager

    if not isinstance(body, Mapping) or body.get("kind") not in PRINCIPAL_KINDS:
        raise SeedError(f"{name}: a principal seed needs a kind of {sorted(PRINCIPAL_KINDS)}")
    label = str(body.get("label", ""))
    sessions = SessionManager(database)
    session = sessions.register(
        external_id=f"{name}/{label}",
        machine_id=_machine(),
        source="claude",
        project_id=project_id,
    )
    variables = {"_agent_type": str(body.get("agent", "agent")), **dict(body.get("variables", {}))}
    SessionVariableManager(database).merge_variables(session.id, variables)
    run_id: str | None = None
    if body["kind"] == "agent_run":
        run_id = agent_run_id(name, label, run_token=run_token)
        runs = LocalAgentRunManager(database)
        runs.create(
            parent_session_id=session.id,
            provider="claude",
            prompt="synthetic",
            child_session_id=session.id,
            run_id=run_id,
            machine_id=_machine(),
        )
        runs.start(run_id)
        if body.get("reverse_link", True):
            sessions.update_terminal_pickup_metadata(session.id, agent_run_id=run_id)
    status = body.get("status")
    if status and status != "active":
        with database.transaction() as connection:
            connection.execute(
                "UPDATE sessions SET status = %s WHERE id = %s", (status, session.id)
            )
    return Principal(
        label=label,
        kind=str(body["kind"]),
        session_id=session.id,
        session_ref=f"#{session.seq_num}",
        run_id=run_id,
    )


_PLACEHOLDER = re.compile(r"@(run_id|session_id):([a-z][a-z0-9_]*)@|@fail_once_key@")


def resolve_placeholders(value: Any, *, seeded: SeededCase, case_name: str) -> Any:
    """Resolve ``@run_id:<label>@``, ``@session_id:<label>@`` and ``@fail_once_key@`` in a copy."""

    def replace(match: re.Match[str]) -> str:
        if match.group(0) == "@fail_once_key@":
            return case_name
        principal = seeded.principals.get(match.group(2))
        if principal is None:
            raise SeedError(f"{case_name}: no seeded principal {match.group(2)!r}")
        found = principal.run_id if match.group(1) == "run_id" else principal.session_id
        if found is None:
            raise SeedError(f"{case_name}: principal {match.group(2)!r} has no run id")
        return found

    if isinstance(value, str):
        return _PLACEHOLDER.sub(replace, value)
    if isinstance(value, Mapping):
        return {
            key: resolve_placeholders(item, seeded=seeded, case_name=case_name)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [resolve_placeholders(item, seeded=seeded, case_name=case_name) for item in value]
    return value
