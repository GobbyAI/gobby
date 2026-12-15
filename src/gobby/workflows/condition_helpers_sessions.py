"""Session-scope condition helpers bound to the rule engine's session manager."""

from __future__ import annotations

from collections.abc import Callable, Mapping
from pathlib import Path
from typing import TYPE_CHECKING, Any, NamedTuple

from gobby.hooks._path_scope import resolve_tool_path
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.definitions.agents import AgentDefinitionManager, lock_agent_definition_name
from gobby.storage.session_resolution import is_session_uuid
from gobby.storage.terminals import TerminalManager
from gobby.terminals.actor_scope import SESSION_ACTOR_PREFIX, ActorScopeError, resolve_actor_scope
from gobby.terminals.composer_ledger import read_composer
from gobby.terminals.session_pane import bound_pane_tab_id
from gobby.workflows.agent_models import AgentDefinitionBody
from gobby.workflows.agent_resolver import (
    AgentResolutionError,
    is_operator_session,
    resolve_agent,
    resolve_agent_with_row,
    session_declared_paths_cover,
    session_has_capability,
    session_has_capability_or_operator,
)
from gobby.workflows.condition_helpers_paths import (
    agent_workspace_write_violation,
    workspace_contains,
)
from gobby.workflows.state_manager import SessionVariableManager
from gobby.workflows.workspace_read_targets import (
    _placeholder_folder,
    _workspace_read_boundary,
    tool_read_targets,
)

if TYPE_CHECKING:
    from gobby.storage.hub.protocol import Transaction
    from gobby.storage.session_models import Session
    from gobby.storage.sessions import SessionManager
    from gobby.storage.workspaces import WorkspaceManager


def session_refs_equal(
    session_manager: SessionManager | None, caller_ref: Any, left_ref: Any, right_ref: Any
) -> bool:
    """Compare session identities, resolving local refs in the caller's project."""
    if session_manager is None:
        raise RuntimeError("session reference comparison needs a session manager")
    if any(not isinstance(ref, str) or not ref for ref in (caller_ref, left_ref, right_ref)):
        return False
    try:
        caller_id = session_manager.resolve_session_reference(caller_ref)
        caller = session_manager.get(caller_id)
        if caller is None:
            return False
        left_id = session_manager.resolve_session_reference(left_ref, caller.project_id)
        right_id = session_manager.resolve_session_reference(right_ref, caller.project_id)
    except ValueError:
        return False
    return left_id == right_id


def session_composer_state(
    session_manager: SessionManager | None, caller_ref: Any, target_ref: Any
) -> str:
    """The keystroke ledger's reading of a target session's composer.

    ``empty``, ``draft``, ``held`` or ``unknown`` as the ledger reports it, and ``none``
    when the target has no live terminal. The target resolves in the caller's project,
    as the terminal tools resolve it. A missing or unresolvable caller or target also
    reads ``none``: the tool refuses each with its own error. Any other failure raises,
    and a raising block condition fails closed.
    """
    if session_manager is None:
        raise RuntimeError("composer state needs a session manager")
    if any(not isinstance(ref, str) or not ref for ref in (caller_ref, target_ref)):
        return "none"
    try:
        caller = session_manager.get(session_manager.resolve_session_reference(caller_ref))
        if caller is None:
            return "none"
        target_id = session_manager.resolve_session_reference(target_ref, caller.project_id)
    except ValueError:
        return "none"
    terminal = TerminalManager(session_manager.db).resolve_live_for_session_id(target_id)
    if terminal is None:
        return "none"
    return read_composer(terminal.id).state


