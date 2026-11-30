"""Per-case seeds for pilot cases: a project, principals, a git history and a claim-flow team.

Seeds run after readiness and before the before-snapshots. Every id is derived from the case
name, so a case's project, session refs and agent-run ids are the same in every run; agent-run
ids also carry the run token, because managed role names derive from them and roles are
cluster-wide. Templates name principals by label and the send path resolves the placeholders.
"""

from __future__ import annotations

import json
import os
import re
import secrets
import uuid
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass, field
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.recorder_v3_files_seed import FILES_SEED_KIND, FilesSeedError, apply_files_seed
from tests.contracts.recorder_v3_redact import RUN_PLACEHOLDER
from tests.contracts.recorder_v3_support import E2E_MACHINE_ID

PILOT_NS = uuid.UUID("5d1e0c6a-2b47-4f0e-9a3c-7e1f2d4b6a80")
SEED_KINDS = frozenset(
    {"http", "sql", "project", "principal", "git", "team", "file", "symlink", FILES_SEED_KIND}
)
PRINCIPAL_KINDS = frozenset({"session", "agent_run", "tool", "maintenance"})
# Principal kinds whose seed also issues a login-capable managed execution through the product.
MANAGED_PRINCIPAL_KINDS = frozenset({"tool", "maintenance"})
# A seeded execution's lifetime: past any one case's send, inside the product's role lifetime cap.
EXECUTION_LIFETIME = timedelta(hours=1)
# Under the run home, where the daemon keeps its managed executions' bootstrap files.
EXECUTIONS_DIR = ("runtime", "managed-executions")
# An agent-run principal's status that completes its run and leaves its session live.
RUN_COMPLETED = "completed"
# The stored status of a run that completed.
RUN_COMPLETED_STATUS = "success"
# A principal of this kind is one more user row, beside the machine owner, with no session.
USER_KIND = "user"
_LABEL = re.compile(r"[a-z][a-z0-9_]*")
HOME_NAME = ".gobby-home"
_EPOCH = datetime(1970, 1, 1, tzinfo=UTC)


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
    # The project the principal's session belongs to: the case project unless a seed names another.
    project_id: str | None = None
    # The managed execution a tool or maintenance principal's seed issued, which its token names.
    execution_id: str | None = None


@dataclass(frozen=True)
class SeededCase:
    """What a case's seeds produced: its project, its checkout and its principals by label.

    ``projects`` holds the further projects a case seeds under an alias (``{"as": <alias>}``).
    ``secret_value`` is the value the case's ``@secret_value@`` placeholders send, generated
    for the run and registered before anything is sent. ``run_payloads`` holds, by principal
    label, the run-token payload the case's ``@run_payload:<label>@`` placeholders send.
    """

    project_id: str | None = None
    checkout: Path | None = None
    principals: Mapping[str, Principal] = field(default_factory=dict)
    projects: Mapping[str, str] = field(default_factory=dict)
    # The further users a case seeds (principal ``kind: "user"``): label to user id.
    users: Mapping[str, str] = field(default_factory=dict)
    secret_value: str | None = field(default=None, repr=False)
    run_payloads: Mapping[str, str] = field(default_factory=dict, repr=False)


def case_project_id(case_name: str) -> str:
    """The fixed project id of a case."""
    return str(uuid.uuid5(PILOT_NS, case_name))


def agent_run_id(case_name: str, label: str, *, run_token: str) -> str:
    """The canonical hyphenated run id of an agent-run principal."""
    return str(uuid.UUID(hex=run_token + uuid.uuid5(PILOT_NS, f"{case_name}/{label}").hex[8:]))


def managed_execution_id(case_name: str, label: str, *, run_token: str) -> str:
    """The execution id a tool or maintenance principal's seed issues; managed role names
    derive from it, so it carries the run token as an agent-run id does."""
    return agent_run_id(case_name, f"{label}/execution", run_token=run_token)


def apply_case_seeds(
    case: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    run_root: Path,
    run_token: str,
    machine_id: str = E2E_MACHINE_ID,
    histories: Mapping[str, Any] | None = None,
) -> SeededCase:
    """Apply the case's project, principal, git and team seeds in order, as the run's machine.

    ``histories`` are the startup's named git histories, which a git seed builds by name. Its
    files steps are written last, in order, and a case whose only per-case seed is a files step
    seeds no project.
    """
    with _bound_machine(machine_id):
        return _apply_case_seeds(
            case,
            database=database,
            run_root=run_root,
            run_token=run_token,
            histories=histories or {},
        )


