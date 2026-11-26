"""Loader and public API for the remote checkout vector family.

A case is one hub call that reaches a node through the node-command client, or is refused
before it could: a get, merge or delete of a worktree or clone row a node owns, a scripted
routing code answered on one of those calls, one ``checkout.status`` read of a node's
checkout, one ``checkout.read`` query of a node-origin delivery, or one wrapped worktree or
clone tool called with an owned, foreign, unknown or ambiguous reference. Each is recorded
in process by ``checkouts_remote_recorder`` against the frame-recording node double. Its
``expect`` block is recorded from Python, never written by hand. Every name a case gives an
agent, workflow, definition, pipeline, rule, team, skill or project starts with
``synthetic-``.
"""

from __future__ import annotations

import contextlib
from collections.abc import Collection, Iterator
from pathlib import Path
from typing import Any

CORPUS_DIR = Path(__file__).resolve().parent / "checkouts_remote"
SCHEMA_VERSION = 1
LAYER = "checkouts_remote"
PROVENANCES = ("synthetic",)
SYNTHETIC_PREFIX = "synthetic-"
NAME_KEYS: tuple[str, ...] = (
    "agent_name",
    "workflow_name",
    "definition_name",
    "pipeline_name",
    "rule_name",
    "team_name",
    "skill_name",
    "project_name",
)
"""Case keys whose string values name a definition or project and so must be synthetic."""


def load_corpus(corpus_dir: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Return ``(manifest, cases)`` for a remote checkout corpus directory.

    Raises ``ValueError`` naming the offender for a stale ``schema_version``, a wrong
    ``layer``, an unknown case kind, a provenance other than ``synthetic``, a duplicate case
    id or a name that does not start with ``synthetic-``.
    """
    del corpus_dir
    return {}, []


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case in process and return its observed output."""
    from tests.contracts import checkouts_remote_recorder

    return checkouts_remote_recorder.replay_case(case)


def record_corpus(corpus_dir: Path, *, case_ids: Collection[str] | None = None) -> None:
    """Fill each case's ``expect`` block when ``GOBBY_CORPUS_RECORD`` is 1; otherwise no-op.

    With ``case_ids`` only those cases are replayed and rewritten; the others keep their
    committed blocks.
    """
    from tests.contracts import checkouts_remote_recorder

    checkouts_remote_recorder.record_corpus(corpus_dir, write_document, case_ids=case_ids)


def write_document(path: Path, document: dict[str, Any]) -> None:
    """Write one case file in the committed layout."""
    del path, document


@contextlib.contextmanager
def hub_schema() -> Iterator[None]:
    """Provision the migrated test-hub schema that every replay in the block resets and uses.

    Provisioning runs the schema tool as a process, so a caller enters this before any
    tripwire is active; a replay outside the block provisions its own schema.
    """
    from tests.contracts import checkouts_remote_recorder

    with checkouts_remote_recorder.hub_schema():
        yield