def send_keys_target_in_scope(
    session_manager: SessionManager | None, caller_ref: Any, target_ref: Any
) -> bool:
    """False only when a resolvable caller provably cannot reach a terminal tool's target.

    It scopes ``send_keys`` and ``capture_output``. The caller and target resolve
    exactly as ``send_keys`` resolves them, and the decision is ``ActorScope.admits``:
    the caller's own session, its project, and its agent tree in either direction.
    A missing or unresolvable caller, and an unresolvable target, pass here.
    ``send_keys`` refuses each with its own error. A spawned agent's calls are
    scoped like any other caller's. The active definition's capabilities decide
    whether it may use these tools at all. For ``capture_output``, a request with
    no caller is the operator's, and the target lookup takes a session UUID, which
    resolves here by primary key. Any other failure raises, and a raising block
    condition fails closed.
    """
    if session_manager is None:
        raise RuntimeError("send_keys target scope needs a session manager")
    if not isinstance(caller_ref, str) or not caller_ref:
        return True
    if not isinstance(target_ref, str) or not target_ref:
        return True
    try:
        scope = resolve_actor_scope(
            session_manager, f"{SESSION_ACTOR_PREFIX}{caller_ref}", allow_autonomous=True
        )
    except ActorScopeError:
        return True
    caller = scope.caller
    if caller is None:
        return True
    try:
        target_id = session_manager.resolve_session_reference(target_ref, caller.project_id)
    except ValueError:
        return True
    target = session_manager.get(target_id)
    if target is None:
        return True
    return scope.admits(project_id=target.project_id, session_id=target_id)


def send_message_target_allowed(
    session_manager: SessionManager | None, caller_ref: Any, agent_type: Any, target: Any
) -> bool:
    """Whether the caller's agent definition admits this send_message target mode.

    A session that is not a spawned agent may use every mode. A spawned agent may
    use only the modes in its definition's ``send_message_targets``; an omitted
    target is ``parent``. An unknown caller or definition raises, and a raising
    block condition fails closed.
    """
    if session_manager is None:
        raise RuntimeError("send_message target modes need a session manager")
    if not isinstance(caller_ref, str) or not caller_ref:
        raise ValueError("send_message caller is unknown")
    caller = session_manager.get(session_manager.resolve_session_reference(caller_ref))
    if caller is None:
        raise ValueError(f"send_message caller {caller_ref} is not registered")
    if not caller.agent_run_id and caller.agent_depth == 0:
        return True
    if not isinstance(agent_type, str) or not agent_type:
        raise ValueError(f"spawned session {caller.id} has no agent definition")
    row = AgentDefinitionManager(session_manager.db).get_by_name(agent_type, caller.project_id)
    if row is None:
        raise ValueError(f"agent definition {agent_type} is not registered")
    body = AgentDefinitionBody.model_validate({"name": row.name, **row.definition_json})
    return (target or "parent") in body.send_message_targets


# spawn_agent walks at most this many fallback_agent hops (spawn_agent/_factory.py).
_FALLBACK_CHAIN_MAX_HOPS = 5


def _fallback_chain(target: str, db: Any, project_id: str | None) -> list[str]:
    """``target`` and every fallback agent spawn_agent may start in its place.

    A chain longer than the hop bound raises: an unwalked hop cannot be checked, so the
    launch fails closed instead of admitting the names it did walk.
    """
    chain = [target]
    body = resolve_agent(target, db, project_id=project_id)
    for _ in range(_FALLBACK_CHAIN_MAX_HOPS):
        candidate = None if body is None else body.fallback_agent
        if not candidate or candidate in chain:
            break
        body = resolve_agent(candidate, db, project_id=project_id)
        if body is None:
            break
        chain.append(candidate)
    candidate = None if body is None else body.fallback_agent
    if candidate and candidate not in chain:
        raise ValueError(
            f"spawn fallback chain of {target!r} exceeds {_FALLBACK_CHAIN_MAX_HOPS} hops"
        )
    return chain


# A launcher walk crosses at most this many pipeline sessions (the agent depth limit).
_PIPELINE_LAUNCHER_MAX_HOPS = 5


