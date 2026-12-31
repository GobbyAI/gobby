"""Shared helpers for the sessions transcripts recorder and its replay modules.

- ``to_json`` and ``normalize_paths`` turn a replay answer into its committed JSON form.
- ``case_text``, ``case_cli_format`` and ``parse_case`` read a case's transcript the way the
  full-file processing path does: UTF-8 text split on line feeds only, through the CLI
  format's parser ``parse_lines``.
- ``write_files`` lays a case's declared files out under its temporary home, each with an
  mtime a fixed number of days before ``vector_clock.FIXED_INSTANT``.
- ``redact`` replaces values that change per run (sidecar generations, inode and device
  numbers, wall-clock mtimes) with a placeholder naming the key.
"""

from __future__ import annotations

import dataclasses
import gzip
import hashlib
import io
import os
from collections.abc import Iterable, Mapping
from datetime import date, datetime
from enum import Enum
from pathlib import Path
from typing import Any

from gobby.sessions.transcripts import get_parser
from gobby.sessions.transcripts.base import ParsedGroupEnd, ParsedMessage, TranscriptRecord
from tests.contracts.vector_clock import FIXED_INSTANT

SESSION_ID = "synthetic-session"
SECONDS_PER_DAY = 24 * 60 * 60


def to_json(value: Any) -> Any:
    """The JSON form of a replay answer: what ``json.loads`` of its dump would return."""
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return {
            field.name: to_json(getattr(value, field.name)) for field in dataclasses.fields(value)
        }
    if isinstance(value, Mapping):
        return {str(key): to_json(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [to_json(item) for item in value]
    if isinstance(value, (set, frozenset)):
        return sorted(to_json(item) for item in value)
    if isinstance(value, (datetime, date)):
        return value.isoformat()
    if isinstance(value, Enum):
        return to_json(value.value)
    if isinstance(value, Path):
        return str(value)
    if isinstance(value, bytes):
        return value.decode("utf-8", errors="replace")
    return value


def normalize_paths(value: Any, replacements: Mapping[str, str]) -> Any:
    """Replace each machine-specific path prefix in every string of ``value``."""
    if isinstance(value, str):
        for prefix, placeholder in replacements.items():
            value = value.replace(prefix, placeholder)
        return value
    if isinstance(value, dict):
        return {
            normalize_paths(key, replacements): normalize_paths(item, replacements)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [normalize_paths(item, replacements) for item in value]
    return value


def redact(value: Any, keys: Iterable[str]) -> Any:
    """Replace the value of every mapping key in ``keys`` with ``<key>``, recursively."""
    names = frozenset(keys)
    if isinstance(value, Mapping):
        return {
            key: (f"<{key}>" if key in names else redact(item, names))
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [redact(item, names) for item in value]
    return value


def case_text(case: Mapping[str, Any]) -> str:
    """The case's transcript text: its fixture file, or the synthetic case's own ``text``."""
    fixture_path = case.get("fixture_path")
    if fixture_path is not None:
        return Path(str(fixture_path)).read_text(encoding="utf-8")
    text = case.get("text")
    if not isinstance(text, str):
        raise ValueError(f"{case.get('id')}: a synthetic case needs its transcript 'text'")
    return text


def case_cli_format(case: Mapping[str, Any]) -> str:
    cli_format = case.get("cli_format")
    if not isinstance(cli_format, str):
        raise ValueError(f"{case.get('id')}: the case resolves no 'cli_format'")
    return cli_format


def parse_case(case: Mapping[str, Any]) -> list[TranscriptRecord]:
    """Parse the case's text as the full-file processing path does: LF-only lines."""
    parser = get_parser(
        case_cli_format(case),
        session_id=str(case.get("session_id", SESSION_ID)),
        transcript_path=case.get("fixture_path"),
    )
    lines = list(io.StringIO(case_text(case)))
    return list(parser.parse_lines(lines, start_index=0))


def record_json(record: TranscriptRecord) -> dict[str, Any]:
    if isinstance(record, ParsedMessage):
        kind = "message"
    elif isinstance(record, ParsedGroupEnd):
        kind = "group_end"
    else:
        kind = "tool_event"
    return {"record": kind, **to_json(record)}


def fixed_mtime(age_days: float = 0) -> float:
    """A POSIX mtime ``age_days`` before the vector clock's fixed instant."""
    return FIXED_INSTANT.timestamp() - age_days * SECONDS_PER_DAY


def fixed_mtime_ns(age_days: float = 0) -> int:
    return int(fixed_mtime(age_days)) * 1_000_000_000


def home_path(home: Path, relative: str) -> Path:
    """``relative`` under the case home; an absolute or ``..`` path is refused."""
    parts = Path(relative).parts
    if Path(relative).is_absolute() or ".." in parts:
        raise ValueError(f"case path {relative!r} escapes the case home")
    return home.joinpath(*parts)


def write_files(home: Path, files: Iterable[Mapping[str, Any]]) -> None:
    """Write each declared file under ``home``.

    An entry names its ``path`` and one body: ``text`` (UTF-8), ``gzip_text`` (gzip of the
    UTF-8 text), ``truncated_gzip_text`` (that gzip cut to half its length), ``raw_text``
    (the UTF-8 bytes of a file that is not gzip) or ``symlink_to`` (another case path). Each
    regular file's mtime is ``age_days`` (default 0) before the fixed instant.
    """
    for entry in files:
        path = home_path(home, str(entry["path"]))
        path.parent.mkdir(parents=True, exist_ok=True)
        if "symlink_to" in entry:
            path.symlink_to(home_path(home, str(entry["symlink_to"])))
            continue
        if "text" in entry:
            path.write_bytes(str(entry["text"]).encode("utf-8"))
        elif "gzip_text" in entry:
            path.write_bytes(gzip.compress(str(entry["gzip_text"]).encode("utf-8"), mtime=0))
        elif "truncated_gzip_text" in entry:
            body = gzip.compress(str(entry["truncated_gzip_text"]).encode("utf-8"), mtime=0)
            path.write_bytes(body[: len(body) // 2])
        elif "raw_text" in entry:
            path.write_bytes(str(entry["raw_text"]).encode("utf-8"))
        else:
            raise ValueError(f"case file {entry['path']!r} declares no body")
        mtime = fixed_mtime(float(entry.get("age_days", 0)))
        os.utime(path, (mtime, mtime))


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def tree(root: Path) -> list[str]:
    """Every file and symlink under ``root``, as sorted POSIX paths relative to it."""
    if not root.exists():
        return []
    return sorted(
        path.relative_to(root).as_posix()
        for path in root.rglob("*")
        if path.is_file() or path.is_symlink()
    )
