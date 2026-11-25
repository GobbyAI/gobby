"""Loader and public API for the sessions lifecycle vector corpus.

Each case runs one sessions lifecycle operation in process: an expiry step or cycle, a
transcript processing cycle, a lineage query, a dropped surface's Python answer or a
remote-owner refusal. The ``expect`` block holds Python's recorded answer, written by the
recorder rather than by hand. ``waivers_fixture.json`` beside the manifest is the fixture copy
of the sessions waiver entries.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

CORPUS_DIR = Path(__file__).resolve().parent / "sessions_lifecycle"
SCHEMA_VERSION = 1
LAYER = "sessions_lifecycle"
WAIVERS_FILE = "waivers_fixture.json"


def load_corpus(corpus_dir: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Return ``(manifest, cases)`` for a sessions lifecycle corpus directory."""
    return {}, []


def load_waivers(corpus_dir: Path) -> list[dict[str, Any]]:
    """Return the fixture copy of the sessions waiver entries in ``waivers_fixture.json``."""
    return []


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through the Python sessions lifecycle and return the observed answer."""
    return {}


def record_corpus(corpus_dir: Path) -> None:
    """Fill each case's ``expect`` block when ``GOBBY_CORPUS_RECORD`` is 1; otherwise do nothing."""
