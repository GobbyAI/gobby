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
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any

CORPUS_DIR = Path(__file__).resolve().parent / "agents_messaging"
SCHEMA_VERSION = 1
SYNTHETIC_PREFIX = "synthetic-"
WAIT_OP_PREFIX = "wait_for_"
IDENTITY_KEYS = (
    "external_id",
    "terminal_id",
    "run_id",
    "project",
    "machine_id",
    "team_id",
    "definition",
)
_MANIFEST_KEYS = ("case_kinds", "step_ops", "collaborators", "team_pipeline")


def _read_json(path: Path) -> Any:
    try:
        return json.loads(path.read_text())
    except (OSError, json.JSONDecodeError) as error:
        raise ValueError(f"{path}: unreadable corpus file: {error}") from error


def _manifest(corpus_dir: Path) -> dict[str, Any]:
    manifest = _read_json(corpus_dir / "manifest.json")
    if not isinstance(manifest, dict):
        raise ValueError(f"{corpus_dir}: the manifest is a JSON object")
    if manifest.get("schema_version") != SCHEMA_VERSION:
        raise ValueError(
            f"{corpus_dir}: manifest schema_version {manifest.get('schema_version')!r} is not "
            f"{SCHEMA_VERSION}"
        )
    for key in _MANIFEST_KEYS:
        if key not in manifest:
            raise ValueError(f"{corpus_dir}: the manifest names its {key}")
    return manifest


def _identities(value: object) -> Iterator[str]:
    if isinstance(value, Mapping):
        for key, item in value.items():
            if key in IDENTITY_KEYS and isinstance(item, str):
                yield item
            yield from _identities(item)
    elif isinstance(value, list):
        for item in value:
            yield from _identities(item)


def _check_failure(case_id: str, failure: object, manifest: Mapping[str, Any]) -> None:
    if failure is None:
        return
    if (
        not isinstance(failure, Mapping)
        or failure.get("collaborator") not in manifest["collaborators"]
        or not isinstance(failure.get("method"), str)
    ):
        raise ValueError(f"{case_id}: unknown collaborator in failure {failure!r}")


def _check_steps(case_id: str, kind: str, steps: object, manifest: Mapping[str, Any]) -> None:
    ops = manifest["step_ops"]
    allowed = set(ops.get(kind, ())) | set(ops.get("seed", ()))
    if not isinstance(steps, list) or not steps:
        raise ValueError(f"{case_id}: a case names at least one step")
    for index, step in enumerate(steps):
        op = step.get("op") if isinstance(step, Mapping) else step
        if isinstance(op, str) and op.startswith(WAIT_OP_PREFIX):
            raise ValueError(
                f"{case_id}: step {index} op {op!r} is a wait, recorded once in agents_completion"
            )
        if not isinstance(step, Mapping) or op not in allowed:
            raise ValueError(f"{case_id}: unknown step op {op!r} for a {kind} case")
        _check_failure(case_id, step.get("fail"), manifest)


def _check_case(case: Any, manifest: Mapping[str, Any], seen: set[str]) -> dict[str, Any]:
    if not isinstance(case, dict) or not isinstance(case.get("id"), str):
        raise ValueError(f"a case is an object with a string id: {case!r}")
    case_id = case["id"]
    if case_id in seen:
        raise ValueError(f"duplicate case id {case_id}")
    seen.add(case_id)
    kind = case.get("kind")
    if kind not in manifest["case_kinds"]:
        raise ValueError(f"{case_id}: unknown case kind {kind!r}")
    if case.get("provenance") != "synthetic":
        raise ValueError(f"{case_id}: provenance {case.get('provenance')!r} is not synthetic")
    _check_steps(case_id, str(kind), case.get("steps"), manifest)
    _check_failure(case_id, case.get("failure"), manifest)
    unsynthetic = [
        identity
        for identity in _identities({key: value for key, value in case.items() if key != "expect"})
        if not identity.startswith(SYNTHETIC_PREFIX)
    ]
    if unsynthetic:
        raise ValueError(f"{case_id}: identities must start with {SYNTHETIC_PREFIX}: {unsynthetic}")
    return case


def load_corpus(corpus_dir: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Return ``(manifest, cases)`` for an agents messaging corpus directory.

    Raises ``ValueError`` naming the offender for a stale ``schema_version``, an unknown case
    kind, a step op its kind does not declare, a wait op (recorded in agents_completion), an
    unknown collaborator, a non-synthetic identity, a recorded provenance or a duplicate case
    id. A missing ``cases`` directory loads as no cases.
    """
    manifest = _manifest(corpus_dir)
    cases: list[dict[str, Any]] = []
    seen: set[str] = set()
    cases_dir = corpus_dir / "cases"
    paths = sorted(cases_dir.glob("*.json")) if cases_dir.is_dir() else []
    for path in paths:
        document = _read_json(path)
        if not isinstance(document, Mapping) or not isinstance(document.get("cases"), list):
            raise ValueError(f"{path}: a case file holds {{'cases': [...]}}")
        cases.extend(_check_case(case, manifest, seen) for case in document["cases"])
    return manifest, cases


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