def _apply_case_seeds(
    case: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    run_root: Path,
    run_token: str,
    histories: Mapping[str, Any],
) -> SeededCase:
    from tests.contracts.cli_send_policy import CHECKOUT_CWD, CHECKOUT_MARKER_MTIME, CWD_KEY
    from tests.contracts.recorder_v3_git import GitHistoryError, apply_git_seed

    name = str(case["name"])
    invocation = case.get("invocation")
    marker_mtime = (
        CHECKOUT_MARKER_MTIME
        if case.get("kind") == "cli"
        and isinstance(invocation, Mapping)
        and invocation.get(CWD_KEY) == CHECKOUT_CWD
        else None
    )
    project_id: str | None = None
    checkout: Path | None = None
    principals: dict[str, Principal] = {}
    others: dict[str, str] = {}
    users: dict[str, str] = {}
    file_steps: list[Any] = []
    for order, step in enumerate(case.get("seed", []) or []):
        if not isinstance(step, Mapping) or ("git" not in step and len(step) != 1):
            raise SeedError(f"{name}: seed step {order} is not one seed object")
        kind, body = ("git", step) if "git" in step else next(iter(step.items()))
        if kind not in SEED_KINDS:
            raise SeedError(f"{name}: unknown seed kind {kind!r}")
        if kind in ("http", "sql"):
            continue
        if kind == FILES_SEED_KIND:
            file_steps.append(body)
            continue
        if kind == "project" and isinstance(body, Mapping) and body.get("as"):
            alias = str(body["as"])
            others[alias], _ = _seed_project(
                f"{name}/{alias}", body, database=database, run_root=run_root
            )
            continue
        if project_id is None or checkout is None:
            seeded_body = body if kind == "project" else {}
            project_id, checkout = _seed_project(
                name, seeded_body, database=database, run_root=run_root, marker_mtime=marker_mtime
            )
            if kind == "project":
                continue
        if kind == "project":
            raise SeedError(f"{name}: a case seeds its project once")
        if kind == "principal" and isinstance(body, Mapping) and body.get("kind") == USER_KIND:
            label = str(body.get("label", ""))
            if label in principals or label in users:
                raise SeedError(f"{name}: principal label {label!r} is seeded twice")
            users[label] = _seed_user(name, label, database=database)
        elif kind == "principal":
            target = project_id
            if isinstance(body, Mapping) and body.get("project"):
                target = others.get(str(body["project"]), "")
                if not target:
                    raise SeedError(f"{name}: no seeded project {body['project']!r}")
            principal = _seed_principal(
                name,
                body,
                database=database,
                project_id=target,
                run_token=run_token,
                run_root=run_root,
            )
            if principal.label in users:
                raise SeedError(f"{name}: principal label {principal.label!r} is seeded twice")
            principals[principal.label] = principal
        elif kind == "git":
            try:
                apply_git_seed(body, checkout=checkout, run_root=run_root, histories=histories)
            except GitHistoryError as error:
                raise SeedError(f"{name}: {error}") from error
        elif kind in FILE_SEED_KINDS:
            try:
                apply_file_seed(kind, body, checkout=checkout)
            except SeedError as error:
                raise SeedError(f"{name}: {error}") from error
        else:
            from tests.contracts.recorder_v3_team import seed_team

            for principal in seed_team(
                name, body, database=database, project_id=project_id, run_token=run_token
            ):
                principals[principal.label] = principal
    for body in file_steps:
        try:
            apply_files_seed(
                body,
                files_home=run_root / HOME_NAME / "files",
                checkout=checkout,
                run_root=run_root,
                case_name=name,
            )
        except FilesSeedError as error:
            raise SeedError(str(error)) from error
    return SeededCase(
        project_id=project_id,
        checkout=checkout,
        principals=principals,
        projects=others,
        users=users,
    )


def user_id(case_name: str, label: str) -> str:
    """The fixed id of a seeded user."""
    return str(uuid.uuid5(PILOT_NS, f"{case_name}/{label}"))


