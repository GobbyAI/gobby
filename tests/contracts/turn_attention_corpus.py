"""Loader and public API for the turn and attention vector family.

Each reducer, lock-order or observer case runs a sequence of steps against Python's
``TurnLifecycleReducer`` or ``TerminalTurnObserver`` on an isolated test-hub schema, with a
frozen clock and synthetic sessions. Seed steps (``set_session_status``, ``arm_coordination_wait``,
``write_queued_prompt``, ``seed_attention_row``, ``advance_clock``) bring the state a case
needs. Every other step is a reducer or observer method call; its ``expect`` entry holds the
return (or the raised error), the ``attention_states`` row and the ``sessions`` status columns
after the call, the collaborator calls it made and its log lines, all recorded from Python
rather than written by hand. A ``lock_order`` case holds the session's attention row on a
second connection and records the order in which the holder and the contending reducer call
finish.

The attention kinds (``transition``, ``event``, ``roster``, ``respond``, ``fingerprint``) run
the attention store, the metadata store, the attention router's roster and respond endpoints
and the prompt detector's pane fingerprint; ``turn_attention_vectors`` records them. Their
seed steps come from the manifest's ``attention_seed`` group and their final step is always
an ``attention`` op.

``load_corpus`` validates the manifest and every case; ``replay_case`` and ``record_corpus``
delegate to ``turn_attention_recorder``.
"""

from __future__ import annotations

import json
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any

CORPUS_DIR = Path(__file__).resolve().parent / "turn_attention"
SCHEMA_VERSION = 1
SYNTHETIC_PREFIX = "synthetic-"
IDENTITY_KEYS = ("external_id", "terminal_id", "run_id", "project")
# The step-op groups of the manifest each case kind may use.
_KIND_OP_GROUPS = {
    "reducer": ("reducer", "seed"),
    "observer": ("observer", "seed"),
    "lock_order": ("seed",),
    "transition": ("attention", "attention_seed"),
    "event": ("attention", "attention_seed"),
    "roster": ("attention", "attention_seed"),
    "respond": ("attention", "attention_seed"),
    "fingerprint": ("attention",),
}
ATTENTION_KINDS = ("transition", "event", "roster", "respond", "fingerprint")
WAIVERS_FILE = "waivers_fixture.json"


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
    for key in ("case_kinds", "step_ops", "collaborators"):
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


def _check_evidence(case_id: str, label: str, step: Mapping[str, Any]) -> None:
    evidence = step.get("evidence")
    if evidence is None:
        return
    if not isinstance(evidence, Mapping) or "event_time" not in evidence:
        raise ValueError(f"{case_id}: {label} evidence names no event_time")


def _check_steps(case_id: str, kind: str, steps: object, manifest: Mapping[str, Any]) -> None:
    allowed = {op for group in _KIND_OP_GROUPS[kind] for op in manifest["step_ops"].get(group, ())}
    if not isinstance(steps, list):
        raise ValueError(f"{case_id}: steps is a list")
    if not steps and kind != "lock_order":
        raise ValueError(f"{case_id}: a case names at least one step")
    for index, step in enumerate(steps):
        if not isinstance(step, Mapping) or step.get("op") not in allowed:
            op = step.get("op") if isinstance(step, Mapping) else step
            raise ValueError(f"{case_id}: unknown step op {op!r} for a {kind} case")
        _check_evidence(case_id, f"step {index}", step)


def _check_attention_steps(
    case_id: str, kind: str, steps: list[Any], manifest: Mapping[str, Any]
) -> None:
    if kind not in ATTENTION_KINDS:
        return
    if steps[-1].get("op") not in manifest["step_ops"].get("attention", ()):
        raise ValueError(f"{case_id}: the final step of a {kind} case is an attention op")
    for index, step in enumerate(steps):
        name = step.get("name")
        if name is not None and not str(name).startswith(SYNTHETIC_PREFIX):
            raise ValueError(f"{case_id}: step {index} names {name!r}, not {SYNTHETIC_PREFIX}*")
        if step.get("op") != "pane_fingerprint":
            continue
        if not isinstance(step.get("label"), str) or not step["label"]:
            raise ValueError(f"{case_id}: fingerprint step {index} names its label")
        if not isinstance(step.get("text"), str):
            raise ValueError(f"{case_id}: fingerprint step {index} names its pane text")


