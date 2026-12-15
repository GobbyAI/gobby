"""Typed storage manager for agent_definitions and agent_step_workflows."""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime
from typing import Any

from gobby.storage.definition_validation import validate_registry_regexes
from gobby.storage.definitions._shared import (
    DefinitionNameConflictError,
    DefinitionNotFoundError,
    DefinitionSource,
    apply_definition_update,
    assert_live_name_free,
    decode_json_list,
    decode_json_object,
    encode_json_list,
    encode_json_value,
    hard_delete_definition,
    insert_definition_row,
    move_definition_scope,
    new_definition_id,
    prepare_sync_values,
    purge_deleted_definitions,
    require_definition_id,
    restore_definition,
    soft_delete_definition,
    touch_revision,
)
from gobby.storage.hub.protocol import HubDatabase, Transaction
from gobby.storage.sql_dialect import older_than_now_expr
from gobby.utils.datetime import normalize_datetime_model, utc_now
from gobby.utils.json_helpers import json_dumps

_TABLE = "agent_definitions"
_WHAT = "Agent definition"
SYNC_ORPHAN_TAG = "sync-orphan"
_STEP_BODY_KEYS = ("steps", "step_variables", "exit_condition", "step_workflow")
_UPDATE_FIELDS = frozenset({"name", "description", "enabled", "definition_json", "tags"})
_SYNC_FIELDS = _UPDATE_FIELDS
# JSON columns come back as the server's text for AgentDefinitionRow.from_row to parse
# once, where the pool's jsonb loader would decode and re-dump them first (#23359).
_SELECT_HYDRATED = """
SELECT
    a.id, a.project_id, a.name, a.description, a.enabled, a.enabled_pinned,
    a.definition_json::text AS definition_json, a.source, a.tags::text AS tags,
    a.deleted_at, a.created_at, a.updated_at,
    w.id AS step_workflow_id,
    w.steps_json::text AS child_steps_json,
    w.variables_json::text AS child_variables_json,
    w.exit_condition AS child_exit_condition
FROM agent_definitions a
LEFT JOIN agent_step_workflows w ON w.agent_definition_id = a.id
"""


def _lock_live_row(txn: Transaction, definition_id: str) -> AgentDefinitionRow:
    row = txn.execute(
        _SELECT_HYDRATED + " WHERE a.id = %s AND a.deleted_at IS NULL FOR UPDATE OF a",
        (definition_id,),
    ).fetchone()
    if row is None:
        raise DefinitionNotFoundError(f"{_WHAT} {definition_id} not found")
    return AgentDefinitionRow.from_row(row)


def lock_agent_definition_name(txn: Transaction, *names: str, shared: bool = False) -> None:
    """Hold the guard on which row each name selects until ``txn`` ends.

    Every writer that can make a live row appear under a name takes it exclusively before
    any row lock; a reader that must decide from the selected row takes it shared. Names
    lock in sorted order so two writers never wait on each other.
    """
    function = "pg_advisory_xact_lock_shared" if shared else "pg_advisory_xact_lock"
    for name in sorted(set(names)):
        txn.execute(f"SELECT {function}(hashtext(%s))", (f"{_TABLE}:name:{name}",))


def _lock_names_for_rename(txn: Transaction, definition_id: str, new_name: str) -> set[str]:
    """Guard a rename's current and new names before its row lock; answers both."""
    row = txn.execute(f"SELECT name FROM {_TABLE} WHERE id = %s", (definition_id,)).fetchone()
    names = {new_name, *([str(row["name"])] if row is not None else [])}
    lock_agent_definition_name(txn, *names)
    return names


def _refuse_network_write(
    incoming_body: Mapping[str, Any] | None, current_body: Mapping[str, Any] | None
) -> None:
    """Keep a widened ``network`` sync-owned for every non-sync write.

    Refuses a write that brings in a network other than ``none`` or that
    touches a row already carrying one; only the bundled sync may do either.
    """
    for body in (incoming_body, current_body):
        if body is not None and body.get("network", "none") != "none":
            raise ValueError("network is sync-owned")


def _refuse_locked_network(txn: Transaction, definition_id: str) -> None:
    """Lock the row, live or deleted, and refuse the write if its network is widened."""
    row = txn.execute(
        "SELECT definition_json FROM agent_definitions WHERE id = %s FOR UPDATE",
        (definition_id,),
    ).fetchone()
    if row is not None:
        _refuse_network_write(None, decode_json_object(row["definition_json"]))


