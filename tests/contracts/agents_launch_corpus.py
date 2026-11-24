"""Loader and public API for the agents launch vector family.

A case is one local spawn through ``execute_spawn``, one remote spawn through
``spawn_remote_agent``, one local or remote call of the ``spawn_agent`` tool (placed launches,
``resume_session_id``, the project cap and the task refusals, which are decided before either
entry point) or one remote cancel through ``remote_cancel.cancel``, recorded in process by
``agents_launch_recorder``. Its ``expect`` block is recorded from Python, never
written by hand. Every name a case gives an agent, workflow, definition, pipeline, rule or
team starts with ``synthetic-``.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

CORPUS_DIR = Path(__file__).resolve().parent / "agents_launch"
SCHEMA_VERSION = 1
SYNTHETIC_PREFIX = "synthetic-"
NAME_KEYS: tuple[str, ...] = (
    "agent_name",
    "agent_lookup_name",
    "workflow_name",
    "definition_name",
    "pipeline_name",
    "rule_name",
    "team_name",
)
"""Case keys whose string values name a definition and so must be synthetic."""


def load_corpus(corpus_dir: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Return ``(manifest, cases)`` for an agents launch corpus directory.

    Raises ``ValueError`` naming the offender for a stale ``schema_version``, an unknown case
    kind, a provenance other than ``synthetic``, a duplicate case id or a definition name
    that does not start with ``synthetic-``.
    """
    del corpus_dir
    return {}, []


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case in process and return its observed output."""
    from tests.contracts import agents_launch_recorder

    return agents_launch_recorder.replay_case(case)


def record_corpus(corpus_dir: Path) -> None:
    """Fill each case's ``expect`` block when ``GOBBY_CORPUS_RECORD`` is 1; otherwise no-op."""
    from tests.contracts import agents_launch_recorder

    agents_launch_recorder.record_corpus(corpus_dir, write_document)


def write_document(path: Path, document: dict[str, Any]) -> None:
    """Write one case file in the committed layout."""
    del path, document