def spawn_authority_session(session_manager: SessionManager, caller_ref: Any) -> str:
    """The session whose spawn authority ``caller_ref`` exercises.

    A pipeline executor session acts for whoever launched it, so it resolves to its
    first non-pipeline ancestor. Any other session is its own authority. A missing
    parent, a cycle or a chain past the depth limit raises, failing closed.
    """
    if not isinstance(caller_ref, str) or not caller_ref:
        raise ValueError("spawn scope needs the caller session")
    session_id = session_manager.resolve_session_reference(caller_ref)
    crossed: set[str] = set()
    for _ in range(_PIPELINE_LAUNCHER_MAX_HOPS + 1):
        session = session_manager.get(session_id)
        if session is None:
            raise ValueError(f"Caller session {session_id} not found")
        if session.source != "pipeline" or session.agent_run_id is not None:
            return session.id
        if session.id in crossed:
            raise ValueError(f"Pipeline session {session.id} is in a launcher cycle")
        crossed.add(session.id)
        if not session.parent_session_id:
            raise ValueError(f"Pipeline session {session.id} has no launching session")
        session_id = session.parent_session_id
    raise ValueError(f"Pipeline launcher chain from {caller_ref} exceeds the depth limit")


def _spawn_caller(session_manager: SessionManager, caller_ref: Any) -> tuple[Session, str | None]:
    """The verified caller session and its agent run's definition name, None for a root.

    A root session has no agent run and depth 0. A spawned caller's name comes from
    its agent run record, never from a caller-supplied parent. A run-less session
    below the root, a missing run, or a run that names no definition raises.
    """
    if not isinstance(caller_ref, str) or not caller_ref:
        raise ValueError("spawn scope needs the caller session")
    caller = session_manager.get(session_manager.resolve_session_reference(caller_ref))
    if caller is None:
        raise ValueError(f"Caller session {caller_ref} not found")
    if caller.agent_run_id is None and caller.agent_depth == 0:
        return caller, None
    if caller.agent_run_id is None:
        raise ValueError(f"Spawned session {caller.id} has no agent run")
    run = LocalAgentRunManager(session_manager.db).get(caller.agent_run_id)
    if run is None or not run.agent_name:
        raise ValueError(f"Agent run {caller.agent_run_id} names no agent definition")
    if run.child_session_id != caller.id:
        raise ValueError(f"Agent run {caller.agent_run_id} does not belong to caller {caller.id}")
    return caller, run.agent_name


def own_seat_resume(
    session_manager: SessionManager, caller_ref: Any, agent: Any, resume_session_id: Any
) -> bool:
    """Whether the caller is a team manager resuming a seat of its own team.

    Admission and placement both decide through this check, so an autonomous caller
    passes placement only where admission already allowed the same resume. A caller
    that does not resolve is not an own-seat resume; the actor scope still refuses it.
    """
    try:
        caller, agent_name = _spawn_caller(session_manager, caller_ref)
        return _manager_resumes_own_seat(
            session_manager, caller, agent_name, agent, resume_session_id
        )
    except (ValueError, AgentResolutionError):
        return False


def spawner_tab(
    session_manager: SessionManager,
    workspaces: WorkspaceManager,
    caller_ref: Any,
    agent: Any,
    fence: Transaction | None = None,
) -> str | None:
    """The tab a spawned caller may place ``agent`` into: the one holding its own pane.

    The caller must be a spawned session whose running run is bound to it, and its
    enabled installed definition must list ``agent`` among its spawnable agents. Only a
    terminal bound to the caller proves its pane. Anything else answers None.

    With ``fence``, the rows that decide the answer are locked in that transaction first,
    so the answer holds until it commits: a concurrent change either commits before the
    locks, and is read, or waits for the fence.
    """
    if not isinstance(agent, str) or not agent:
        return None
    locked: _LockedAuthority | None = None
    try:
        caller, agent_name = _spawn_caller(session_manager, caller_ref)
        if fence is not None:
            locked = _lock_spawn_authority(fence, caller.id)
            caller, agent_name = _spawn_caller(session_manager, caller_ref)
            if (locked.run_id, locked.agent_name, locked.project_id) != (
                caller.agent_run_id,
                agent_name,
                caller.project_id,
            ):
                return None
    except (ValueError, AgentResolutionError):
        return None
    definition = _running_definition(session_manager, caller, agent_name)
    if definition is None or not definition.may_spawn(agent):
        return None
    return bound_pane_tab_id(
        workspaces, caller, among=locked.pane_bindings if locked is not None else None
    )