def _decode_json_array(value: Any) -> list[Any]:
    if value is None:
        return []
    if isinstance(value, list):
        return list(value)
    if isinstance(value, str):
        parsed = json.loads(value)
        if isinstance(parsed, list):
            return parsed
    return []


TERMINAL_BACKEND_REJECTED = (
    "terminal_backend is not accepted: terminal backends are not selectable; "
    "remove it from the agent definition"
)


def reject_terminal_backend(body: Mapping[str, Any]) -> None:
    """Refuse an agent definition that names a terminal backend."""
    if "terminal_backend" in body:
        raise ValueError(TERMINAL_BACKEND_REJECTED)


def parent_body(body_json: Mapping[str, Any] | str) -> dict[str, Any]:
    """Normalize a parent body for storage, refusing a legacy ``terminal_backend``."""
    body = _stored_parent_body(body_json)
    reject_terminal_backend(body)
    return body


def _stored_parent_body(body_json: Mapping[str, Any] | str) -> dict[str, Any]:
    if isinstance(body_json, str):
        parsed = json.loads(body_json)
        if not isinstance(parsed, dict):
            raise ValueError("Agent definition body must be a JSON object")
        body = parsed
    else:
        body = dict(body_json)
    for key in _STEP_BODY_KEYS:
        body.pop(key, None)
    # Pre-version rows serialized the retired skills map's empty default; a
    # non-empty map stays so validation surfaces it.
    if body.get("skills") == {}:
        del body["skills"]
    return body


def _with_enabled(body: Mapping[str, Any], enabled: bool) -> dict[str, Any]:
    """Store the row's ``enabled`` scalar in its body; dispatch and export read the body."""
    return {**body, "enabled": bool(enabled)}


_parent_body = parent_body


def _child_columns(
    step_workflow: Mapping[str, Any],
) -> tuple[list[Any], dict[str, Any], str | None]:
    steps = step_workflow.get("steps", [])
    if not isinstance(steps, list):
        raise ValueError("step_workflow.steps must be a list")
    variables = step_workflow.get("variables") or {}
    if not isinstance(variables, dict):
        raise ValueError("step_workflow.variables must be an object")
    exit_condition = step_workflow.get("exit_condition")
    if exit_condition is not None:
        exit_condition = str(exit_condition)
    return steps, dict(variables), exit_condition


def _find_live(txn: Transaction, name: str, project_id: str | None) -> Mapping[str, Any] | None:
    if project_id is None:
        return txn.execute(
            "SELECT id, enabled, enabled_pinned FROM agent_definitions "
            "WHERE name = %s AND project_id IS NULL AND deleted_at IS NULL FOR UPDATE",
            (name,),
        ).fetchone()
    return txn.execute(
        "SELECT id, enabled, enabled_pinned FROM agent_definitions "
        "WHERE name = %s AND project_id = %s AND deleted_at IS NULL FOR UPDATE",
        (name, project_id),
    ).fetchone()


def _write_child(
    txn: Transaction,
    agent_definition_id: str,
    step_workflow: Mapping[str, Any] | None,
) -> bool:
    existing = txn.execute(
        "SELECT id, steps_json, variables_json, exit_condition FROM agent_step_workflows "
        "WHERE agent_definition_id = %s FOR UPDATE",
        (agent_definition_id,),
    ).fetchone()
    if step_workflow is None:
        if existing is None:
            return False
        txn.execute(
            "DELETE FROM agent_step_workflows WHERE agent_definition_id = %s",
            (agent_definition_id,),
        )
        return True
    steps, variables, exit_condition = _child_columns(step_workflow)
    if existing is None:
        txn.execute(
            """
            INSERT INTO agent_step_workflows (
                id, agent_definition_id, steps_json, variables_json,
                exit_condition
            ) VALUES (%s, %s, %s, %s, %s)
            """,
            (
                new_definition_id(),
                agent_definition_id,
                encode_json_value(steps),
                encode_json_value(variables),
                exit_condition,
            ),
        )
        return True
    stored_columns = (
        _decode_json_array(existing["steps_json"]),
        decode_json_object(existing["variables_json"]) or {},
        existing["exit_condition"],
    )
    if json.dumps(stored_columns, sort_keys=True) == json.dumps(
        (steps, variables, exit_condition), sort_keys=True
    ):
        return False
    txn.execute(
        """
        UPDATE agent_step_workflows
        SET steps_json = %s, variables_json = %s, exit_condition = %s, updated_at = %s
        WHERE agent_definition_id = %s
        """,
        (
            encode_json_value(steps),
            encode_json_value(variables),
            exit_condition,
            utc_now(),
            agent_definition_id,
        ),
    )
    return True