def _seed_user(name: str, label: str, *, database: PostgresHubDatabase) -> str:
    """Write one more user, beside the machine owner, with a fixed id and a random password.

    The password is generated here and kept nowhere, the same way the owner's is.
    """
    from gobby.identity import hash_password

    if _LABEL.fullmatch(label) is None:
        raise SeedError(f"{name}: a user principal needs a [a-z][a-z0-9_]* label")
    identifier = user_id(name, label)
    with database.transaction() as connection:
        connection.execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)",
            (
                identifier,
                f"{identifier}@corpus.invalid",
                label,
                hash_password(secrets.token_urlsafe(32)),
            ),
        )
    return identifier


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
    name: str,
    body: Any,
    *,
    database: PostgresHubDatabase,
    run_root: Path,
    marker_mtime: str | None = None,
) -> tuple[str, Path]:
    from gobby.storage.project_checkouts import LocalProjectCheckoutManager
    from gobby.storage.projects import LocalProjectManager

    project_id = case_project_id(name)
    checkout = run_root / HOME_NAME / "projects" / name.replace("/", "-")
    _ensure_machine(database)
    marker: dict[str, Any] = {"id": project_id, "name": name.replace("/", "-")}
    policy = body.get("policy") if isinstance(body, Mapping) else None
    if policy:
        marker["task_protection_policy"] = dict(policy)
    if marker_mtime is None:
        path = checkout / ".gobby" / "project.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(marker), encoding="utf-8")
    else:
        apply_file_seed(
            "file",
            {
                "path": ".gobby/project.json",
                "text": json.dumps(marker, ensure_ascii=False, separators=(",", ":")),
                "mtime": marker_mtime,
            },
            checkout=checkout,
        )
    LocalProjectManager(database).create(
        str(marker["name"]), str(checkout), machine_id=_machine(), project_id=project_id
    )
    LocalProjectCheckoutManager(database).register(_machine(), project_id, str(checkout))
    return project_id, checkout


def fixed_session_id(case_name: str, label: str) -> str:
    """The session id a ``fixed_session`` principal is registered under."""
    return str(uuid.uuid5(PILOT_NS, f"{case_name}/{label}/session"))


def _insert_fixed_session(
    database: PostgresHubDatabase, *, name: str, label: str, source: str, project_id: str
) -> None:
    """Pre-insert the principal's session row under its fixed id, so ``register`` reuses it.

    A hook answer names its session's id in prose (the session banner, a lock label), where no
    pointer normalizer reaches; a fixed id keeps that prose equal in every run.
    """
    with database.transaction() as connection:
        connection.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)"
            " SELECT %s, %s, %s, %s, %s, 'active', COALESCE(MAX(seq_num), 0) + 1"
            " FROM sessions WHERE project_id = %s",
            (
                fixed_session_id(name, label),
                f"{name}/{label}",
                _machine(),
                source,
                project_id,
                project_id,
            ),
        )


def _seed_principal(
    name: str,
    body: Any,
    *,
    database: PostgresHubDatabase,
    project_id: str,
    run_token: str,
    run_root: Path,
) -> Principal:
    from gobby.storage.agents import LocalAgentRunManager
    from gobby.storage.sessions import SessionManager
    from gobby.workflows.state_manager import SessionVariableManager

    if not isinstance(body, Mapping) or body.get("kind") not in PRINCIPAL_KINDS:
        kinds = sorted(PRINCIPAL_KINDS | {USER_KIND})
        raise SeedError(f"{name}: a principal seed needs a kind of {kinds}")
    label = str(body.get("label", ""))
    source = str(body.get("source", "claude"))
    if body.get("fixed_session"):
        _insert_fixed_session(
            database, name=name, label=label, source=source, project_id=project_id
        )
    sessions = SessionManager(database)
    session = sessions.register(
        external_id=f"{name}/{label}",
        machine_id=_machine(),
        source=source,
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
    execution_id: str | None = None
    if body["kind"] in MANAGED_PRINCIPAL_KINDS:
        execution_id = _issue_execution(
            name,
            label,
            str(body["kind"]),
            database=database,
            session_id=session.id,
            project_id=project_id,
            execution_id=managed_execution_id(name, label, run_token=run_token),
            run_root=run_root,
        )
    status = body.get("status")
    if run_id is not None and status == RUN_COMPLETED:
        # One UPDATE ends the run and nothing else: the product's completion would also expire
        # the session, and a case on a finished run wants the run's refusal, not the session's.
        with database.transaction() as connection:
            ended = connection.execute(
                "UPDATE agent_runs SET status = %s, completed_at = now(), updated_at = now()"
                " WHERE id = %s RETURNING id",
                (RUN_COMPLETED_STATUS, run_id),
            ).fetchone()
        if ended is None:
            raise SeedError(f"{name}: the agent run of principal {label!r} was not completed")
    elif status and status != "active":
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
        project_id=project_id,
        execution_id=execution_id,
    )


