"""Ownership conflict scope and actionable diagnostics, independent of I/O."""

from collections import defaultdict
from collections.abc import Iterator, Mapping, Set
from dataclasses import dataclass, replace

from gobby.workflows.task_claim_state import task_edit_path_covers


@dataclass(frozen=True)
class ForeignPathOwner:
    """Active foreign task/session attribution for one repo path."""

    path: str
    session_ref: str
    task_ref: str
    owner_session_id: str
    owner_task_id: str | None
    # The task whose live or historical edit ledger holds the path, claimed or not.
    ledger_task_id: str | None = None
    edited_at: float | None = None


def _parents(path: str) -> Iterator[str]:
    while "/" in path:
        path = path.rpartition("/")[0]
        yield path


class HeldPaths:
    """Match a ledger entry against normalized held paths without scanning the other entries."""

    def __init__(self, paths: Set[str]) -> None:
        self.paths = paths
        self.children: dict[str, list[str]] = defaultdict(list)
        for path in paths:
            for parent in _parents(path):
                self.children[parent].append(path)

    def covered_by(self, entry: str) -> Iterator[str]:
        if entry == ".":
            yield from self.paths
            return
        if entry in self.paths:
            yield entry
        yield from self.children.get(entry.rstrip("/"), ())

    def overlapping(self, entry: str) -> Iterator[str]:
        yield from self.covered_by(entry)
        if entry != ".":
            if "." in self.paths:
                yield "."
            for parent in _parents(entry):
                if parent in self.paths and parent != ".":
                    yield parent


def scope_foreign_owners(
    owners: Mapping[str, tuple[ForeignPathOwner, ...]],
    requested: Set[str],
    current_owned: Set[str],
) -> dict[str, tuple[ForeignPathOwner, ...]]:
    """Inspect requested children without inheriting unrelated ancestor dirt.

    A request for the ledger entry itself or one of its ancestors still owns
    the whole entry's scope. Only strict children can prefer requester ownership.
    """
    scoped: dict[str, set[ForeignPathOwner]] = {}
    for owned, path_owners in owners.items():
        for path in requested:
            if owned != path and task_edit_path_covers(owned, path):
                if any(task_edit_path_covers(own, path) for own in current_owned):
                    continue
                scope = path
            elif task_edit_path_covers(path, owned):
                scope = owned
            else:
                continue
            scoped.setdefault(scope, set()).update(
                replace(owner, path=scope) for owner in path_owners
            )
    return {
        path: tuple(sorted(path_owners, key=lambda owner: (owner.session_ref, owner.task_ref)))
        for path, path_owners in scoped.items()
    }


def format_ref(seq_num: object, fallback_id: str) -> str:
    return f"#{seq_num}" if isinstance(seq_num, int) else fallback_id


def format_session_ref(
    seq_num: object, session_id: str, *, project_name: object, project_id: object
) -> str:
    """Project-qualified session reference, matching ``Session.ref``."""
    if not isinstance(seq_num, int):
        return session_id
    name = project_name.strip() if isinstance(project_name, str) else ""
    project = name or (str(project_id) if project_id else "")
    return f"{project}#{seq_num}"


def format_conflict_reason(conflicts: set[ForeignPathOwner]) -> str:
    ordered_conflicts = sorted(
        conflicts, key=lambda item: (item.path, item.session_ref, item.task_ref)
    )
    lines = [
        "Commit blocked: staged path(s) hold another live session's uncommitted work "
        "(rule 2: do not commit files you did not create or mutate):",
        *[
            f"- {owner.path} — session {owner.session_ref}, "
            + (f"task {owner.task_ref}" if owner.owner_task_id else "no claimed task")
            for owner in ordered_conflicts
        ],
        "Commit only your own paths with `git commit --only -- <paths>`, or ask each "
        "owner with `gobby-agents:send_message` to commit first.",
    ]
    return "\n".join(lines)


def format_unverified_dirty_edit_reason(paths: Set[str]) -> str:
    listed = ", ".join(sorted(paths))
    return (
        f"Edit blocked: Gobby could not verify whether {listed} carries another "
        "session's uncommitted work (git status unavailable). Retry once the "
        "repository is responsive."
    )


def format_dirty_edit_reason(
    conflicts: set[ForeignPathOwner],
    unowned: Set[str] = frozenset(),
    overlapped: Set[str] = frozenset(),
) -> str:
    ordered_conflicts = sorted(
        conflicts, key=lambda item: (item.path, item.session_ref, item.task_ref)
    )
    return "\n".join(
        [
            "Edit blocked: dirty path(s) are not attributed to this session "
            "(rule 3: you may not mutate files that are dirty):",
            *[
                f"- {owner.path} — session {owner.session_ref}, "
                + (f"task {owner.task_ref}" if owner.owner_task_id else "no claimed task")
                for owner in ordered_conflicts
            ],
            *[f"- {path} — no live session owns it" for path in sorted(unowned)],
            *[
                f"- {path} — overlapped with another session's Bash call in this worktree; "
                "it stays foreign while that call is in flight"
                for path in sorted(overlapped)
            ],
            *(
                ["Ask each owner with `gobby-agents:send_message` to commit its work."]
                if conflicts
                else []
            ),
            *(
                [
                    "Unowned paths may come from an opaque write, such as an interpreter script "
                    "run outside a task worktree. Do not revert or approve them: send to your "
                    "report target the path and the command that wrote it.",
                ]
                if unowned
                else []
            ),
            *(
                [
                    "Overlapped paths were changed while another session's Bash call ran in this "
                    "worktree. Once no Bash call here is still in flight, edit each path with the "
                    "native Edit or Write tool: that edit reclaims the path for this session. "
                    "If that call is still in flight after its session ended, send the path to "
                    "your report target; the operator releases it.",
                ]
                if overlapped
                else []
            ),
            *([] if unowned or overlapped else ["Then retry."]),
        ]
    )
