"""Loader and public API for the sessions lifecycle vector corpus.

Each case runs one sessions lifecycle operation in process: an expiry step or cycle, a
transcript processing cycle, a lineage query, a dropped surface's Python answer or a
remote-owner refusal. The ``expect`` block holds Python's recorded answer, written by the
recorder rather than by hand. ``waivers_fixture.json`` beside the manifest is the fixture copy
of the sessions waiver entries.
"""

from __future__ import annotations

import copy
import json
from pathlib import Path
from typing import Any

CORPUS_DIR = Path(__file__).resolve().parent / "sessions_lifecycle"
SCHEMA_VERSION = 1
LAYER = "sessions_lifecycle"
WAIVERS_FILE = "waivers_fixture.json"
# A dropped surface records Python's answer only: no native expectation.
DROP_KIND = "drop"
DROP_FORBIDDEN_KEYS = ("native",)


def _validate_manifest(manifest_path: Path, manifest: dict[str, Any]) -> None:
    version = manifest.get("schema_version")
    if version != SCHEMA_VERSION:
        raise ValueError(
            f"{manifest_path.name}: schema_version {version!r} is not {SCHEMA_VERSION}"
        )
    layer = manifest.get("layer")
    if layer != LAYER:
        raise ValueError(f"{manifest_path.name}: layer {layer!r} is not {LAYER!r}")
    kinds = {str(kind) for kind in manifest.get("case_kinds", [])}
    undeclared = sorted(set(manifest.get("operations", {})) - kinds)
    if undeclared:
        raise ValueError(f"{manifest_path.name}: operations for undeclared kinds {undeclared}")


def _load_case(case: dict[str, Any], manifest: dict[str, Any]) -> dict[str, Any]:
    case_id = str(case.get("id", "<no id>"))
    kind = case.get("kind")
    if kind not in {str(name) for name in manifest.get("case_kinds", [])}:
        raise ValueError(f"{case_id}: unknown case kind {kind!r}")
    operations = {str(name) for name in manifest.get("operations", {}).get(str(kind), [])}
    operation = case.get("operation")
    if operation not in operations:
        raise ValueError(f"{case_id}: unknown operation {operation!r} for kind {kind!r}")
    if kind == DROP_KIND:
        if not case.get("surface"):
            raise ValueError(f"{case_id}: a drop case must name its dropped surface")
        present = [key for key in DROP_FORBIDDEN_KEYS if key in case]
        if present:
            raise ValueError(f"{case_id}: a drop case carries no {present[0]} expectation")
    return copy.deepcopy(case)


def load_corpus(corpus_dir: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Return ``(manifest, cases)`` for a sessions lifecycle corpus directory.

    Raises ``ValueError`` naming the offender for a stale ``schema_version``, another layer,
    an unknown case kind or operation, a duplicate case id, or a drop case that names no
    surface or carries a native expectation. Cases come back sorted by file name, then in
    list order.
    """
    manifest_path = corpus_dir / "manifest.json"
    manifest = json.loads(manifest_path.read_text())
    _validate_manifest(manifest_path, manifest)
    cases: list[dict[str, Any]] = []
    seen: set[str] = set()
    for path in sorted((corpus_dir / "cases").glob("*.json")):
        for case in json.loads(path.read_text())["cases"]:
            loaded = _load_case(case, manifest)
            if loaded.get("id") in seen:
                raise ValueError(f"{path.name}: duplicate case id {loaded.get('id')!r}")
            seen.add(str(loaded.get("id")))
            cases.append(loaded)
    return manifest, cases


def load_waivers(corpus_dir: Path) -> list[dict[str, Any]]:
    """Return the fixture copy of the sessions waiver entries in ``waivers_fixture.json``."""
    document = json.loads((corpus_dir / WAIVERS_FILE).read_text())
    if document.get("schema_version") != SCHEMA_VERSION:
        raise ValueError(f"{WAIVERS_FILE}: schema_version is not {SCHEMA_VERSION}")
    entries = document.get("entries")
    if not isinstance(entries, list):
        raise ValueError(f"{WAIVERS_FILE}: entries must be a list")
    return copy.deepcopy(entries)


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through the Python sessions lifecycle and return the observed answer."""
    from tests.contracts import sessions_lifecycle_recorder

    return sessions_lifecycle_recorder.replay_case(case)


def record_corpus(corpus_dir: Path) -> None:
    """Fill each case's ``expect`` block when ``GOBBY_CORPUS_RECORD`` is 1; otherwise do nothing."""
    from tests.contracts import sessions_lifecycle_recorder

    sessions_lifecycle_recorder.record_corpus(corpus_dir, load_corpus, write_document)


def write_document(path: Path, document: dict[str, Any]) -> None:
    """Write one case file in the committed layout."""
    path.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")
