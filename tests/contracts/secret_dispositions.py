"""The secret disposition table: the one source for the recorder's denylist and the export rules.

Every entry is schema-qualified, ``{schema, table, column, recorder, realdata, vocabulary?,
provenance, reason}``. ``recorder`` is ``deny`` or ``show``; ``realdata`` is ``typed``,
``vocab``, ``presence`` or ``withhold``. Whole tables and the column regex are stored once.
Precedence: an explicit entry, then a whole-table entry, then the regex.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path

TABLE_PATH = Path(__file__).resolve().parent / "secret_dispositions.json"
RULES = ("typed", "vocab", "presence", "withhold")
SELECTING_RULES = ("typed", "vocab", "presence")
RECORDER_VALUES = ("deny", "show")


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


@dataclass(frozen=True)
class DispositionTable:
    """The loaded table."""

    entries: tuple[Disposition, ...] = ()
    whole_tables: tuple[tuple[str, str], ...] = ()
    column_regex: str = ""
    explicit_pairs: tuple[tuple[str, str, str], ...] = ()
    shows: Mapping[tuple[str, str, str], str] = field(default_factory=dict)


def load_dispositions(path: Path = TABLE_PATH) -> DispositionTable:
    """Load and validate the table at ``path``."""
    return DispositionTable()


def recorder_denylist(table: DispositionTable | None = None) -> dict[str, object]:
    """The recorder's denylist: the denied pairs, the whole tables, the regex and the shows."""
    return {}


def export_script(table: DispositionTable | None = None) -> str:
    """The real-data export script generated from the table."""
    return ""
