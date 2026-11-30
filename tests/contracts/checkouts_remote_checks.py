"""Shared case checks for the remote checkout family's test modules.

A required case is a kind plus the production seam (``module[:object]``, attribute) it
exercises; the generic helpers (seam resolution, the broken seam, tripwires) come from the
agents launch checks. The lookups here read the remote checkout corpus.

A case's ``input`` holds the call (``tool`` and ``args`` for a wrapped tool, or the status
or read call's own arguments) and, where the case scripts the node, ``script`` with the
scripted reply or the routing ``code`` and its delivery ``stage``.

A recorded ``expect`` block holds:

- ``result``: the call's return value, or ``error`` (``type`` and ``message``) when it raised;
- ``frames``: every node command the double recorded, each a ``machine_id``, ``command``,
  ``payload`` and ``timeout_ms``;
- ``rows``: the rows of ``worktrees``, ``clones`` and ``sessions`` after the call;
- ``delivery``: for a checkout read, the delivery's ``latched`` code (``None`` when open).
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

from tests.contracts import checkouts_remote_corpus
from tests.contracts.agents_launch_checks import BROKEN_PATH, PathBrokenError

CORPUS_DIR = Path(__file__).resolve().parent / "checkouts_remote"

MERGE = "workspace.merge"
REMOVE = "workspace.remove"
STATUS = "checkout.status"
READ = "checkout.read"
"""Node commands the double records."""


def committed() -> tuple[dict[str, Any], list[dict[str, Any]]]:
    return checkouts_remote_corpus.load_corpus(CORPUS_DIR)


def find_case(case_id: str) -> dict[str, Any] | None:
    _manifest, cases = committed()
    return next((case for case in cases if case.get("id") == case_id), None)


def outcome(case: dict[str, Any]) -> object:
    """Replay ``case``, answering ``BROKEN_PATH`` when a broken seam ran."""
    try:
        return checkouts_remote_corpus.replay_case(case)
    except PathBrokenError:
        return BROKEN_PATH


def expect_of(case_id: str) -> dict[str, Any]:
    """The recorded output of ``case_id``, asserting first that the corpus holds the case."""
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    expect: dict[str, Any] = case.get("expect", {})
    return expect


def input_of(case_id: str) -> dict[str, Any]:
    """The input of ``case_id``, asserting first that the corpus holds the case."""
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    case_input: dict[str, Any] = case.get("input", {})
    return case_input


def input_at(case_id: str, path: tuple[str, ...]) -> object:
    """The value at ``path`` in the input of ``case_id``."""
    value: object = input_of(case_id)
    for key in path:
        assert isinstance(value, Mapping), f"{case_id} input has no {'.'.join(path)}"
        value = value.get(key)
    return value


def frames_of(expect: Mapping[str, Any], command: str | None = None) -> list[dict[str, Any]]:
    """The recorded frames, or only those sending ``command``."""
    frames: list[dict[str, Any]] = expect.get("frames", [])
    return [frame for frame in frames if command is None or frame.get("command") == command]


def rows_of(expect: Mapping[str, Any], table: str) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = (expect.get("rows") or {}).get(table, [])
    return rows


def result_of(expect: Mapping[str, Any]) -> Any:
    return expect.get("result")


def error_type(expect: Mapping[str, Any]) -> object:
    return (expect.get("error") or {}).get("type")


def error_code(expect: Mapping[str, Any]) -> object:
    """The ``error_code`` of a recorded result, or ``None`` when it carries none."""
    result = result_of(expect)
    return result.get("error_code") if isinstance(result, Mapping) else None


def recorded_codes(cases: list[dict[str, Any]]) -> set[str]:
    """Every ``error_code`` a recorded result carries, across ``cases``."""
    return {
        str(code) for case in cases if (code := error_code(case.get("expect") or {})) is not None
    }


def cannot_record_codes(manifest: Mapping[str, Any]) -> set[str]:
    """Codes the manifest lists as not recordable, each with a reason."""
    return {
        str(entry.get("code"))
        for entry in manifest.get("cannot_record", [])
        if entry.get("code") and entry.get("reason")
    }
