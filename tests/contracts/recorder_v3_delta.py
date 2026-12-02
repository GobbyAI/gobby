"""DB deltas of the v3 recorder: a snapshot per entry, then a diff over normalized images.

A column the disposition table denies (the explicit pairs, the whole tables and the
migration-482 regex, less the explicit shows) never shows a value: it is ``"@denied@"`` in an
added or removed image, and a change to it is ``{key, column, "change": "changed"}`` with no
before or after. Change of a denied column is detected on the raw values. A denied key column
keeps its normalized form (its ``uuid_ordinal`` or ``alias`` token), never the raw value.

``order: "set"`` sorts added and removed rows by key; ``as_recorded`` keeps snapshot order.

The file snapshots and deltas behind a ``files`` capture live here too.
"""

from __future__ import annotations

import hashlib
import json
import stat
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from functools import cache
from pathlib import Path
from typing import TYPE_CHECKING, Any

import psycopg
from psycopg import sql

from tests.contracts import secret_dispositions
from tests.contracts.normalizers_v3 import (
    NormalizationError,
    Window,
    json_form,
    leaf_pointers,
    normalize_images,
)
from tests.contracts.recorder_v3_redact import DENIED
from tests.contracts.recorder_v3_support import RecorderError

if TYPE_CHECKING:
    from tests.contracts.recorder_v3 import RunDatabase

KEY_TOKEN_NORMALIZERS = frozenset({"uuid_ordinal", "alias"})


@cache
def _denylist() -> dict[str, Any]:
    return secret_dispositions.recorder_denylist()


def column_denied(table: str, column: str) -> bool:
    """Whether the recorder replaces ``column`` of ``table``."""
    return secret_dispositions.column_denied(_denylist(), table, column)


def _split(table: str) -> tuple[str | None, str]:
    schema, _, name = table.rpartition(".")
    return (schema or None), name


def _columns(connection: psycopg.Connection[Any], entry: Mapping[str, Any]) -> list[str]:
    requested = entry["columns"]
    if requested != "all":
        return list(requested)
    schema, name = _split(entry["table"])
    rows = connection.execute(
        "SELECT column_name FROM information_schema.columns "
        "WHERE table_schema = COALESCE(%s, current_schema()) AND table_name = %s "
        "ORDER BY ordinal_position",
        (schema, name),
    ).fetchall()
    return [row[0] for row in rows]


def _table_identifier(table: str) -> sql.Composable:
    schema, name = _split(table)
    return sql.Identifier(schema, name) if schema else sql.Identifier(name)


def snapshot_table(run: RunDatabase, entry: Mapping[str, Any]) -> list[dict[str, Any]]:
    """Return the table's selected columns as JSON-form rows, in the entry's snapshot order."""
    with run.connect() as connection:
        columns = _columns(connection, entry)
        order_by = list(entry.get("order_by") or entry["key"])
        query = sql.SQL("SELECT {columns} FROM {table} ORDER BY {order}").format(
            columns=sql.SQL(", ").join(sql.Identifier(column) for column in columns),
            table=_table_identifier(entry["table"]),
            order=sql.SQL(", ").join(sql.Identifier(column) for column in order_by),
        )
        rows = connection.execute(query).fetchall()
    return [json_form(dict(zip(columns, row, strict=True))) for row in rows]


def _identity(row: Mapping[str, Any], key: Sequence[str]) -> tuple[str, ...]:
    return tuple(json.dumps(row[column], sort_keys=True) for column in key)


def _index(rows: Sequence[Mapping[str, Any]], key: Sequence[str]) -> dict[tuple[str, ...], Any]:
    indexed: dict[tuple[str, ...], Any] = {}
    for row in rows:
        identity = _identity(row, key)
        if identity in indexed:
            raise RecorderError(f"key {list(key)} is not unique in {identity}")
        indexed[identity] = row
    return indexed


def _deny(image: dict[str, Any], denied: set[str], key: Sequence[str]) -> dict[str, Any]:
    return {
        column: (value if column in key else DENIED) if column in denied else value
        for column, value in image.items()
    }


def _check_denied_keys(entry: Mapping[str, Any], denied: set[str], key: Sequence[str]) -> None:
    normalizers = entry.get("normalizers", {})
    for column in key:
        if column not in denied:
            continue
        spec = normalizers.get(column)
        name = spec.get("name") if isinstance(spec, Mapping) else spec
        if name not in KEY_TOKEN_NORMALIZERS:
            raise RecorderError(
                f"{entry['table']}.{column} is a denied key with no uuid_ordinal or alias normalizer"
            )