class _LockedAuthority(NamedTuple):
    """What a spawned caller's admission reads, as its share-locked rows hold it."""

    run_id: str | None
    agent_name: str | None
    project_id: str | None
    pane_bindings: frozenset[tuple[str, str]]


def _lock_spawn_authority(fence: Transaction, session_id: str) -> _LockedAuthority:
    """Share-lock the rows a spawned caller's admission reads, for the rest of ``fence``.

    In order: the caller's session row, the run it binds, the guard on the run's
    definition name and that name's live project and global rows, the caller's
    terminals, then the panes holding them. The definition row is the whole grant: its
    body names the spawnable agents and no parent row is read. Answers the run, name,
    project and the (terminal id, pane id) bindings as the locked rows hold them. A
    terminal with no pane at the lock point has no locked binding, so it is never one.
    """
    session = fence.execute(
        "SELECT agent_run_id, project_id FROM sessions WHERE id = %s FOR SHARE", (session_id,)
    ).fetchone()
    run_id = str(session["agent_run_id"]) if session and session["agent_run_id"] else None
    project_id = str(session["project_id"]) if session and session["project_id"] else None
    run = (
        fence.execute(
            "SELECT agent_name FROM agent_runs WHERE id = %s FOR SHARE", (run_id,)
        ).fetchone()
        if run_id
        else None
    )
    agent_name = str(run["agent_name"]) if run and run["agent_name"] else None
    if agent_name is not None:
        lock_agent_definition_name(fence, agent_name, shared=True)
        fence.execute(
            "SELECT id FROM agent_definitions WHERE name = %s AND deleted_at IS NULL"
            " AND (project_id = %s OR project_id IS NULL) FOR SHARE",
            (agent_name, project_id),
        ).fetchall()
    terminals = fence.execute(
        "SELECT id FROM terminals WHERE session_id = %s FOR SHARE", (session_id,)
    ).fetchall()
    terminal_ids = {str(row["id"]) for row in terminals}
    # A terminal holds at most one pane, so moving its binding updates this row first.
    panes = fence.execute(
        "SELECT pane.id, pane.terminal_id FROM workspace_panes pane JOIN terminals terminal"
        " ON terminal.id = pane.terminal_id WHERE terminal.session_id = %s"
        " FOR SHARE OF pane",
        (session_id,),
    ).fetchall()
    return _LockedAuthority(
        run_id,
        agent_name,
        project_id,
        # A terminal bound to the session after its lock is never one of the bindings.
        frozenset(
            (str(row["terminal_id"]), str(row["id"]))
            for row in panes
            if str(row["terminal_id"]) in terminal_ids
        ),
    )


def _running_team_manager_definition(
    session_manager: SessionManager, caller: Session, agent_name: str | None
) -> AgentDefinitionBody | None:
    """The caller's enabled team manager definition, if bound to its running run.

    The definition must set the ``team_manager`` variable, so a session variable alone
    never grants it. The caller's running run must be bound to the caller.
    """
    definition = _running_definition(session_manager, caller, agent_name)
    if definition is None or definition.workflows.variables.get("team_manager") is not True:
        return None
    return definition


def _running_definition(
    session_manager: SessionManager, caller: Session, agent_name: str | None
) -> AgentDefinitionBody | None:
    """The caller's enabled installed definition, if its running run is bound to the caller."""
    if agent_name is None:
        return None
    found = resolve_agent_with_row(agent_name, session_manager.db, project_id=caller.project_id)
    if found is None or not found[1].enabled:
        return None
    run = (
        LocalAgentRunManager(session_manager.db).get(caller.agent_run_id)
        if caller.agent_run_id
        else None
    )
    if run is None or run.status != "running" or run.child_session_id != caller.id:
        return None
    return found[0]


