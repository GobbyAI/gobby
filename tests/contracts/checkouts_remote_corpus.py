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
import json
from collections.abc import Collection, Iterator, Mapping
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
    manifest_path = corpus_dir / "manifest.json"
    manifest: dict[str, Any] = json.loads(manifest_path.read_text())
    _validate_manifest(manifest_path, manifest)
    kinds = {str(kind) for kind in manifest.get("case_kinds", [])}
    cases: list[dict[str, Any]] = []
    seen: set[str] = set()
    for path in sorted((corpus_dir / "cases").glob("*.json")):
        for case in json.loads(path.read_text())["cases"]:
            _validate_case(case, kinds)
            if case["id"] in seen:
                raise ValueError(f"{path.name}: duplicate case id {case['id']!r}")
            seen.add(case["id"])
            cases.append(case)
    return manifest, cases


def _names(value: object) -> Iterator[str]:
    """Every string a ``NAME_KEYS`` key holds, at any depth of ``value``."""
    if isinstance(value, Mapping):
        for key, item in value.items():
            if key in NAME_KEYS and isinstance(item, str):
                yield item
            yield from _names(item)
    elif isinstance(value, list):
        for item in value:
            yield from _names(item)


def _validate_manifest(manifest_path: Path, manifest: Mapping[str, Any]) -> None:
    version = manifest.get("schema_version")
    if version != SCHEMA_VERSION:
        raise ValueError(
            f"{manifest_path.name}: schema_version {version!r} is not {SCHEMA_VERSION}"
        )
    layer = manifest.get("layer")
    if layer != LAYER:
        raise ValueError(f"{manifest_path.name}: layer {layer!r} is not {LAYER!r}")


def _validate_case(case: Mapping[str, Any], kinds: set[str]) -> None:
    case_id = str(case.get("id", "<no id>"))
    kind = case.get("kind")
    if kind not in kinds:
        raise ValueError(f"{case_id}: unknown case kind {kind!r}")
    provenance = case.get("provenance")
    if provenance not in PROVENANCES:
        raise ValueError(f"{case_id}: provenance {provenance!r} is not one of {PROVENANCES}")
    for name in _names(case):
        if name != "default" and not name.startswith(SYNTHETIC_PREFIX):
            raise ValueError(f"{case_id}: name {name!r} is not synthetic")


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
    path.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")


@contextlib.contextmanager
def hub_schema() -> Iterator[None]:
    """Provision the migrated test-hub schema that every replay in the block resets and uses.

    Provisioning runs the schema tool as a process, so a caller enters this before any
    tripwire is active; a replay outside the block provisions its own schema.
    """
    from tests.contracts import checkouts_remote_recorder

    with checkouts_remote_recorder.hub_schema():
        yield
