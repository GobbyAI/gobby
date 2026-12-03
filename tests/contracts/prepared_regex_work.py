"""Generate proof inputs by comparing live rule YAML with the frozen port audit."""

import argparse
import json
from collections import defaultdict, deque
from collections.abc import Iterable, Iterator
from dataclasses import asdict, dataclass
from pathlib import Path

from tests.contracts import regex_audit_check as check
from tests.contracts import regex_audit_tool as tool

REPO = Path(__file__).resolve().parents[2]
RULE_ROOTS = (
    REPO / "src/gobby/install/shared/workflows/rules",
    REPO / ".gobby/workflows/rules",
)
ROOT_PREFIXES = tuple(root.relative_to(REPO).as_posix() + "/" for root in RULE_ROOTS)
FIXTURE = REPO / "docs/port/regex-prepared-baseline.json"
FALLBACK_REASONS = frozenset(
    {
        "lookaround-continuation",
        "lookaround-non-boolean",
        "lookaround-under-repetition",
        "lookaround-unsupported-shape",
    }
)
UNICODE_REASONS = frozenset(
    {
        "semantic-decision:re:word-boundary-version-difference",
        "semantic-decision:re:word-shorthand-version-difference",
    }
)
REWRITES = frozenset({"rewrite", "rewrite-unicode"})
KEEP_TEXT = frozenset({"as-written", "keep-unicode", "fallback"})


@dataclass(frozen=True)
class FrozenRegex:
    source: str
    location: str
    pattern: str
    consumer: str
    disposition: str


def _strings(value: object) -> Iterator[str]:
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for child in value.values():
            yield from _strings(child)
    elif isinstance(value, list):
        for child in value:
            yield from _strings(child)


def _recorded_inputs() -> set[str]:
    subjects: set[str] = set()
    for path in (REPO / "tests/contracts/rules/cases").glob("*.json"):
        for case in json.loads(path.read_text())["cases"]:
            for key in ("event", "sequence", "input"):
                subjects.update(_strings(case.get(key)))
    path = REPO / "tests/contracts/regex_audit/consumers.json"
    for case in json.loads(path.read_text())["cases"]:
        for key in ("input", "control"):
            subjects.update(_strings(case.get(key)))
    if not subjects:
        raise ValueError("missing recorded regex subjects")
    return subjects


def _live_rows() -> list[tool.FoundRegex]:
    found = tool.scan_universe(
        [(root, ("*.yaml",)) for root in RULE_ROOTS], repo=REPO, include_constants=False
    )
    if any(not any(item.source.startswith(prefix) for item in found) for prefix in ROOT_PREFIXES):
        raise ValueError("a rule root contributed no regex patterns")
    return found


def _key(item: FrozenRegex | tool.FoundRegex) -> tuple[str, str, str]:
    return item.source, item.location, item.consumer


def comparison_rows(
    live: Iterable[tool.FoundRegex], frozen: Iterable[FrozenRegex], recorded: set[str]
) -> list[dict[str, object]]:
    # One YAML field can contain several patterns for the same consumer.

    baseline: dict[tuple[str, str, str], deque[FrozenRegex]] = defaultdict(deque)
    for original in frozen:
        baseline[_key(original)].append(original)

    patterns = []
    for index, item in enumerate(live):
        key = _key(item)
        originals = baseline.get(key)
        if not originals:
            raise ValueError(f"new or excess live regex row {key!r}")
        original = originals.popleft()
        if not originals:
            del baseline[key]
        if original.disposition in KEEP_TEXT:
            if item.pattern != original.pattern:
                raise ValueError(f"frozen regex text changed at {key!r}")
        elif original.disposition not in REWRITES:
            raise ValueError(f"unresolved regex disposition at {key!r}: {original.disposition!r}")
        probes = sorted(
            recorded | set(check.derive_probes(original.pattern, item.pattern, item.consumer))
        )
        row = check.work_entry(index, item.pattern, item.consumer, probes)
        row.update(
            source=item.source,
            location=item.location,
            consumer=item.consumer,
            disposition=original.disposition,
            expected=[check.observable(item.consumer, original.pattern, text) for text in probes],
        )
        patterns.append(row)
    if baseline:
        raise ValueError(f"original regex rows missing from live YAML: {sorted(baseline)!r}")
    if not patterns:
        raise ValueError("empty regex proof inventory")
    return patterns


def proof_work() -> dict[str, list[dict[str, object]]]:
    fixture = json.loads(FIXTURE.read_text())
    frozen = [FrozenRegex(**row) for row in fixture["rows"]]
    return {"patterns": comparison_rows(_live_rows(), frozen, _recorded_inputs())}


def _disposition(verdict: str, reason: str | None, pattern: str) -> str:
    if verdict == "as_written":
        return "as-written"
    if verdict == "rewrite":
        return "rewrite"
    if verdict == "reported" and reason in FALLBACK_REASONS:
        return "fallback"
    if verdict == "reported" and reason in UNICODE_REASONS:
        if any(node.kind == "look" for node in tool.walk(tool.lex(pattern))):
            return "rewrite-unicode"
        return "keep-unicode"
    raise ValueError(f"unresolved P0 regex disposition: {verdict!r}, {reason!r}")


def freeze_originals(base: str) -> dict[str, object]:
    report = json.loads((REPO / "docs/port/regex-audit.json").read_text())
    rows = [
        FrozenRegex(
            row["source"],
            row["location"],
            row["pattern"],
            row["consumer"],
            _disposition(row["verdict"], row["reason"], row["pattern"]),
        )
        for row in report["rows"]
        if row["source"].startswith(ROOT_PREFIXES)
    ]
    live_texts = [(_key(row), row.pattern) for row in _live_rows()]
    if sorted((_key(row), row.pattern) for row in rows) != sorted(live_texts):
        raise ValueError("refresh the P0 regex audit from the baseline checkout first")
    audited = {(_key(row), row.pattern): row for row in rows}
    return {
        "base_sha": base,
        "generated_by": (
            "uv run --no-sync python -m tests.contracts.prepared_regex_work "
            f"--freeze-base {base} > docs/port/regex-prepared-baseline.json"
        ),
        "lifetime": "Port scaffolding. Remove with the regex audit at the end of the port.",
        "rows": [asdict(audited[key]) for key in live_texts],
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--freeze-base", metavar="SHA", help="generate the original audit fixture")
    args = parser.parse_args()
    if args.freeze_base:
        print(json.dumps(freeze_originals(args.freeze_base), indent=2))
    else:
        print(json.dumps(proof_work()))