@normalize_datetime_model(required=("created_at", "updated_at"), optional=("deleted_at",))
@dataclass
class AgentDefinitionRow:
    id: str
    name: str
    enabled: bool
    enabled_pinned: bool
    definition_json: dict[str, Any]
    source: DefinitionSource
    created_at: datetime
    updated_at: datetime
    project_id: str | None = None
    description: str | None = None
    tags: list[str] | None = None
    step_workflow_id: str | None = None
    deleted_at: datetime | None = None

    @classmethod
    def from_row(cls, row: Mapping[str, Any]) -> AgentDefinitionRow:
        # Reads keep a legacy terminal_backend so resolution can refuse it by name.
        definition = _stored_parent_body(decode_json_object(row["definition_json"]) or {})
        raw_child_id = row["step_workflow_id"] if "step_workflow_id" in row.keys() else None
        step_workflow_id = str(raw_child_id) if raw_child_id is not None else None
        if step_workflow_id is not None:
            definition["step_workflow"] = {
                "variables": decode_json_object(row["child_variables_json"]) or {},
                "exit_condition": row["child_exit_condition"],
                "steps": _decode_json_array(row["child_steps_json"]),
            }
        return cls(
            id=str(row["id"]),
            project_id=row["project_id"],
            name=row["name"],
            description=row["description"],
            enabled=bool(row["enabled"]),
            enabled_pinned=bool(row["enabled_pinned"]),
            definition_json=definition,
            source=row["source"] or "installed",
            tags=decode_json_list(row["tags"]),
            step_workflow_id=step_workflow_id,
            created_at=row["created_at"],
            updated_at=row["updated_at"],
            deleted_at=row["deleted_at"] if "deleted_at" in row.keys() else None,
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "project_id": self.project_id,
            "name": self.name,
            "description": self.description,
            "enabled": self.enabled,
            "enabled_pinned": self.enabled_pinned,
            "definition_json": json_dumps(self.definition_json),
            "source": self.source,
            "tags": self.tags,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
            "deleted_at": self.deleted_at,
            "step_workflow_id": self.step_workflow_id,
        }


@normalize_datetime_model(required=("created_at", "updated_at"))
@dataclass
class AgentStepWorkflowRow:
    id: str
    agent_definition_id: str
    steps_json: list[Any]
    variables_json: dict[str, Any]
    created_at: datetime
    updated_at: datetime
    exit_condition: str | None = None

    @classmethod
    def from_row(cls, row: Mapping[str, Any]) -> AgentStepWorkflowRow:
        return cls(
            id=str(row["id"]),
            agent_definition_id=str(row["agent_definition_id"]),
            steps_json=_decode_json_array(row["steps_json"]),
            variables_json=decode_json_object(row["variables_json"]) or {},
            exit_condition=row["exit_condition"],
            created_at=row["created_at"],
            updated_at=row["updated_at"],
        )