def _manager_resumes_own_seat(
    session_manager: SessionManager,
    caller: Session,
    agent_name: str | None,
    agent: Any,
    resume_session_id: Any,
) -> bool:
    """Whether a running team manager resumes a seat of its own team as the seat's type.

    The caller's enabled installed definition must set the ``team_manager`` variable,
    so a session variable alone never grants it. The caller's running run must be
    bound to the caller, and the seat's run to the seat. The definition must list
    the seat in resumable_team_agents. It must share the caller's project and machine, launched
    by a runbook of the caller's admitted team. The resume must name the seat's stored
    type, so a resume cannot re-type it. A fresh spawn has no resume reference.
    """
    from gobby.agents.team_lifecycle import seat_team
    from gobby.workflows.state_manager import SessionVariableManager

    if not isinstance(resume_session_id, str) or not resume_session_id:
        return False
    definition = _running_team_manager_definition(session_manager, caller, agent_name)
    if definition is None:
        return False
    runs = LocalAgentRunManager(session_manager.db)
    team = seat_team(session_manager.db, caller.id)
    if team is None:
        return False
    seat = session_manager.get(
        session_manager.resolve_session_reference(resume_session_id, caller.project_id)
    )
    if seat is None or seat.project_id != caller.project_id or seat.machine_id != caller.machine_id:
        return False
    seat_type = (
        SessionVariableManager(session_manager.db)
        .get_variable_subset(seat.id, ("_agent_type",))
        .get("_agent_type")
    )
    if seat_type not in definition.resumable_team_agents or agent != seat_type:
        return False
    seat_run = runs.get(seat.agent_run_id) if seat.agent_run_id else None
    if seat_run is None or seat_run.child_session_id != seat.id:
        return False
    seat_binding = seat_team(session_manager.db, seat.id)
    return seat_binding is not None and (
        seat_binding.team_id == team.team_id or seat_binding.parent_team_id == team.team_id
    )


def spawn_target_allowed(
    session_manager: SessionManager | None,
    caller_ref: Any,
    tool_name: Any,
    agent: Any,
    resume_session_id: Any = None,
    *,
    target_project_id: str | None = None,
) -> bool:
    """Whether the caller may start every agent the gobby-agents ``tool_name`` call can.

    An unseated operator session spawns anything. Every seated caller's stored
    ``spawnable_agents`` decides: any agent, the listed agents, or none.
    Spawned callers are verified against their agent run. Every effective target must
    be allowed. Without a resolved target project, a before_tool rule checks
    only requested names. Admission passes the launch's target project to check
    its fallback chain as well. A team manager may also resume an existing seat of
    its own team, which is the one spawn its definition does not list. A pipeline
    session spawns with its launcher's authority. Anything unresolvable raises and
    fails closed.
    """
    if session_manager is None:
        raise RuntimeError("spawn target scope needs a session manager")
    from gobby.workflows.agent_resolver import session_agent_definition

    caller_ref = spawn_authority_session(session_manager, caller_ref)
    caller, agent_name = _spawn_caller(session_manager, caller_ref)
    if agent_name is None:
        if operator_session(session_manager, caller_ref):
            return True
        stored = session_agent_definition(session_manager.db, caller)
        if stored is None:
            return False
        agent_name = stored[0].name
    if tool_name != "spawn_agent":
        raise ValueError(f"spawn target scope does not cover tool {tool_name!r}")
    if _manager_resumes_own_seat(session_manager, caller, agent_name, agent, resume_session_id):
        return True
    body = resolve_agent(agent_name, session_manager.db, project_id=caller.project_id)
    if body is None:
        raise ValueError(f"Agent definition {agent_name!r} not found")
    target = agent or "default"
    names = (
        [target]
        if target_project_id is None
        else _fallback_chain(target, session_manager.db, target_project_id)
    )
    return all(body.may_spawn(name) for name in names)


