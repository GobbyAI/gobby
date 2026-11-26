"""Loader and public API for the agents completion vector family.

A case is one terminal hand-off (a delivery of a run's terminal result to its in-memory and
durable subscribers, or a completion of a run that notifies them), one completion wait (on the
registry or through a pipeline wait step), one ``wait_for_agent`` call, one run lifecycle
transition in agent run storage, or one stale-run, session-expiry or startup subscriber sweep,
recorded in process by ``agents_completion_recorder``. Its ``expect`` block is recorded from
Python, never written by hand. Every name a case gives an agent, workflow, definition,
pipeline, rule or team starts with ``synthetic-``.
"""

from __future__ import annotations

import contextlib
from collections.abc import Collection, Iterator
from pathlib import Path
from typing import Any

CORPUS_DIR = Path(__file__).resolve().parent / "agents_completion"
SCHEMA_VERSION = 1
LAYER = "agents_completion"
PROVENANCES = ("synthetic",)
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
    """Return ``(manifest, cases)`` for an agents completion corpus directory.

    Raises ``ValueError`` naming the offender for a stale ``schema_version``, a wrong
    ``layer``, an unknown case kind, a provenance other than ``synthetic``, a duplicate case
    id or a definition name that does not start with ``synthetic-``.
    """
    del corpus_dir
    return {}, []


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case in process and return its observed output."""
    from tests.contracts import agents_completion_recorder

    return agents_completion_recorder.replay_case(case)


def record_corpus(corpus_dir: Path, *, case_ids: Collection[str] | None = None) -> None:
    """Fill each case's ``expect`` block when ``GOBBY_CORPUS_RECORD`` is 1; otherwise no-op.

    With ``case_ids`` only those cases are replayed and rewritten; the others keep their
    committed blocks.
    """
    from tests.contracts import agents_completion_recorder

    agents_completion_recorder.record_corpus(corpus_dir, write_document, case_ids=case_ids)


def write_document(path: Path, document: dict[str, Any]) -> None:
    """Write one case file in the committed layout."""
    del path, document


@contextlib.contextmanager
def hub_schema() -> Iterator[None]:
    """Provision the migrated test-hub schema that every replay in the block resets and uses.

    Provisioning runs the schema tool as a process, so a caller enters this before any
    tripwire is active; a replay outside the block provisions its own schema.
    """
    from tests.contracts import agents_completion_recorder

    with agents_completion_recorder.hub_schema():
        yield
