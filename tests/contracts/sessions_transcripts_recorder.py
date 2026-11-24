"""Recorder for the sessions transcripts vector corpus.

Each case runs in process under a temporary ``HOME`` and ``GOBBY_HOME``, after the vector
harness resets process globals, with the transcript parser modules' wall clock frozen at
``vector_clock.FIXED_INSTANT``. The parsers read ``datetime.now`` for a record without a
timestamp, and ``vector_clock.frozen_clock`` patches only ``utc_now``, ``asyncio.sleep`` and
``time.monotonic``, so this module replaces each parser module's ``datetime`` name with a
subclass whose ``now`` reads the fixed instant.

``replay_case`` returns the JSON form of the answer (ISO 8601 strings, lists, string keys) so a
recorded ``expect`` block read back from disk compares equal to a fresh replay. Paths under the
case's fixture directory or its temporary home are written as ``<fixtures>`` and ``<home>``.

``GOBBY_CORPUS_RECORD=1`` writes each replay into the raw case file's ``expect`` block; the
loader's resolved keys never reach the committed JSON.
"""

from __future__ import annotations

import contextlib
import dataclasses
import importlib
import io
import json
import os
import pkgutil
import tempfile
import types
from collections.abc import Callable, Iterator, Mapping
from datetime import date, datetime, tzinfo
from enum import Enum
from pathlib import Path
from typing import Any
from unittest import mock

import gobby.sessions.transcripts as transcripts_package
from gobby.sessions.transcripts import get_parser
from gobby.sessions.transcripts.base import ParsedMessage, ParsedToolEvent
from tests.contracts.vector_clock import FIXED_INSTANT
from tests.contracts.vector_support import reset_process_globals

RECORD_ENV = "GOBBY_CORPUS_RECORD"
SESSION_ID = "synthetic-session"
FIXTURES_PLACEHOLDER = "<fixtures>"
HOME_PLACEHOLDER = "<home>"

Loader = Callable[[Path], tuple[dict[str, Any], list[dict[str, Any]]]]
Writer = Callable[[Path, dict[str, Any]], None]


class _FrozenDatetime(datetime):
    """``datetime`` whose ``now`` reads the vector clock's fixed instant."""

    @classmethod
    def now(cls, tz: tzinfo | None = None) -> _FrozenDatetime:
        instant = FIXED_INSTANT.astimezone(tz) if tz is not None else FIXED_INSTANT
        if tz is None:
            instant = instant.replace(tzinfo=None)
        return cls.fromisoformat(instant.isoformat())


def _parser_modules() -> list[types.ModuleType]:
    """Every transcript parser module that binds the real ``datetime`` class."""
    modules = [transcripts_package]
    for info in pkgutil.iter_modules(transcripts_package.__path__):
        modules.append(importlib.import_module(f"{transcripts_package.__name__}.{info.name}"))
    return [module for module in modules if getattr(module, "datetime", None) is datetime]


@contextlib.contextmanager
def frozen_parser_clock() -> Iterator[None]:
    """Replace each parser module's ``datetime`` name with the frozen subclass."""
    with contextlib.ExitStack() as stack:
        for module in _parser_modules():
            stack.enter_context(mock.patch.object(module, "datetime", _FrozenDatetime))
        yield


@contextlib.contextmanager
def case_home() -> Iterator[Path]:
    """A temporary ``HOME`` and ``GOBBY_HOME`` for one case, removed on exit."""
    with tempfile.TemporaryDirectory(prefix="gobby-transcripts-case-") as raw:
        home = Path(raw).resolve()
        gobby_home = home / ".gobby"
        gobby_home.mkdir()
        with mock.patch.dict(os.environ, {"HOME": str(home), "GOBBY_HOME": str(gobby_home)}):
            yield home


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
        return {key: normalize_paths(item, replacements) for key, item in value.items()}
    if isinstance(value, list):
        return [normalize_paths(item, replacements) for item in value]
    return value


def _case_text(case: Mapping[str, Any]) -> str:
    """The case's transcript text: its fixture file, or the synthetic case's own ``text``."""
    fixture_path = case.get("fixture_path")
    if fixture_path is not None:
        return Path(str(fixture_path)).read_text(encoding="utf-8")
    text = case.get("text")
    if not isinstance(text, str):
        raise ValueError(f"{case.get('id')}: a synthetic case needs its transcript 'text'")
    return text


def _cli_format(case: Mapping[str, Any]) -> str:
    cli_format = case.get("cli_format")
    if not isinstance(cli_format, str):
        raise ValueError(f"{case.get('id')}: the case resolves no 'cli_format'")
    return cli_format


def _record_json(record: ParsedMessage | ParsedToolEvent) -> dict[str, Any]:
    kind = "message" if isinstance(record, ParsedMessage) else "tool_event"
    return {"record": kind, **to_json(record)}


def replay_parsed(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    """Parse the case's text as the full-file processing path does: LF-only lines."""
    parser = get_parser(
        _cli_format(case),
        session_id=str(case.get("session_id", SESSION_ID)),
        transcript_path=case.get("fixture_path"),
    )
    lines = list(io.StringIO(_case_text(case)))
    records = parser.parse_lines(lines, start_index=0)
    return {"records": [_record_json(record) for record in records]}


REPLAYS: dict[str, Callable[[Mapping[str, Any], Path], dict[str, Any]]] = {
    "parsed": replay_parsed,
}


def replay_case(case: Mapping[str, Any]) -> dict[str, Any]:
    """Run one loaded case in process and return its normalized JSON answer."""
    kind = str(case.get("kind"))
    replay = REPLAYS.get(kind)
    if replay is None:
        raise ValueError(f"{case.get('id')}: the recorder has no replay for case kind {kind!r}")
    reset_process_globals()
    replacements: dict[str, str] = {}
    fixture_path = case.get("fixture_path")
    if fixture_path is not None:
        replacements[str(Path(str(fixture_path)).parent)] = FIXTURES_PLACEHOLDER
    with case_home() as home, frozen_parser_clock():
        replacements[str(home)] = HOME_PLACEHOLDER
        answer = to_json(replay(case, home))
    normalized = normalize_paths(answer, replacements)
    if not isinstance(normalized, dict):
        raise TypeError(f"{case.get('id')}: a replay answer must be a JSON object")
    return normalized


def record_corpus(corpus_dir: Path, load: Loader, writer: Writer) -> None:
    """Fill each case's ``expect`` block with a fresh replay of the loaded case.

    Runs only when ``GOBBY_CORPUS_RECORD`` is 1; otherwise the corpus files are left unchanged.
    """
    if os.environ.get(RECORD_ENV) != "1":
        return
    _manifest, cases = load(corpus_dir)
    loaded = {str(case["id"]): case for case in cases}
    for path in sorted((corpus_dir / "cases").glob("*.json")):
        document = json.loads(path.read_text())
        for case in document["cases"]:
            case["expect"] = replay_case(loaded[str(case["id"])])
        writer(path, document)
