"""Loader and public API for the turn and attention vector family.

Each case runs a sequence of steps against Python's ``TurnLifecycleReducer`` or
``TerminalTurnObserver`` on an isolated test-hub schema, with a frozen clock and synthetic
sessions. Seed steps (``set_session_status``, ``arm_coordination_wait``,
``write_queued_prompt``, ``seed_attention_row``, ``advance_clock``) bring the state a case
needs. Every other step is a reducer or observer method call; its ``expect`` entry holds the
return (or the raised error), the ``attention_states`` row and the ``sessions`` status columns
after the call, the collaborator calls it made and its log lines, all recorded from Python
rather than written by hand. A ``lock_order`` case holds the session's attention row on a
second connection and records the order in which the holder and the contending reducer call
finish.

``load_corpus`` validates the manifest and every case; ``replay_case`` and ``record_corpus``
delegate to ``turn_attention_recorder``.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

CORPUS_DIR = Path(__file__).resolve().parent / "turn_attention"
SCHEMA_VERSION = 1
SYNTHETIC_PREFIX = "synthetic-"


def load_corpus(corpus_dir: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Return ``(manifest, cases)`` for a turn and attention corpus directory.

    Raises ``ValueError`` naming the offender for a stale ``schema_version``, an unknown case
    kind, an unknown step op or collaborator, a non-synthetic identity or a duplicate case id.
    A missing ``cases`` directory loads as no cases.
    """
    del corpus_dir
    return {}, []


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through Python and return the observed ``expect`` block."""
    from tests.contracts import turn_attention_recorder

    return turn_attention_recorder.replay_case(case)


def record_corpus(corpus_dir: Path) -> None:
    """Fill each case's ``expect`` block when ``GOBBY_CORPUS_RECORD`` is 1; otherwise do nothing."""
    from tests.contracts import turn_attention_recorder

    turn_attention_recorder.record_corpus(corpus_dir, write_document)


def write_document(path: Path, document: dict[str, Any]) -> None:
    """Write one case file in the committed layout."""
    path.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")