def _issue_execution(
    name: str,
    label: str,
    kind: str,
    *,
    database: PostgresHubDatabase,
    session_id: str,
    project_id: str,
    execution_id: str,
    run_root: Path,
) -> str:
    """Issue the principal's managed execution through the product's credential manager.

    A tool execution is the tool-chat principal of the principal's session; a maintenance
    execution is the project's maintenance principal. Either binds a login-capable role, whose
    bootstrap file the manager writes where the run's daemon keeps its own.
    """
    from gobby.storage.managed_credential_types import (
        CredentialAuthorizationError,
        CredentialIssuanceError,
    )
    from gobby.storage.managed_credentials import ManagedCredentialManager

    manager = ManagedCredentialManager(
        database=database,
        machine_id=uuid.UUID(_machine()),
        runtime_root=run_root.joinpath(HOME_NAME, *EXECUTIONS_DIR),
    )
    execution = uuid.UUID(execution_id)
    expires_at = datetime.now(UTC) + EXECUTION_LIFETIME
    try:
        if kind == "tool":
            manager.issue(
                managed_execution_id=execution,
                owner_kind="tool_chat",
                session_id=uuid.UUID(session_id),
                agent_run_id=None,
                expires_at=expires_at,
            )
        else:
            manager.issue_maintenance(
                managed_execution_id=execution,
                project_id=uuid.UUID(project_id),
                expires_at=expires_at,
            )
    except (CredentialIssuanceError, CredentialAuthorizationError) as error:
        raise SeedError(
            f"{name}: the {kind} execution of principal {label!r} was not issued: {error}"
        ) from error
    return execution_id


# The run user's password, which the run generates and registers; a template commits only this.
RUN_PASSWORD_PLACEHOLDER = "@test_user_password@"
# The absolute root of the case's seeded checkout, which differs in every run.
CHECKOUT_PLACEHOLDER = "@checkout@"
# The case's run-generated secret value, registered before anything is sent.
SECRET_VALUE_PLACEHOLDER = "@secret_value@"
RUN_PAYLOAD_MARKER = "@run_payload:"
_PLACEHOLDER = re.compile(
    r"@(run_id|session_id|user_id|run_payload):([a-z][a-z0-9_]*)@|@fail_once_key@|"
    + re.escape(RUN_PASSWORD_PLACEHOLDER)
    + "|"
    + re.escape(CHECKOUT_PLACEHOLDER)
    + "|"
    + re.escape(SECRET_VALUE_PLACEHOLDER)
)
# A path form ends where the next character could not continue its last path component.
_PATH_END = r"(?![\w.-])"


def run_payload_labels(value: Any) -> tuple[str, ...]:
    """The principal labels the ``@run_payload:<label>@`` placeholders of ``value`` name."""
    labels = (
        match.group(2)
        for match in _PLACEHOLDER.finditer(json.dumps(value))
        if match.group(1) == "run_payload"
    )
    return tuple(dict.fromkeys(labels))


def resolve_placeholders(
    value: Any, *, seeded: SeededCase, case_name: str, password: str | None = None
) -> Any:
    """Resolve ``@run_id:<label>@``, ``@session_id:<label>@``, ``@user_id:<label>@``,
    ``@run_payload:<label>@`` (the payload of the principal's run token), ``@fail_once_key@``
    and ``@secret_value@`` (the case's run-generated secret value) in a copy.

    ``password`` is the run user's password, which ``RUN_PASSWORD_PLACEHOLDER`` resolves to.
    ``CHECKOUT_PLACEHOLDER`` resolves to the seeded checkout's root, and a case with no project
    seed for its checkout is refused.
    """

    def replace(match: re.Match[str]) -> str:
        if match.group(0) == "@fail_once_key@":
            return case_name
        if match.group(0) == SECRET_VALUE_PLACEHOLDER:
            if seeded.secret_value is None:
                raise SeedError(f"{case_name}: @secret_value@ has no run-generated value")
            return seeded.secret_value
        if match.group(0) == CHECKOUT_PLACEHOLDER:
            if seeded.checkout is None:
                raise SeedError(f"{case_name}: @checkout@ needs a project seed for its checkout")
            return str(seeded.checkout)
        if match.group(0) == RUN_PASSWORD_PLACEHOLDER:
            if not password:
                raise SeedError(f"{case_name}: the run has no user password to send")
            return password
        if match.group(1) == "user_id":
            user = seeded.users.get(match.group(2))
            if user is None:
                raise SeedError(f"{case_name}: no seeded user {match.group(2)!r}")
            return user
        if match.group(1) == "run_payload":
            payload = seeded.run_payloads.get(match.group(2))
            if payload is None:
                raise SeedError(f"{case_name}: no run-token payload for {match.group(2)!r}")
            return payload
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
            key: resolve_placeholders(item, seeded=seeded, case_name=case_name, password=password)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [
            resolve_placeholders(item, seeded=seeded, case_name=case_name, password=password)
            for item in value
        ]
    return value


