"""Turn raw closure captures into fixture envelopes with independent Python decisions.

Run as ``python -m tests.contracts.closure_capture.expected --raw <dir>`` after ``capture``.
For each case with a selected evaluation, the captured inputs are first re-evaluated as
captured and must reproduce the captured decision exactly. Run-specific values are then
replaced deterministically across snapshot, agent and rules together: scratch paths, and
the UUIDs, commit SHAs and timestamps (in their original order) that neither its recording
nor its rule and agent definitions contain, so a definition's static literal, such as a
predicate's timestamp threshold, is never replaced. The substituted inputs are evaluated
again; that decision is the envelope's ``expected``, and its outcome must equal the
captured one. One derived vector, edited from a recorded envelope and decided by Python, is
listed apart as never admitted. Every envelope is built and checked before any file is
written.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
from collections.abc import Callable, Iterable, Mapping, Sequence
from pathlib import Path
from typing import Any

from gobby.storage.definitions.rules import RuleDefinitionRow
from gobby.tasks.closure_policy import ClosureSnapshot, evaluate_closure_policy
from gobby.workflows.agent_models import AgentDefinitionBody
from tests.contracts import corpus_v3, pilot_family
from tests.contracts.closure_capture.capture import PRODUCER_NAME
from tests.contracts.test_corpus_closure import FAMILIES

REPO_ROOT = Path(__file__).resolve().parents[3]
FIXTURES = REPO_ROOT / "crates" / "gworkflows" / "tests" / "fixtures" / "closure_capture"
SCRATCH_TOKEN = "/closure-capture"
# Refused before any evaluation and never recorded (_lifecycle_close.py:103).
UNRECORDED_EXCLUSIONS = ("task_protection_policy_unavailable",)

_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
_SHA = re.compile(r"(?<![0-9a-f])[0-9a-f]{40}(?![0-9a-f])")
_TIME = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}")


class ExpectedError(AssertionError):
    """Captured inputs that do not reproduce their decision, before or after substitution."""


def decide(inputs: Mapping[str, Any]) -> dict[str, Any]:
    """The Python closure decision for ``{snapshot, agent, rules}`` as JSON."""
    decision = evaluate_closure_policy(
        ClosureSnapshot.model_validate(inputs["snapshot"]),
        agent=AgentDefinitionBody.model_validate(inputs["agent"]),
        rules=[RuleDefinitionRow(**row) for row in inputs["rules"]],
    )
    return {
        "allowed": decision.allowed,
        "blockers": list(decision.blockers),
        "policy_revision": decision.policy_revision,
        "snapshot_revision": decision.snapshot_revision,
    }


def _recorded_text(case_id: str) -> str:
    texts = [(corpus_v3.V3_DIR / f"{case_id}.json").read_text(encoding="utf-8")]
    seed = corpus_v3.V3_DIR / "seeds" / f"{case_id}.sql"
    if seed.exists():
        texts.append(seed.read_text(encoding="utf-8"))
    return "\n".join(texts)


def _definition_text(calls: Iterable[Mapping[str, Any]]) -> str:
    """The agent and rule definitions every evaluation carries: static policy literals."""
    return _dump(
        [[call["agent"], [row["definition_json"] for row in call["rules"]]] for call in calls]
    )


def _ordered(pattern: re.Pattern[str], text: str, kept: str) -> list[str]:
    found: dict[str, None] = {}
    for match in pattern.finditer(text):
        if match.group() not in kept:
            found.setdefault(match.group())
    return list(found)


def substitution(text: str, *, kept: str, scratch: Iterable[str]) -> Callable[[str], str]:
    """A deterministic replacement of the run-specific values in ``text``."""
    for root in sorted(scratch, key=len, reverse=True):
        text = text.replace(root, SCRATCH_TOKEN)
    uuids = {
        value: f"00000000-0000-4000-8000-{index:012x}"
        for index, value in enumerate(_ordered(_UUID, text, kept), start=1)
    }
    shas = {
        value: f"{index:040x}" for index, value in enumerate(_ordered(_SHA, text, kept), start=1)
    }
    times = {
        value: f"2000-01-01T{index // 3600:02d}:{index // 60 % 60:02d}:{index % 60:02d}"
        for index, value in enumerate(sorted(_ordered(_TIME, text, kept)), start=1)
    }
    roots = sorted(scratch, key=len, reverse=True)

    def apply(value: str) -> str:
        for root in roots:
            value = value.replace(root, SCRATCH_TOKEN)
        value = _UUID.sub(lambda match: uuids.get(match.group(), match.group()), value)
        value = _SHA.sub(lambda match: shas.get(match.group(), match.group()), value)
        return _TIME.sub(lambda match: times.get(match.group(), match.group()), value)

    return apply


def _dump(value: object) -> str:
    return json.dumps(value, sort_keys=True, ensure_ascii=False)


def _inputs(call: Mapping[str, Any]) -> dict[str, Any]:
    return {key: call[key] for key in ("snapshot", "agent", "rules")}


def _sha256(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def envelope(entry: Mapping[str, Any]) -> tuple[dict[str, Any], dict[str, Any]]:
    """The fixture envelope of one raw case entry with a selected evaluation, and its
    manifest entry: admission and the audit of every evaluation and the selected one."""
    case_id = str(entry["case_id"])
    calls = entry["calls"]
    call = calls[entry["selected"]]
    inputs = _inputs(call)
    if decide(inputs) != call["decision"]:
        raise ExpectedError(f"{case_id}: the captured inputs do not reproduce their decision")
    # The selected call is numbered first, so its substitution is independent of the rest.
    others = [_inputs(other) for other in calls if other is not call]
    kept = "\n".join((_recorded_text(case_id), _definition_text(calls)))
    apply = substitution(_dump([inputs, *others]), kept=kept, scratch=entry["scratch"])
    substituted = json.loads(apply(_dump(inputs)))
    if substituted["agent"] != inputs["agent"]:
        raise ExpectedError(f"{case_id}: the agent carries run-specific values")
    expected = decide(substituted)
    captured = [apply(reason) for reason in call["decision"]["blockers"]]
    if (expected["allowed"], expected["blockers"]) != (call["decision"]["allowed"], captured):
        raise ExpectedError(f"{case_id}: substitution changed the closure outcome")
    audit = entry["selection"]
    if (audit["count"], audit["index"]) != (len(calls), entry["selected"]):
        raise ExpectedError(f"{case_id}: the selection audit does not match its calls")
    fixture = {"case_id": case_id, **substituted, "expected": expected}
    listed = {
        "case_id": case_id,
        "admission": entry["admission"],
        "selection": {
            "count": len(calls),
            "index": entry["selected"],
            "basis": audit["basis"],
            "evaluations": [
                {
                    "inputs_sha256": _sha256(apply(_dump(_inputs(each)))),
                    "allowed": each["decision"]["allowed"],
                    "blockers": [apply(reason) for reason in each["decision"]["blockers"]],
                }
                for each in calls
            ],
        },
    }
    return fixture, listed


# The one derived vector: recorded inputs edited to cover what no recorded case does, several
# blockers at once, non-ASCII text and non-integer numbers. It is never admitted.
DERIVED_ID = "derived_closure_multi_blocker_non_ascii_float"
DERIVED_FROM = "closure_block_effect_blocked"
DERIVED_COVERS = ("multiple blockers", "non-ASCII text", "non-integer numbers")


def derived_inputs(source: Mapping[str, Any]) -> dict[str, Any]:
    """The source envelope's inputs with a second label-gated rule made to block, a non-ASCII
    title and non-integer project policy values, which no synthetic rule reads."""
    inputs: dict[str, Any] = json.loads(_dump(_inputs(source)))
    task = inputs["snapshot"]["task"]
    task["labels"] = [*task["labels"], "synthetic-attribution_complete"]
    task["title"] = "Synthetic closure vector tâche — 任务 ✓"
    facts = inputs["snapshot"]["facts"]
    facts["attribution_complete"] = False
    facts["project_policy"] = {"synthetic_weight": 0.1, "synthetic_epsilon": 1e-07}
    return inputs


def derived(source: Mapping[str, Any]) -> tuple[dict[str, Any], dict[str, Any]]:
    """The derived fixture decided by Python, and its manifest entry."""
    inputs = derived_inputs(source)
    expected = decide(inputs)
    if expected["allowed"] or len(expected["blockers"]) < 2:
        raise ExpectedError(f"{DERIVED_ID}: the derived vector does not block twice")
    listed = {
        "case_id": DERIVED_ID,
        "admitted": False,
        "derived_from": DERIVED_FROM,
        "covers": list(DERIVED_COVERS),
        "inputs_sha256": _sha256(_dump(inputs)),
    }
    return {"case_id": DERIVED_ID, **inputs, "expected": expected}, listed


def build(raw: Path, fixtures: Path = FIXTURES) -> dict[str, Any]:
    """Build and check every envelope and the manifest from ``raw``, then write them; returns
    the manifest. A case that fails its check raises before any file is written."""
    envelopes: list[tuple[dict[str, Any], dict[str, Any]]] = []
    excluded: list[str] = []
    for case in pilot_family.family_cases(*FAMILIES):
        entry = json.loads((raw / f"{case['name']}.json").read_text(encoding="utf-8"))
        if entry["selected"] is None:
            excluded.append(str(entry["case_id"]))
            continue
        envelopes.append(envelope(entry))
    sources = [fixture for fixture, _ in envelopes if fixture["case_id"] == DERIVED_FROM]
    if len(sources) != 1:
        raise ExpectedError(f"{DERIVED_ID}: no single {DERIVED_FROM} envelope to derive from")
    vector, vector_listed = derived(sources[0])
    manifest = {
        "producer": json.loads((raw / PRODUCER_NAME).read_text(encoding="utf-8")),
        "families": list(FAMILIES),
        "cases": [listed for _, listed in envelopes],
        "excluded": excluded,
        "unrecorded_exclusions": list(UNRECORDED_EXCLUSIONS),
        "derived": [vector_listed],
    }
    fixtures.mkdir(parents=True, exist_ok=True)
    for fixture in [*(fixture for fixture, _ in envelopes), vector]:
        (fixtures / f"{fixture['case_id']}.json").write_text(
            json.dumps(fixture, indent=2, sort_keys=True, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
    (fixtures / "manifest.json").write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    return manifest


def main(argv: Sequence[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--raw", type=Path, required=True, help="directory of raw captures")
    args = parser.parse_args(argv)
    manifest = build(args.raw)
    print(
        f"wrote {len(manifest['cases'])} envelopes, {len(manifest['excluded'])} excluded, "
        f"{len(manifest['derived'])} derived"
    )


if __name__ == "__main__":
    main()