def _check_lock_order(case_id: str, case: Mapping[str, Any], manifest: Mapping[str, Any]) -> None:
    holder = case.get("holder")
    if not isinstance(holder, Mapping) or not isinstance(holder.get("generation"), int):
        raise ValueError(f"{case_id}: a lock_order case names its holder's generation")
    contender = case.get("contender")
    if not isinstance(contender, Mapping) or contender.get("op") not in manifest["step_ops"].get(
        "reducer", ()
    ):
        raise ValueError(f"{case_id}: unknown step op for the lock_order contender")
    _check_evidence(case_id, "contender", contender)


def _check_case(case: Any, manifest: Mapping[str, Any], seen: set[str]) -> dict[str, Any]:
    if not isinstance(case, dict) or not isinstance(case.get("id"), str):
        raise ValueError(f"a case is an object with a string id: {case!r}")
    case_id = case["id"]
    if case_id in seen:
        raise ValueError(f"duplicate case id {case_id}")
    seen.add(case_id)
    kind = case.get("kind")
    if kind not in manifest["case_kinds"] or kind not in _KIND_OP_GROUPS:
        raise ValueError(f"{case_id}: unknown case kind {kind!r}")
    if case.get("provenance") != "synthetic":
        raise ValueError(f"{case_id}: provenance {case.get('provenance')!r} is not synthetic")
    _check_steps(case_id, kind, case.get("steps"), manifest)
    _check_attention_steps(case_id, kind, case["steps"], manifest)
    if kind == "lock_order":
        _check_lock_order(case_id, case, manifest)
    failure = case.get("failure")
    if failure is not None and (
        not isinstance(failure, Mapping)
        or failure.get("collaborator") not in manifest["collaborators"]
        or not isinstance(failure.get("method"), str)
    ):
        raise ValueError(f"{case_id}: unknown collaborator in failure {failure!r}")
    if kind not in {"reducer", "fingerprint"} and not isinstance(case.get("session"), Mapping):
        raise ValueError(f"{case_id}: a {kind} case seeds a session")
    unsynthetic = [
        identity
        for identity in _identities({key: value for key, value in case.items() if key != "expect"})
        if not identity.startswith(SYNTHETIC_PREFIX)
    ]
    if unsynthetic:
        raise ValueError(f"{case_id}: identities must start with {SYNTHETIC_PREFIX}: {unsynthetic}")
    return case


def load_corpus(corpus_dir: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Return ``(manifest, cases)`` for a turn and attention corpus directory.

    Raises ``ValueError`` naming the offender for a stale ``schema_version``, an unknown case
    kind, an unknown step op or collaborator, a non-synthetic identity or a duplicate case id.
    A missing ``cases`` directory loads as no cases.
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


def load_waivers(corpus_dir: Path) -> list[dict[str, Any]]:
    """Return the fixture copy of the attention waiver entries in ``waivers_fixture.json``.

    Each entry names its waiver id, the ledger surface, the plan entry, Python's recorded
    answer, the corrected native answer and the corpus cases that show the difference.
    """
    document = _read_json(corpus_dir / WAIVERS_FILE)
    if not isinstance(document, Mapping) or not isinstance(document.get("waivers"), list):
        raise ValueError(f"{corpus_dir}: the waiver fixture holds {{'waivers': [...]}}")
    entries = document["waivers"]
    if not all(isinstance(entry, dict) for entry in entries):
        raise ValueError(f"{corpus_dir}: each waiver fixture entry is an object")
    return list(entries)


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through Python and return the observed ``expect`` block."""
    from tests.contracts import turn_attention_recorder

    return turn_attention_recorder.replay_case(case)


def record_corpus(corpus_dir: Path) -> None:
    """Fill each case's ``expect`` block when ``GOBBY_CORPUS_RECORD`` is 1; otherwise do nothing."""
    from tests.contracts import turn_attention_recorder

    turn_attention_recorder.record_corpus(corpus_dir, write_document)


def write_document(path: Path, document: dict[str, Any]) -> None:
    """Write one case file in the committed layout."""
    path.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")