# Seed kinds that write a file or a symlink into the case checkout with a fixed mtime.
FILE_SEED_KINDS = frozenset({"file", "symlink"})


def apply_file_seed(kind: str, body: Mapping[str, Any], *, checkout: Path) -> Path:
    """Write one ``file`` or ``symlink`` seed into ``checkout`` and return the path it wrote.

    A ``file`` body is ``{path, text, mtime}``; a ``symlink`` body is ``{path, target, mtime}``,
    whose ``target`` is written as given and must resolve inside the checkout. ``mtime`` is an
    aware ISO 8601 instant set on the written path itself (a symlink's own mtime, not its
    target's). A path outside the checkout, an absolute path, a target that escapes it, and a
    missing or naive mtime are refused with ``SeedError``.
    """
    if kind not in FILE_SEED_KINDS:
        raise SeedError(f"unknown file seed kind {kind!r}; known: {sorted(FILE_SEED_KINDS)}")
    if not isinstance(body, Mapping):
        raise SeedError(f"a {kind} seed body is an object")
    relative = str(body.get("path", ""))
    root = checkout.resolve()
    if not relative or Path(relative).is_absolute():
        raise SeedError(f"a {kind} seed path {relative!r} lies outside the checkout")
    target = checkout / relative
    if not _inside(root / relative, root):
        raise SeedError(f"a {kind} seed path {relative!r} lies outside the checkout")
    instant = _seed_mtime(kind, body.get("mtime"))
    if kind == "symlink":
        link_target = str(body.get("target", ""))
        if not link_target or not _inside((root / relative).parent / link_target, root):
            raise SeedError(f"a symlink seed target {link_target!r} lies outside the checkout")
        target.parent.mkdir(parents=True, exist_ok=True)
        target.symlink_to(link_target)
    else:
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(str(body.get("text", "")), encoding="utf-8")
    # Exact integer nanoseconds from the epoch; float timestamp() truncation is wrong before 1970.
    since = instant - _EPOCH
    nanos = (since.days * 86_400 + since.seconds) * 1_000_000_000 + since.microseconds * 1_000
    os.utime(target, ns=(nanos, nanos), follow_symlinks=False)
    return target


def _inside(path: Path, root: Path) -> bool:
    """Whether ``path``, with ``..`` folded lexically, lies under ``root``."""
    return Path(os.path.normpath(path)).is_relative_to(root)


def _seed_mtime(kind: str, value: Any) -> datetime:
    """The aware instant a file seed sets as its mtime."""
    if not isinstance(value, str) or not value:
        raise SeedError(f"a {kind} seed needs an mtime")
    try:
        instant = datetime.fromisoformat(value)
    except ValueError as error:
        raise SeedError(f"a {kind} seed mtime {value!r} is not ISO 8601") from error
    if instant.tzinfo is None or instant.utcoffset() is None:
        raise SeedError(f"a {kind} seed mtime {value!r} is naive")
    return instant


def response_paths_as_placeholders(value: Any, *, seeded: SeededCase, run_root: Path) -> Any:
    """Return a copy of a recorded answer with the run's own paths written as placeholders.

    The seeded checkout's root becomes ``CHECKOUT_PLACEHOLDER`` and the run root becomes the
    run placeholder, longest first, in the given and the symlink-resolved form of each.
    """
    forms: dict[str, str] = {}
    roots = ((run_root, RUN_PLACEHOLDER), (seeded.checkout, CHECKOUT_PLACEHOLDER))
    for root, placeholder in roots:
        if root is not None:
            for form in (str(root), os.path.realpath(root)):
                forms[form] = placeholder
    ordered = sorted(forms, key=len, reverse=True)
    pattern = re.compile("(?:" + "|".join(map(re.escape, ordered)) + ")" + _PATH_END)

    def rewrite(node: Any) -> Any:
        if isinstance(node, str):
            return pattern.sub(lambda match: forms[match.group(0)], node)
        if isinstance(node, Mapping):
            return {key: rewrite(item) for key, item in node.items()}
        if isinstance(node, list):
            return [rewrite(item) for item in node]
        return node

    return rewrite(value)