def network_override_allowed(session_manager: SessionManager | None, caller_ref: Any) -> bool:
    """Whether the caller may pass an explicit ``network`` profile to a spawn.

    The operator terminal or an enabled definition with override_spawn_network may.
    A spawned caller's definition comes from its verified run, never a caller-supplied
    parent_session_id. Other callers inherit the definition's network profile.
    Anything unresolvable raises, and a raising block condition fails closed.
    """
    if session_manager is None:
        raise RuntimeError("network override scope needs a session manager")
    caller, agent_name = _spawn_caller(session_manager, caller_ref)
    if agent_name is None:
        return session_has_capability_or_operator(
            session_manager.db, caller.id, "override_spawn_network"
        )
    resolved = resolve_agent_with_row(agent_name, session_manager.db, project_id=caller.project_id)
    return (
        resolved is not None and resolved[1].enabled and resolved[0].holds("override_spawn_network")
    )


def _variable_folder(value: Any) -> Path | None:
    return Path(value) if isinstance(value, str) and value else None


def _workspace_path_readable(
    target: Path,
    session_manager: SessionManager | None,
    caller_id: str | None,
    folders: tuple[Path | None, Path | None, Path | None],
) -> bool:
    """Whether a caller may read one path under the workspace root.

    ``folders`` is (own session folder, epic folder, anchor). The anchor is the project folder
    holding the definition folders; its README is shared, and a predecessor folder of the same
    definition is readable only for a persistent caller (see ``predecessor_folder_readable``).
    """
    from gobby.agents.agent_workspaces import predecessor_folder_readable

    own, epic, anchor = folders
    if any(
        folder is not None and workspace_contains(target, folder) is True for folder in (own, epic)
    ):
        return True
    if anchor is None or workspace_contains(target, anchor) is not True:
        return False
    relative = target.parts[len(anchor.parts) :]
    if len(relative) == 1 and workspace_contains(target, anchor / "README.md") is True:
        return True
    if len(relative) < 2 or not caller_id or session_manager is None:
        return False
    folder = anchor / relative[0] / relative[1]
    if own is not None:
        canonical = own.parent / relative[1].casefold()
        if workspace_contains(folder, canonical) is True:
            folder = canonical
    return predecessor_folder_readable(session_manager, caller_id, str(folder))


def agent_workspace_read_violation(
    session_manager: SessionManager | None,
    event_data: Mapping[str, Any] | None,
    tool_input: Any,
    variables: Mapping[str, Any],
    caller_id: str | None,
) -> bool:
    """True when a tool reads an agent workspace folder the caller may not see.

    Only paths under the workspace root are judged. A seat reads its own folder, its epic
    folder and the project README; a caller with no bound folder reads none of the root.
    """
    from gobby.agents.agent_workspaces import (
        WORKSPACE_DIR_VARIABLE,
        WORKSPACE_EPIC_DIR_VARIABLE,
        workspaces_root,
    )

    root = resolve_tool_path(str(workspaces_root()), None)
    if root is None:
        return False
    own = _variable_folder(variables.get(WORKSPACE_DIR_VARIABLE))
    epic = _variable_folder(variables.get(WORKSPACE_EPIC_DIR_VARIABLE))
    bound = own or epic
    anchor = bound.parents[1] if bound is not None else None
    folders = (own, epic, anchor)
    worktree = _assigned_workspace_checkout(session_manager, caller_id)

    def readable(target: Path) -> bool:
        within = workspace_contains(target, root)
        if within is not True:
            return within is False
        canonical = root.joinpath(*target.parts[len(root.parts) :])
        if worktree is not None and workspace_contains(canonical, worktree) is True:
            return True
        return _placeholder_folder(canonical, root) or _workspace_path_readable(
            canonical, session_manager, caller_id, folders
        )

    targets = tool_read_targets(event_data, tool_input)
    if targets is None:
        return True
    for raw, start in targets:
        boundary = _workspace_read_boundary(raw, root, start) if start is not None else raw
        if boundary is not None and not readable(boundary):
            return True
    return False