def table_delta(
    before: Sequence[Mapping[str, Any]],
    after: Sequence[Mapping[str, Any]],
    entry: Mapping[str, Any],
    *,
    window: Window,
) -> dict[str, Any]:
    """Return the entry's normalized delta: added, removed and changed (column level).

    The images of one entry are normalized as one unit, in the order added, removed, changed
    before, changed after, so an identifier that recurs keeps one ordinal. A changed column is
    reported only when its normalized values differ, or for a denied column, its raw values.
    """
    key = list(entry["key"])
    before_by, after_by = _index(before, key), _index(after, key)
    if entry["order"] == "as_recorded":
        added_ids = [_identity(row, key) for row in after if _identity(row, key) not in before_by]
        removed_ids = [_identity(row, key) for row in before if _identity(row, key) not in after_by]
    else:
        added_ids = sorted(after_by.keys() - before_by.keys())
        removed_ids = sorted(before_by.keys() - after_by.keys())
    added = [after_by[identity] for identity in added_ids]
    removed = [before_by[identity] for identity in removed_ids]
    shared = before_by.keys() & after_by.keys()
    if entry["order"] == "as_recorded":
        pair_ids = [_identity(row, key) for row in before if _identity(row, key) in shared]
    else:
        pair_ids = sorted(shared)
    pairs = [
        (before_by[identity], after_by[identity])
        for identity in pair_ids
        if before_by[identity] != after_by[identity]
    ]
    columns = {column for row in (*before, *after) for column in row}
    denied = {column for column in columns if column_denied(entry["table"], column)}
    _check_denied_keys(entry, denied, key)
    images = [
        *added,
        *removed,
        *(pair[0] for pair in pairs),
        *(pair[1] for pair in pairs),
    ]
    normalizers = entry.get("normalizers", {})
    normalized = normalize_images(
        images,
        order=entry["order"],
        normalizers=normalizers,
        window=window,
    )
    cut = len(added) + len(removed)
    normalized_pairs = list(
        zip(normalized[cut : cut + len(pairs)], normalized[cut + len(pairs) :], strict=True)
    )
    changed: list[dict[str, Any]] = []
    for (raw_before, raw_after), (before_row, after_row) in zip(
        pairs, normalized_pairs, strict=True
    ):
        identity = {name: before_row[name] for name in key}
        change_start = len(changed)
        for column in sorted(before_row):
            if column in denied and column not in key:
                if raw_before.get(column) != raw_after.get(column):
                    changed.append({"key": identity, "column": column, "change": "changed"})
            elif before_row[column] != after_row[column]:
                changed.append(
                    {
                        "key": identity,
                        "column": column,
                        "before": before_row[column],
                        "after": after_row[column],
                    }
                )
        if normalizers and len(changed) > change_start:
            # Self-replay rebuilds this row using only its key and the recorded changed columns.
            replay_row = identity | {
                change["column"]: change.get("before") for change in changed[change_start:]
            }
            recorded_pointers = set(leaf_pointers(replay_row))
            for selector in normalizers:
                if f"/{selector}" not in recorded_pointers:
                    raise NormalizationError(
                        f"normalizer pointer /{selector} matches nothing in a recorded "
                        f"{entry['table']} change"
                    )
    return {
        "added": [_deny(image, denied, key) for image in normalized[: len(added)]],
        "removed": [_deny(image, denied, key) for image in normalized[len(added) : cut]],
        "changed": changed,
    }


def snapshot_files(root: Path, glob: str) -> dict[str, str]:
    """Map each regular file matching the glob (relative, posix) to its sha256; mtime is unused."""
    found: dict[str, str] = {}
    for path in sorted(root.glob(glob)):
        if path.is_file():
            found[path.relative_to(root).as_posix()] = hashlib.sha256(path.read_bytes()).hexdigest()
    return found


@dataclass
class CliFileSnapshot:
    files: dict[str, str] = field(default_factory=dict)
    directories: set[str] = field(default_factory=set)


def snapshot_cli_files(root: Path, glob: str) -> CliFileSnapshot:
    """Snapshot matches under a canonical capture root without traversing symbolic links."""
    snapshot = CliFileSnapshot()
    if not root.is_dir(follow_symlinks=False) or root.resolve() != root:
        return snapshot
    pending = [root]
    while pending:
        for path in pending.pop().iterdir():
            mode = path.lstat().st_mode
            relative = path.relative_to(root)
            if stat.S_ISDIR(mode):
                pending.append(path)
                if relative.full_match(glob, case_sensitive=True):
                    snapshot.directories.add(relative.as_posix())
            elif (
                stat.S_ISREG(mode)
                and not glob.endswith("/")
                and relative.full_match(glob, case_sensitive=True)
            ):
                snapshot.files[relative.as_posix()] = hashlib.sha256(path.read_bytes()).hexdigest()
    return snapshot


def cli_files_captures(before: CliFileSnapshot, after: CliFileSnapshot) -> list[dict[str, str]]:
    """Add presence changes for directories that their captured files do not imply."""
    delta = files_delta(before.files, after.files)
    for change, snapshot, other in (("created", after, before), ("removed", before, after)):
        populated = {parent.as_posix() for path in snapshot.files for parent in Path(path).parents}
        directories = snapshot.directories - other.directories - populated
        delta[change] = sorted([*delta[change], *(f"{path}/" for path in directories)])
    return files_captures(delta)


def files_delta(before: Mapping[str, str], after: Mapping[str, str]) -> dict[str, list[str]]:
    """Return the created, modified and removed paths between two snapshots, sorted."""
    return {
        "created": sorted(set(after) - set(before)),
        "modified": sorted(
            path for path in set(before) & set(after) if before[path] != after[path]
        ),
        "removed": sorted(set(before) - set(after)),
    }


def files_captures(delta: Mapping[str, list[str]]) -> list[dict[str, str]]:
    """One capture per changed path, in change order then path order."""
    return [
        {"change": change, "path": path}
        for change in ("created", "modified", "removed")
        for path in delta[change]
    ]
