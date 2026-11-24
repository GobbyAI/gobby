"""Loader and public API for the sessions transcripts vector corpus.

Each case runs one transcript operation (parse, normalize, statistics, token events, window,
search, index, status, path discovery, archive, observation, cursor, Codex compact boundary or
the live processor) over a provider fixture or a synthesized input, in process. The ``expect``
block holds Python's recorded answer, written by the recorder rather than by hand.

This module is a signature-level stub. Every function returns an empty value and reads
nothing from disk, so the contract tests fail on their assertions until the loader and the
recorder are implemented.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

CORPUS_DIR = Path(__file__).resolve().parent / "sessions_transcripts"
SCHEMA_VERSION = 1


def load_corpus(corpus_dir: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Return ``(manifest, cases)`` for a sessions transcripts corpus directory.

    Raises ``ValueError`` naming the offender for a stale ``schema_version``, an unknown case
    kind, edge case or fixture, a duplicate case id, an unknown provenance, or a fixture whose
    file escapes the corpus directory, names an unknown CLI format or fails its pinned hash.
    """
    return {}, []


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through the Python transcript stack and return the observed answer."""
    return {}


def record_corpus(corpus_dir: Path) -> None:
    """Fill each case's ``expect`` block when ``GOBBY_CORPUS_RECORD`` is 1; otherwise do nothing."""
    return None
