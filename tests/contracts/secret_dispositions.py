"""The secret disposition table: the one source for the recorder's denylist and the export rules.

Every entry is schema-qualified, ``{schema, table, column, recorder, realdata, vocabulary?,
distinct_by?, provenance, reason}``. ``recorder`` is ``deny`` or ``show``; ``realdata`` is
``typed``, ``vocab``, ``presence`` or ``withhold``. ``distinct_by`` is allowed only on a
``presence`` text entry and names a ``typed`` column of the same table, whose value makes each
exported placeholder distinct. Whole tables and the column regex are stored once.
Precedence: an explicit entry, then a whole-table entry, then the regex.

A ``show`` entry whose column matches the regex is an explicit show: the recorder records that
column although the regex would deny it, and the entry's reason says why.
"""

from __future__ import annotations

import json
import re
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

TABLE_PATH = Path(__file__).resolve().parent / "secret_dispositions.json"
RULES = ("typed", "vocab", "presence", "withhold")
SELECTING_RULES = ("typed", "vocab", "presence")
RECORDER_VALUES = ("deny", "show")
OTHER = "@other@"
TEXT_PLACEHOLDER = "@text@"
_ENTRY_KEYS = {"schema", "table", "column", "recorder", "realdata", "provenance", "reason"}
_OPTIONAL_KEYS = {"vocabulary", "distinct_by"}
_DOCUMENT_KEYS = {"schema_version", "column_regex", "whole_tables", "explicit_pairs", "entries"}
_NAME = re.compile(r"[a-z_][a-z0-9_]*")


class DispositionError(ValueError):
    """A table entry is malformed or uses a rule outside the four."""


@dataclass(frozen=True)
class Disposition:
    """One column's disposition."""

    schema: str
    table: str
    column: str
    recorder: str
    realdata: str
    provenance: str = ""
    reason: str = ""
    vocabulary: tuple[str, ...] = ()
    distinct_by: str = ""


@dataclass(frozen=True)
class DispositionTable:
    """The loaded table."""

    entries: tuple[Disposition, ...] = ()
    whole_tables: tuple[tuple[str, str], ...] = ()
    column_regex: str = ""
    explicit_pairs: tuple[tuple[str, str, str], ...] = ()
    shows: Mapping[tuple[str, str, str], str] = field(default_factory=dict)


def _entry(raw: Any) -> Disposition:
    if not isinstance(raw, Mapping):
        raise DispositionError(f"entry {raw!r} is not an object")
    where = f"{raw.get('schema')}.{raw.get('table')}.{raw.get('column')}"
    keys = set(raw)
    if not _ENTRY_KEYS <= keys or not keys <= _ENTRY_KEYS | _OPTIONAL_KEYS:
        extra = sorted(keys - _ENTRY_KEYS - _OPTIONAL_KEYS)
        missing = sorted(_ENTRY_KEYS - keys)
        raise DispositionError(f"{where}: bad keys (extra {extra}, missing {missing})")
    for name in ("schema", "table", "column"):
        if not (isinstance(raw[name], str) and _NAME.fullmatch(raw[name])):
            raise DispositionError(f"{where}: {name} is not an identifier")
    if raw["recorder"] not in RECORDER_VALUES:
        raise DispositionError(f"{where}: recorder {raw['recorder']!r} is not deny or show")
    if raw["realdata"] not in RULES:
        raise DispositionError(f"{where}: realdata {raw['realdata']!r} is not one of {RULES}")
    if not (isinstance(raw["provenance"], str) and isinstance(raw["reason"], str)):
        raise DispositionError(f"{where}: provenance and reason must be text")
    vocabulary = raw.get("vocabulary")
    if raw["realdata"] == "vocab":
        if not (
            isinstance(vocabulary, list)
            and vocabulary
            and all(isinstance(item, str) and item for item in vocabulary)
        ):
            raise DispositionError(f"{where}: a vocab rule needs a non-empty vocabulary")
    elif vocabulary is not None:
        raise DispositionError(f"{where}: only a vocab rule takes a vocabulary")
    if raw["recorder"] == "deny" and raw["realdata"] != "withhold":
        raise DispositionError(f"{where}: a denied column cannot be exported")
    distinct_by = raw.get("distinct_by")
    if distinct_by is not None:
        if raw["realdata"] != "presence" or raw["provenance"] == "jsonb":
            raise DispositionError(f"{where}: only a presence text rule takes distinct_by")
        if not (isinstance(distinct_by, str) and _NAME.fullmatch(distinct_by)):
            raise DispositionError(f"{where}: distinct_by is not an identifier")
    return Disposition(
        schema=raw["schema"],
        table=raw["table"],
        column=raw["column"],
        recorder=raw["recorder"],
        realdata=raw["realdata"],
        provenance=raw["provenance"],
        reason=raw["reason"],
        vocabulary=tuple(vocabulary or ()),
        distinct_by=distinct_by or "",
    )


def _names(raw: Any, size: int, what: str) -> tuple[tuple[str, ...], ...]:
    if not isinstance(raw, list):
        raise DispositionError(f"{what} is not a list")
    out: list[tuple[str, ...]] = []
    for item in raw:
        if not (
            isinstance(item, list)
            and len(item) == size
            and all(isinstance(part, str) and _NAME.fullmatch(part) for part in item)
        ):
            raise DispositionError(f"{what} item {item!r} is not {size} identifiers")
        out.append(tuple(item))
    return tuple(out)


