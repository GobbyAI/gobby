"""Loader and public API for the sessions transcripts vector corpus.

Each case runs one transcript operation (parse, normalize, statistics, token events, window,
search, index, status, path discovery, archive, observation, cursor, Codex compact boundary or
the live processor) over a provider fixture or a synthesized input, in process. The ``expect``
block holds Python's recorded answer, written by the recorder rather than by hand.

The loader resolves each case's fixture: a loaded case carries ``fixture_path`` (absolute) and
``cli_format`` from its manifest fixture entry, so ``replay_case`` needs no corpus directory.
``fixture_path`` exists only on loaded cases; the recorder writes ``expect`` into the raw case
files.
"""

from __future__ import annotations

import copy
import hashlib
import json
from pathlib import Path
from typing import Any

from gobby.sessions.transcripts import PARSER_REGISTRY

CORPUS_DIR = Path(__file__).resolve().parent / "sessions_transcripts"
SCHEMA_VERSION = 1
LAYER = "sessions_transcripts"
PROVENANCES = ("provider_fixture", "synthetic")
# Keys the loader adds to a loaded case; a committed case file may not carry them.
LOADER_KEYS = ("fixture_path",)


def _validate_manifest(manifest_path: Path, manifest: dict[str, Any]) -> None:
    version = manifest.get("schema_version")
    if version != SCHEMA_VERSION:
        raise ValueError(
            f"{manifest_path.name}: schema_version {version!r} is not {SCHEMA_VERSION}"
        )
    layer = manifest.get("layer")
    if layer != LAYER:
        raise ValueError(f"{manifest_path.name}: layer {layer!r} is not {LAYER!r}")
    unknown = sorted({str(name) for name in manifest.get("cli_formats", [])} - set(PARSER_REGISTRY))
    if unknown:
        raise ValueError(f"{manifest_path.name}: no transcript parser registers {unknown}")


def _resolve_fixtures(corpus_dir: Path, manifest: dict[str, Any]) -> dict[str, dict[str, str]]:
    """Return each fixture's absolute path and CLI format, checked against the manifest."""
    root = corpus_dir.resolve()
    formats = {str(name) for name in manifest.get("cli_formats", [])}
    resolved: dict[str, dict[str, str]] = {}
    for name, entry in sorted(manifest.get("fixtures", {}).items()):
        relative = str(entry.get("path", ""))
        path = (root / relative).resolve()
        if not path.is_relative_to(root):
            raise ValueError(f"fixture {name!r}: path {relative!r} escapes {root}")
        if not path.is_file():
            raise ValueError(f"fixture {name!r}: {relative!r} is not a file")
        cli_format = str(entry.get("cli_format"))
        if cli_format not in formats:
            raise ValueError(
                f"fixture {name!r}: CLI format {cli_format!r} is not one of {sorted(formats)}"
            )
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        if digest != entry.get("sha256"):
            raise ValueError(
                f"fixture {name!r}: sha256 {digest} does not match the pinned "
                f"{entry.get('sha256')!r}"
            )
        resolved[str(name)] = {"fixture_path": str(path), "cli_format": cli_format}
    return resolved


def _load_case(
    case: dict[str, Any],
    manifest: dict[str, Any],
    fixtures: dict[str, dict[str, str]],
) -> dict[str, Any]:
    case_id = str(case.get("id", "<no id>"))
    kind = case.get("kind")
    if kind not in {str(name) for name in manifest.get("case_kinds", [])}:
        raise ValueError(f"{case_id}: unknown case kind {kind!r}")
    provenance = case.get("provenance")
    if provenance not in PROVENANCES:
        raise ValueError(f"{case_id}: unknown provenance {provenance!r}")
    edge_case = case.get("edge_case")
    if edge_case is not None and edge_case not in manifest.get("edge_cases", []):
        raise ValueError(f"{case_id}: unknown edge case {edge_case!r}")
    for key in LOADER_KEYS:
        if key in case:
            raise ValueError(f"{case_id}: {key!r} is set by the loader, not by a case file")
    loaded = copy.deepcopy(case)
    fixture = case.get("fixture")
    if fixture is None:
        if provenance == "provider_fixture":
            raise ValueError(f"{case_id}: a provider_fixture case must name its fixture")
        return loaded
    if fixture not in fixtures:
        raise ValueError(f"{case_id}: unknown fixture {fixture!r}")
    entry = fixtures[str(fixture)]
    declared = case.get("cli_format")
    if declared is not None and declared != entry["cli_format"]:
        raise ValueError(
            f"{case_id}: CLI format {declared!r} differs from fixture {fixture!r}'s "
            f"{entry['cli_format']!r}"
        )
    loaded.update(entry)
    return loaded


def load_corpus(corpus_dir: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Return ``(manifest, cases)`` for a sessions transcripts corpus directory.

    Raises ``ValueError`` naming the offender for a stale ``schema_version``, an unknown case
    kind, edge case or fixture, a duplicate case id, an unknown provenance, or a fixture whose
    file escapes the corpus directory, names an unknown CLI format or fails its pinned hash.
    """
    manifest_path = corpus_dir / "manifest.json"
    manifest = json.loads(manifest_path.read_text())
    _validate_manifest(manifest_path, manifest)
    fixtures = _resolve_fixtures(corpus_dir, manifest)
    cases: list[dict[str, Any]] = []
    seen: set[str] = set()
    for path in sorted((corpus_dir / "cases").glob("*.json")):
        for case in json.loads(path.read_text())["cases"]:
            loaded = _load_case(case, manifest, fixtures)
            if loaded["id"] in seen:
                raise ValueError(f"{path.name}: duplicate case id {loaded['id']!r}")
            seen.add(loaded["id"])
            cases.append(loaded)
    return manifest, cases


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through the Python transcript stack and return the observed answer."""
    from tests.contracts import sessions_transcripts_recorder

    return sessions_transcripts_recorder.replay_case(case)


def record_corpus(corpus_dir: Path) -> None:
    """Fill each case's ``expect`` block when ``GOBBY_CORPUS_RECORD`` is 1; otherwise do nothing."""
    from tests.contracts import sessions_transcripts_recorder

    sessions_transcripts_recorder.record_corpus(corpus_dir, load_corpus, write_document)


def write_document(path: Path, document: dict[str, Any]) -> None:
    """Write one case file in the committed layout."""
    path.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")
