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
The replays live in ``sessions_transcripts_replay_records`` (parse, normalize, statistics,
token events, observations), ``sessions_transcripts_replay_files`` (paths, archives,
indexes), ``sessions_transcripts_replay_windows`` (windows, search, status),
``sessions_transcripts_replay_cursors`` (cursors, Codex compact boundaries) and
``sessions_transcripts_replay_processor`` (the live message processor).

``GOBBY_CORPUS_RECORD=1`` writes each replay into the raw case file's ``expect`` block; the
loader's resolved keys never reach the committed JSON.
"""

from __future__ import annotations

import contextlib
import importlib
import json
import os
import pkgutil
import tempfile
import types
from collections.abc import Callable, Iterator, Mapping
from datetime import datetime, tzinfo
from pathlib import Path
from typing import Any
from unittest import mock

import gobby.sessions.transcripts as transcripts_package
from tests.contracts.sessions_transcripts_replay_cursors import (
    replay_compact_boundary,
    replay_cursor,
)
from tests.contracts.sessions_transcripts_replay_files import (
    replay_archive,
    replay_index,
    replay_path,
)
from tests.contracts.sessions_transcripts_replay_processor import replay_processor
from tests.contracts.sessions_transcripts_replay_records import (
    replay_normalized,
    replay_observation,
    replay_parsed,
    replay_statistics,
    replay_token_event,
)
from tests.contracts.sessions_transcripts_replay_windows import (
    replay_search,
    replay_status,
    replay_window,
)
from tests.contracts.sessions_transcripts_support import normalize_paths, to_json
from tests.contracts.vector_clock import FIXED_INSTANT
from tests.contracts.vector_support import reset_process_globals

RECORD_ENV = "GOBBY_CORPUS_RECORD"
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
    """A temporary ``HOME``, ``GOBBY_HOME`` and logging directory for one case.

    The parser error log resolves its directory from ``GOBBY_LOGGING_DIR`` before the
    process's configured logging directory, so pointing it under the case home keeps a
    replay's unknown-block and malformed-line entries out of the real logs.
    """
    with tempfile.TemporaryDirectory(prefix="gobby-transcripts-case-") as raw:
        home = Path(raw).resolve()
        gobby_home = home / ".gobby"
        gobby_home.mkdir()
        environment = {
            "HOME": str(home),
            "GOBBY_HOME": str(gobby_home),
            "GOBBY_LOGGING_DIR": str(gobby_home / "logs"),
        }
        with mock.patch.dict(os.environ, environment):
            yield home


REPLAYS: dict[str, Callable[[Mapping[str, Any], Path], dict[str, Any]]] = {
    "parsed": replay_parsed,
    "normalized": replay_normalized,
    "statistics": replay_statistics,
    "token_event": replay_token_event,
    "observation": replay_observation,
    "path": replay_path,
    "archive": replay_archive,
    "index": replay_index,
    "window": replay_window,
    "search": replay_search,
    "status": replay_status,
    "cursor": replay_cursor,
    "compact_boundary": replay_compact_boundary,
    "processor": replay_processor,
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