class AgentDefinitionManager:
    """Manages agent_definitions plus the optional step-workflow child."""

    def __init__(self, db: HubDatabase) -> None:
        self.db = db

    def create(
        self,
        name: str,
        definition_json: Mapping[str, Any] | str,
        *,
        project_id: str | None = None,
        description: str | None = None,
        enabled: bool = True,
        tags: list[str] | None = None,
        source: DefinitionSource = "installed",
    ) -> AgentDefinitionRow:
        validate_registry_regexes(self.db, name, definition_json)
        parent = _with_enabled(_parent_body(definition_json), enabled)
        _refuse_network_write(parent, None)
        definition_id = new_definition_id()
        now = utc_now()
        with self.db.transaction() as txn:
            lock_agent_definition_name(txn, name)
            assert_live_name_free(txn, _TABLE, name, project_id, what=_WHAT)
            insert_definition_row(
                txn,
                _TABLE,
                (
                    "id",
                    "project_id",
                    "name",
                    "description",
                    "enabled",
                    "enabled_pinned",
                    "definition_json",
                    "source",
                    "tags",
                    "created_at",
                    "updated_at",
                ),
                (
                    definition_id,
                    project_id,
                    name,
                    description,
                    bool(enabled),
                    False,
                    encode_json_value(parent),
                    source,
                    encode_json_list(tags),
                    now,
                    now,
                ),
            )
            touch_revision(txn, "agents")
        return self.get(definition_id)

    def get(self, definition_id: str, include_deleted: bool = False) -> AgentDefinitionRow:
        require_definition_id(definition_id, what=_WHAT)
        query = _SELECT_HYDRATED + " WHERE a.id = %s"
        params: list[Any] = [definition_id]
        if not include_deleted:
            query += " AND a.deleted_at IS NULL"
        row = self.db.fetchone(query, tuple(params))
        if row is None:
            raise DefinitionNotFoundError(f"{_WHAT} {definition_id} not found")
        return AgentDefinitionRow.from_row(row)

    def get_by_name(
        self,
        name: str,
        project_id: str | None = None,
        include_deleted: bool = False,
    ) -> AgentDefinitionRow | None:
        deleted = "" if include_deleted else " AND a.deleted_at IS NULL"
        deleted_order = ", a.deleted_at NULLS FIRST" if include_deleted else ""
        # One query: a project row shadows the global row of the same name.
        row = self.db.fetchone(
            f"{_SELECT_HYDRATED} WHERE a.name = %s"
            " AND (a.project_id = %s OR a.project_id IS NULL)"
            f"{deleted} ORDER BY a.project_id IS NULL{deleted_order} LIMIT 1",
            (name, project_id),
        )
        return AgentDefinitionRow.from_row(row) if row is not None else None

    def update(self, definition_id: str, **fields: Any) -> AgentDefinitionRow:
        if "enabled" in fields:
            fields = {**fields, "enabled_pinned": True}
        return self._write_update(
            definition_id, fields, allowed=_UPDATE_FIELDS | {"enabled_pinned"}
        )

    def update_from_sync(self, definition_id: str, **fields: Any) -> AgentDefinitionRow:
        return self._write_update(definition_id, fields, allowed=_SYNC_FIELDS, from_sync=True)

    def _write_update(
        self,
        definition_id: str,
        fields: Mapping[str, Any],
        *,
        allowed: frozenset[str],
        from_sync: bool = False,
    ) -> AgentDefinitionRow:
        unknown = set(fields) - allowed
        if unknown:
            raise ValueError(f"Unknown definition field(s): {', '.join(sorted(unknown))}")
        with self.db.transaction() as txn:
            guarded = (
                _lock_names_for_rename(txn, definition_id, str(fields["name"]))
                if "name" in fields
                else None
            )
            current = _lock_live_row(txn, definition_id)
            if guarded is not None and current.name not in guarded:
                raise DefinitionNameConflictError(
                    f"{_WHAT} {definition_id} was renamed while this rename waited"
                )
            if "definition_json" in fields:
                validate_registry_regexes(
                    self.db, str(fields.get("name", current.name)), fields["definition_json"]
                )
            if not from_sync:
                body = fields.get("definition_json")
                _refuse_network_write(
                    None if body is None else _parent_body(body), current.definition_json
                )
            incoming: Mapping[str, Any] = fields
            if from_sync:
                incoming = prepare_sync_values(current.__dict__, fields, allowed=allowed)
                if not incoming:
                    return current
            if "enabled" in incoming or "definition_json" in incoming:
                body = _parent_body(incoming.get("definition_json", current.definition_json))
                enabled = incoming.get("enabled", current.enabled)
                incoming = {**incoming, "definition_json": _with_enabled(body, enabled)}
            values: dict[str, Any] = {}
            for key, value in incoming.items():
                if key == "tags":
                    values[key] = encode_json_list(value)
                elif key == "definition_json":
                    values[key] = encode_json_value(_parent_body(value))
                else:
                    values[key] = value
            if not values:
                return current
            values["updated_at"] = utc_now()
            if "name" in values:
                assert_live_name_free(
                    txn,
                    _TABLE,
                    str(values["name"]),
                    current.project_id,
                    exclude_id=definition_id,
                    what=_WHAT,
                )
            apply_definition_update(txn, _TABLE, definition_id, values, what=_WHAT)
            touch_revision(txn, "agents")
        return self.get(definition_id)

    def toggle_enabled(self, definition_id: str) -> AgentDefinitionRow:
        with self.db.transaction() as txn:
            _refuse_locked_network(txn, definition_id)
            current = _lock_live_row(txn, definition_id)
            enabled = not current.enabled
            body = _with_enabled(_parent_body(current.definition_json), enabled)
            values = {
                "enabled": enabled,
                "enabled_pinned": True,
                "definition_json": encode_json_value(body),
                "updated_at": utc_now(),
            }
            apply_definition_update(txn, _TABLE, definition_id, values, what=_WHAT)
            touch_revision(txn, "agents")
        return self.get(definition_id)

    def delete(self, definition_id: str, *, sync_orphan: bool = False) -> bool:
        """Soft-delete a definition, recording which kind of deletion removed it.

        A sweep deletion (``sync_orphan=True``, from the bundled-template orphan
        sweep) is reversible: sync restores the row when its template returns. A
        deliberate deletion clears the marker and stays sticky across syncs.
        """
        with self.db.transaction() as txn:
            current = txn.execute(
                "SELECT tags FROM agent_definitions "
                "WHERE id = %s AND deleted_at IS NULL FOR UPDATE",
                (definition_id,),
            ).fetchone()
            if current is None:
                return False
            deleted = soft_delete_definition(txn, _TABLE, definition_id)
            if deleted:
                tags = decode_json_list(current["tags"]) or []
                desired = [tag for tag in tags if tag != SYNC_ORPHAN_TAG]
                if sync_orphan:
                    desired.append(SYNC_ORPHAN_TAG)
                if desired != tags:
                    txn.execute(
                        "UPDATE agent_definitions SET tags = %s WHERE id = %s",
                        (encode_json_list(desired), definition_id),
                    )
                touch_revision(txn, "agents")
        return deleted

    def hard_delete(self, definition_id: str) -> bool:
        with self.db.transaction() as txn:
            child = txn.execute(
                "SELECT 1 FROM agent_step_workflows WHERE agent_definition_id = %s",
                (definition_id,),
            ).fetchone()
            deleted = hard_delete_definition(txn, _TABLE, definition_id)
            if deleted:
                touch_revision(txn, "agents")
                if child is not None:
                    touch_revision(txn, "agent_step_workflows")
        return deleted

    def restore(self, definition_id: str) -> AgentDefinitionRow:
        with self.db.transaction() as txn:
            named = txn.execute(
                f"SELECT name FROM {_TABLE} WHERE id = %s", (definition_id,)
            ).fetchone()
            if named is not None:
                lock_agent_definition_name(txn, str(named["name"]))
            _refuse_locked_network(txn, definition_id)
            restore_definition(txn, _TABLE, definition_id, what=_WHAT)
            touch_revision(txn, "agents")
        return self.get(definition_id)

    def purge_deleted(self, older_than_days: int = 30) -> int:
        with self.db.transaction() as txn:
            deleted_before_sql = older_than_now_expr(self.db, "a.deleted_at", "%s", "day")
            child = txn.execute(
                f"""
                SELECT 1
                FROM agent_step_workflows w
                JOIN agent_definitions a ON a.id = w.agent_definition_id
                WHERE a.deleted_at IS NOT NULL
                  AND {deleted_before_sql}
                LIMIT 1
                """,
                (older_than_days,),
            ).fetchone()
            count = purge_deleted_definitions(txn, _TABLE, self.db, older_than_days)
            if count:
                touch_revision(txn, "agents")
                if child is not None:
                    touch_revision(txn, "agent_step_workflows")
        return count

    def list_all(
        self,
        project_id: str | None = None,
        enabled: bool | None = None,
        include_deleted: bool = False,
    ) -> list[AgentDefinitionRow]:
        conditions: list[str] = []
        params: list[Any] = []
        if not include_deleted:
            conditions.append("a.deleted_at IS NULL")
        if project_id is not None:
            conditions.append("(a.project_id = %s OR a.project_id IS NULL)")
            params.append(project_id)
        if enabled is not None:
            conditions.append("a.enabled = %s")
            params.append(enabled)
        where = f" WHERE {' AND '.join(conditions)}" if conditions else ""
        return [
            AgentDefinitionRow.from_row(row)
            for row in self.db.fetchall(
                f"{_SELECT_HYDRATED}{where} ORDER BY a.name",
                tuple(params),
            )
        ]

    def list_resolved(self, project_id: str | None = None) -> list[AgentDefinitionRow]:
        """One row per name, chosen as ``get_by_name`` would: project row over global."""
        resolved: dict[str, AgentDefinitionRow] = {}
        for row in self.list_all(project_id=project_id):
            if row.project_id not in (None, project_id):
                continue
            if row.name not in resolved or row.project_id is not None:
                resolved[row.name] = row
        return list(resolved.values())

    def move_to_project(self, definition_id: str, project_id: str) -> AgentDefinitionRow:
        with self.db.transaction() as txn:
            _refuse_locked_network(txn, definition_id)
            move_definition_scope(
                txn,
                _TABLE,
                definition_id,
                source="project",
                project_id=project_id,
                what=_WHAT,
            )
            touch_revision(txn, "agents")
        return self.get(definition_id)

    def move_to_global(self, definition_id: str) -> AgentDefinitionRow:
        with self.db.transaction() as txn:
            _refuse_locked_network(txn, definition_id)
            move_definition_scope(
                txn,
                _TABLE,
                definition_id,
                source="installed",
                project_id=None,
                what=_WHAT,
            )
            touch_revision(txn, "agents")
        return self.get(definition_id)

    def duplicate(self, definition_id: str, new_name: str) -> AgentDefinitionRow:
        original = self.get(definition_id)
        body = dict(original.definition_json)
        step_workflow = body.pop("step_workflow", None)
        return self.upsert_with_steps(
            new_name,
            body,
            step_workflow,
            project_id=original.project_id,
            description=original.description,
            enabled=original.enabled,
            tags=original.tags,
            source="custom",
        )

    def upsert_with_steps(
        self,
        name: str,
        body_json: Mapping[str, Any] | str,
        step_workflow: Mapping[str, Any] | None,
        *,
        source: DefinitionSource = "installed",
        project_id: str | None = None,
        enabled: bool = True,
        tags: list[str] | None = None,
        description: str | None = None,
        create_only: bool = False,
    ) -> AgentDefinitionRow:
        validate_registry_regexes(self.db, name, body_json)
        validate_registry_regexes(self.db, name, step_workflow)
        parent_body = _with_enabled(_parent_body(body_json), enabled)
        _refuse_network_write(parent_body, None)
        now = utc_now()
        with self.db.transaction() as txn:
            lock_agent_definition_name(txn, name)
            existing = _find_live(txn, name, project_id)
            if existing is not None:
                _refuse_locked_network(txn, str(existing["id"]))
            if existing is not None and create_only:
                scope = "global" if project_id is None else f"project {project_id}"
                raise DefinitionNameConflictError(f"{_WHAT} {name!r} already exists in {scope}")
            if existing is None:
                definition_id = new_definition_id()
                insert_definition_row(
                    txn,
                    _TABLE,
                    (
                        "id",
                        "project_id",
                        "name",
                        "description",
                        "enabled",
                        "enabled_pinned",
                        "definition_json",
                        "source",
                        "tags",
                        "created_at",
                        "updated_at",
                    ),
                    (
                        definition_id,
                        project_id,
                        name,
                        description,
                        bool(enabled),
                        False,
                        encode_json_value(parent_body),
                        source,
                        encode_json_list(tags),
                        now,
                        now,
                    ),
                )
            else:
                definition_id = str(existing["id"])
                apply_definition_update(
                    txn,
                    _TABLE,
                    definition_id,
                    {
                        "description": description,
                        "enabled": bool(enabled),
                        "definition_json": encode_json_value(parent_body),
                        "source": source,
                        "tags": encode_json_list(tags),
                        "updated_at": now,
                    },
                    what=_WHAT,
                )
            child_written = _write_child(txn, definition_id, step_workflow)
            touch_revision(txn, "agents")
            if child_written:
                touch_revision(txn, "agent_step_workflows")
        return self.get(definition_id)

    def upsert_from_sync(
        self,
        name: str,
        body_json: Mapping[str, Any] | str,
        step_workflow: Mapping[str, Any] | None,
        *,
        source: DefinitionSource = "installed",
        project_id: str | None = None,
        enabled: bool = True,
        tags: list[str] | None = None,
        description: str | None = None,
        restore: bool = False,
    ) -> AgentDefinitionRow:
        validate_registry_regexes(self.db, name, body_json)
        validate_registry_regexes(self.db, name, step_workflow)
        parent_body = _with_enabled(_parent_body(body_json), enabled)
        now = utc_now()
        with self.db.transaction() as txn:
            lock_agent_definition_name(txn, name)
            existing = _find_live(txn, name, project_id)
            if existing is None and restore:
                if project_id is None:
                    existing = txn.execute(
                        "SELECT id, enabled, enabled_pinned FROM agent_definitions "
                        "WHERE name = %s AND project_id IS NULL AND deleted_at IS NOT NULL "
                        "ORDER BY deleted_at DESC LIMIT 1",
                        (name,),
                    ).fetchone()
                else:
                    existing = txn.execute(
                        "SELECT id, enabled, enabled_pinned FROM agent_definitions "
                        "WHERE name = %s AND project_id = %s AND deleted_at IS NOT NULL "
                        "ORDER BY deleted_at DESC LIMIT 1",
                        (name, project_id),
                    ).fetchone()
                if existing is not None:
                    restore_definition(txn, _TABLE, str(existing["id"]), what=_WHAT)
            if existing is None:
                definition_id = new_definition_id()
                insert_definition_row(
                    txn,
                    _TABLE,
                    (
                        "id",
                        "project_id",
                        "name",
                        "description",
                        "enabled",
                        "enabled_pinned",
                        "definition_json",
                        "source",
                        "tags",
                        "created_at",
                        "updated_at",
                    ),
                    (
                        definition_id,
                        project_id,
                        name,
                        description,
                        bool(enabled),
                        False,
                        encode_json_value(parent_body),
                        source,
                        encode_json_list(tags),
                        now,
                        now,
                    ),
                )
            else:
                definition_id = str(existing["id"])
                values = prepare_sync_values(
                    {"enabled_pinned": bool(existing["enabled_pinned"])},
                    {
                        "description": description,
                        "enabled": bool(enabled),
                        "tags": encode_json_list(tags),
                    },
                    allowed=_SYNC_FIELDS,
                )
                body_enabled = values.get("enabled", bool(existing["enabled"]))
                values["definition_json"] = encode_json_value(
                    _with_enabled(parent_body, body_enabled)
                )
                values["updated_at"] = now
                apply_definition_update(txn, _TABLE, definition_id, values, what=_WHAT)
            child_written = _write_child(txn, definition_id, step_workflow)
            touch_revision(txn, "agents")
            if child_written:
                touch_revision(txn, "agent_step_workflows")
        return self.get(definition_id)

    def set_step_workflow(
        self,
        agent_definition_id: str,
        step_workflow: Mapping[str, Any] | None,
    ) -> AgentDefinitionRow:
        return self._write_step_workflow(agent_definition_id, step_workflow, from_sync=False)

    def set_step_workflow_from_sync(
        self,
        agent_definition_id: str,
        step_workflow: Mapping[str, Any] | None,
    ) -> AgentDefinitionRow:
        return self._write_step_workflow(agent_definition_id, step_workflow, from_sync=True)

    def _write_step_workflow(
        self,
        agent_definition_id: str,
        step_workflow: Mapping[str, Any] | None,
        *,
        from_sync: bool,
    ) -> AgentDefinitionRow:
        require_definition_id(agent_definition_id, what=_WHAT)
        validate_registry_regexes(self.db, self.get(agent_definition_id).name, step_workflow)
        with self.db.transaction() as txn:
            if not from_sync:
                _refuse_locked_network(txn, agent_definition_id)
            parent = txn.execute(
                "SELECT id FROM agent_definitions WHERE id = %s AND deleted_at IS NULL",
                (agent_definition_id,),
            ).fetchone()
            if parent is None:
                raise DefinitionNotFoundError(f"{_WHAT} {agent_definition_id} not found")
            child_written = _write_child(txn, agent_definition_id, step_workflow)
            if child_written:
                touch_revision(txn, "agents")
                touch_revision(txn, "agent_step_workflows")
        return self.get(agent_definition_id)

    def get_step_workflow(self, agent_definition_id: str) -> AgentStepWorkflowRow | None:
        require_definition_id(agent_definition_id, what=_WHAT)
        row = self.db.fetchone(
            "SELECT * FROM agent_step_workflows WHERE agent_definition_id = %s",
            (agent_definition_id,),
        )
        return AgentStepWorkflowRow.from_row(row) if row is not None else None
