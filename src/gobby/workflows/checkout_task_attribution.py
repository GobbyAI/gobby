"""Resolve registered checkout ownership once, at the tool-start boundary."""

import os
from typing import Any

from gobby.storage.hub.protocol import HubDatabase
from gobby.utils.machine_id import require_machine_id
from gobby.utils.uuid_validation import parse_uuid_reference
from gobby.workflows.task_claim_state import active_task_id_for_edit, task_selected_at

# Each distinct checkout map once; a call's ``checkout_tasks`` names its entry.
CHECKOUT_MAPS_VARIABLE = "task_tool_checkout_maps"


def registered_checkout_owners(db: HubDatabase, project_id: str) -> dict[str, str | None]:
    """Map this project's isolated checkouts on this machine to their owning task."""
    machine_id = require_machine_id()
    rows = db.fetchall(
        """
        SELECT worktree_path AS path, task_id FROM worktrees
        WHERE machine_id = %s AND project_id = %s AND status <> 'deleting'
        UNION ALL
        SELECT clone_path AS path, task_id FROM clones
        WHERE machine_id = %s AND project_id = %s AND status <> 'cleanup'
        """,
        (machine_id, project_id, machine_id, project_id),
    )
    owners: dict[str, str | None] = {}
    for row in rows:
        root = os.path.realpath(row["path"])
        owners[root] = str(row["task_id"]) if row["task_id"] and root not in owners else None
    return owners


def checkout_task_selections(
    db: HubDatabase, variables: dict[str, Any], project_id: str, started_at: float
) -> dict[str, str | None]:
    """Freeze owned checkouts and selected descendants of shared parent checkouts."""
    claimed = variables.get("claimed_tasks", {})
    selected = task_selected_at(variables, started_at)
    lineage: set[str] = set()
    if selected is not None and selected in claimed:
        rows = db.fetchall(
            """
            WITH RECURSIVE lineage(id) AS (
                SELECT id FROM tasks WHERE id = %s
                UNION
                SELECT t.parent_task_id FROM tasks t JOIN lineage ON t.id = lineage.id
                WHERE t.parent_task_id IS NOT NULL
            )
            SELECT id FROM lineage
            """,
            (parse_uuid_reference(selected),),
        )
        if not rows:
            raise ValueError(f"Task {selected} not found")
        lineage = {str(row["id"]) for row in rows}
    selections: dict[str, str | None] = {}
    for root, owner in registered_checkout_owners(db, project_id).items():
        target = owner if owner in claimed else None
        selections[root] = selected if owner in lineage else target
    return selections


def checkout_map(variables: dict[str, Any], call: dict[str, Any]) -> dict[str, Any] | None:
    """A call's frozen checkout decisions, held inline or by reference to a shared map."""
    selections = call.get("checkout_tasks")
    if isinstance(selections, str):
        maps = variables.get(CHECKOUT_MAPS_VARIABLE)
        selections = maps.get(selections) if isinstance(maps, dict) else None
    return selections if isinstance(selections, dict) else None


def checkout_task_at_start(
    variables: dict[str, Any], checkout_root: str | None, started_at: float | None
) -> str | None:
    """Read the frozen checkout decision, with last-selection fallback outside worktrees."""
    if started_at is not None and checkout_root is not None:
        root = os.path.realpath(checkout_root)
        calls = variables.get("task_tool_bindings", {})
        matches: set[str | None] = set()
        for call in [*calls.values(), variables.get("task_tool_turn")]:
            if not isinstance(call, dict) or call.get("started_at") != started_at:
                continue
            selections = checkout_map(variables, call)
            if selections is not None and root in selections:
                matches.add(selections[root])
            elif selections is None and isinstance(call.get("checkout_tasks"), str):
                # The decision existed and is lost, so no task can prove this edit.
                matches.add(None)
        if matches:
            target = next(iter(matches)) if len(matches) == 1 else None
            return target if target in variables.get("claimed_tasks", {}) else None
    return (
        active_task_id_for_edit(variables)
        if started_at is None
        else task_selected_at(variables, started_at)
    )


def checkout_owned_by_other_claim(
    db: HubDatabase, variables: dict[str, Any], project_id: str, task_id: str, root: str
) -> bool:
    """Exclude another owned leaf's checkout, preserving ambiguous and foreign checks."""
    target = registered_checkout_owners(db, project_id).get(os.path.realpath(root))
    if target is None or target == task_id or target not in variables.get("claimed_tasks", {}):
        return False
    return (
        db.fetchone(
            """SELECT 1 FROM tasks t WHERE t.id = %s AND t.task_type <> 'epic'
           AND NOT EXISTS (SELECT 1 FROM tasks child WHERE child.parent_task_id = t.id)""",
            (target,),
        )
        is not None
    )