def operator_session(session_manager: SessionManager | None, caller_id: Any) -> bool:
    """Resolve the stored caller identity before granting the operator exemption."""
    if session_manager is None or not isinstance(caller_id, str) or not is_session_uuid(caller_id):
        return False
    session = session_manager.get(caller_id)
    if session is None:
        return False
    variables = SessionVariableManager(session_manager.db).get_variable_subset(
        caller_id, ("_agent_type",)
    )
    return is_operator_session(session, variables.get("_agent_type"))


def _assigned_workspace_checkout(
    session_manager: SessionManager | None, caller_id: str | None
) -> Path | None:
    from gobby.agents.agent_workspaces import assigned_task_worktree

    return (
        assigned_task_worktree(session_manager.db, caller_id)
        if session_manager is not None and caller_id
        else None
    )


def session_condition_helpers(
    session_manager: SessionManager | None,
) -> dict[str, Callable[..., Any]]:
    """Bind the session-scope helpers to the evaluator's session manager."""
    from gobby.workflows.condition_helpers_pods import dev_pod_launch_refusal
    from gobby.workflows.condition_helpers_spawn import spawn_capabilities_allowed, spawner_admitted
    from gobby.workflows.engine.idle_declaration import readiness_message_completed

    return {
        "operator_session": lambda caller_id: operator_session(session_manager, caller_id),
        "spawn_capabilities_allowed": lambda caller_id,
        agent,
        project_path=None,
        parent_session_id=None,
        authority_capability=None: spawn_capabilities_allowed(
            session_manager, caller_id, agent, project_path, parent_session_id, authority_capability
        ),
        "spawner_admitted": lambda caller_id,
        agent,
        project_path=None,
        parent_session_id=None: spawner_admitted(
            session_manager, caller_id, agent, project_path, parent_session_id
        ),
        "session_has_capability": lambda caller_id, capability: (
            session_manager is not None
            and isinstance(caller_id, str)
            and is_session_uuid(caller_id)
            and isinstance(capability, str)
            and session_has_capability(session_manager.db, caller_id, capability)
        ),
        "session_declared_paths_cover": lambda caller_id, paths: (
            session_manager is not None
            and isinstance(caller_id, str)
            and is_session_uuid(caller_id)
            and isinstance(paths, list)
            and all(isinstance(path, str) for path in paths)
            and session_declared_paths_cover(session_manager.db, caller_id, paths)
        ),
        "dev_pod_launch_refusal": lambda caller_id, tool_name, arguments, pod_pipelines: (
            dev_pod_launch_refusal(session_manager, caller_id, tool_name, arguments, pod_pipelines)
        ),
        "seat_readiness_completed": lambda caller_id, output: readiness_message_completed(
            session_manager, caller_id, output
        ),
        "session_refs_equal": lambda caller_ref, left_ref, right_ref: session_refs_equal(
            session_manager, caller_ref, left_ref, right_ref
        ),
        "session_composer_state": lambda caller_ref, target_ref: session_composer_state(
            session_manager, caller_ref, target_ref
        ),
        "send_keys_target_in_scope": lambda caller_ref, target_ref: send_keys_target_in_scope(
            session_manager, caller_ref, target_ref
        ),
        "send_message_target_allowed": lambda caller_ref, agent_type, target: (
            send_message_target_allowed(session_manager, caller_ref, agent_type, target)
        ),
        "spawn_target_allowed": lambda caller_ref,
        tool_name,
        agent,
        resume_session_id=None: spawn_target_allowed(
            session_manager, caller_ref, tool_name, agent, resume_session_id
        ),
        "network_override_allowed": lambda caller_ref: network_override_allowed(
            session_manager, caller_ref
        ),
        "agent_workspace_read_violation": lambda event_data, tool_input, variables, caller_id: (
            agent_workspace_read_violation(
                session_manager, event_data, tool_input, variables, caller_id
            )
        ),
        "agent_workspace_write_violation": lambda event_data, tool_input, variables, caller_id: (
            agent_workspace_write_violation(
                event_data,
                tool_input,
                variables,
                task_worktree=_assigned_workspace_checkout(session_manager, caller_id),
            )
        ),
    }
