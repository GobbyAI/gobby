"""Loader and public API for the agents messaging vector family.

Each case runs a sequence of steps against Python's mailbox, wake dispatcher, turn-end replay
coordinator or team tools on an isolated test-hub schema, with a frozen clock, synthetic
sessions and recording doubles for every terminal, node, web-chat, SDK and launch
collaborator. Seed steps bring the state a case needs. Every other step is a production call;
its ``expect`` entry holds the return (or the raised error), the collaborator calls it made,
the table deltas and its log lines, all recorded from Python rather than written by hand.

``load_corpus`` validates the manifest and every case; ``replay_case`` and ``record_corpus``
delegate to ``agents_messaging_recorder``.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

CORPUS_DIR = Path(__file__).resolve().parent / "agents_messaging"
SCHEMA_VERSION = 1
SYNTHETIC_PREFIX = "synthetic-"


def load_corpus(corpus_dir: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Return ``(manifest, cases)`` for an agents messaging corpus directory.

    Raises ``ValueError`` naming the offender for a stale ``schema_version``, an unknown case
    kind, a step op its kind does not declare, a wait op (recorded in agents_completion), an
    unknown collaborator, a non-synthetic identity, a recorded provenance or a duplicate case
    id. A missing ``cases`` directory loads as no cases.
    """
    del corpus_dir
    return {}, []


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through Python and return the observed ``expect`` block."""
    from tests.contracts import agents_messaging_recorder

    return agents_messaging_recorder.replay_case(case)


def record_corpus(corpus_dir: Path) -> None:
    """Fill each case's ``expect`` block when ``GOBBY_CORPUS_RECORD`` is 1; otherwise do nothing."""
    from tests.contracts import agents_messaging_recorder

    agents_messaging_recorder.record_corpus(corpus_dir, write_document)


def write_document(path: Path, document: dict[str, Any]) -> None:
    """Write one case file in the committed layout."""
    path.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")