def load_dispositions(path: Path = TABLE_PATH) -> DispositionTable:
    """Load and validate the table at ``path``."""
    document = json.loads(Path(path).read_text())
    if not isinstance(document, Mapping) or not set(document) <= _DOCUMENT_KEYS:
        raise DispositionError("the disposition document has unknown keys")
    if document.get("schema_version") != 1:
        raise DispositionError("the disposition document must be schema_version 1")
    regex = document.get("column_regex")
    if not isinstance(regex, str) or not regex:
        raise DispositionError("the column regex is missing")
    re.compile(regex)
    entries = tuple(_entry(raw) for raw in document.get("entries", []))
    seen: set[tuple[str, str, str]] = set()
    for entry in entries:
        name = (entry.schema, entry.table, entry.column)
        if name in seen:
            raise DispositionError(f"{'.'.join(name)}: listed twice")
        seen.add(name)
    whole = tuple((n[0], n[1]) for n in _names(document.get("whole_tables", []), 2, "whole_tables"))
    pairs = tuple(
        (n[0], n[1], n[2]) for n in _names(document.get("explicit_pairs", []), 3, "explicit_pairs")
    )
    by_name = {(entry.schema, entry.table, entry.column): entry for entry in entries}
    for entry in entries:
        if not entry.distinct_by:
            continue
        named = by_name.get((entry.schema, entry.table, entry.distinct_by))
        if named is None or named.realdata != "typed":
            raise DispositionError(
                f"{entry.schema}.{entry.table}.{entry.column}: distinct_by {entry.distinct_by!r}"
                " is not a typed column of the same table"
            )
    for pair in pairs:
        if pair not in by_name or by_name[pair].recorder != "deny":
            raise DispositionError(f"{'.'.join(pair)}: an explicit pair has no deny entry")
    shows = {
        name: entry.reason
        for name, entry in by_name.items()
        if entry.recorder == "show" and re.search(regex, entry.column)
    }
    return DispositionTable(
        entries=entries,
        whole_tables=whole,
        column_regex=regex,
        explicit_pairs=pairs,
        shows=shows,
    )


def recorder_denylist(table: DispositionTable | None = None) -> dict[str, object]:
    """The recorder's denylist: the denied pairs, the whole tables, the regex and the shows."""
    table = table or load_dispositions()
    return {
        "column_regex": table.column_regex,
        "whole_tables": sorted(f"{schema}.{name}" for schema, name in table.whole_tables),
        "denied": sorted(
            f"{entry.schema}.{entry.table}.{entry.column}"
            for entry in table.entries
            if entry.recorder == "deny"
        ),
        "shows": sorted(".".join(name) for name in table.shows),
    }


def column_denied(denylist: Mapping[str, Any], table: str, column: str) -> bool:
    """Whether the recorder replaces ``column`` of ``table`` (schema-qualified or public)."""
    schema, _, name = table.rpartition(".")
    qualified = f"{schema or 'public'}.{name}"
    full = f"{qualified}.{column}"
    if full in denylist["shows"]:
        return False
    if full in denylist["denied"] or qualified in denylist["whole_tables"]:
        return True
    return re.search(str(denylist["column_regex"]), column) is not None


def _select_expression(entry: Disposition) -> str:
    column = f'"{entry.column}"'
    if entry.realdata == "typed":
        return column
    if entry.realdata == "vocab":
        listed = ", ".join("'" + value.replace("'", "''") + "'" for value in entry.vocabulary)
        return (
            f"CASE WHEN {column} IS NULL THEN NULL WHEN {column} IN ({listed}) "
            f"THEN {column} ELSE '{OTHER}' END AS {column}"
        )
    if entry.distinct_by:
        return (
            f"CASE WHEN {column} IS NULL THEN NULL"
            f" ELSE '{TEXT_PLACEHOLDER}:' || \"{entry.distinct_by}\"::text END AS {column}"
        )
    is_json = entry.provenance == "jsonb"
    placeholder = f"'[\"{TEXT_PLACEHOLDER}\"]'::jsonb" if is_json else f"'{TEXT_PLACEHOLDER}'"
    return f"CASE WHEN {column} IS NULL THEN NULL ELSE {placeholder} END AS {column}"


def _selected_by_table(table: DispositionTable) -> dict[tuple[str, str], list[Disposition]]:
    by_table: dict[tuple[str, str], list[Disposition]] = {}
    for entry in table.entries:
        if entry.realdata in SELECTING_RULES:
            by_table.setdefault((entry.schema, entry.table), []).append(entry)
    return by_table


def export_selects(table: DispositionTable | None = None) -> dict[tuple[str, str], str]:
    """The bare export SELECT of each table with a selected column, keyed by schema and table.

    Only ``typed``, ``vocab`` and ``presence`` columns are selected; every other column stays.
    """
    table = table or load_dispositions()
    return {
        (schema, name): (
            f"SELECT {', '.join(_select_expression(entry) for entry in selected)}"
            f' FROM "{schema}"."{name}"'
        )
        for (schema, name), selected in _selected_by_table(table).items()
    }


def export_script(table: DispositionTable | None = None) -> str:
    """The real-data export script generated from the table: one ``\\copy`` per exported table.

    Each line wraps the table's ``export_selects()`` SELECT and writes ``<schema>.<table>.csv``
    in the client's working directory, the file name the loader accepts.
    """
    table = table or load_dispositions()
    selects = export_selects(table)
    lines: list[str] = []
    for (schema, name), selected in _selected_by_table(table).items():
        columns = ", ".join(f'"{entry.column}"' for entry in selected)
        lines.append(
            f"\\copy ({selects[(schema, name)]}) TO '{schema}.{name}.csv'"
            f" WITH (FORMAT csv, HEADER true) -- columns: {columns}"
        )
    return "\n".join(lines) + "\n"
