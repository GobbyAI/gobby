"""Generate proof inputs by comparing live rule YAML with the frozen port audit."""

import json
from collections import defaultdict, deque
from collections.abc import Iterable, Iterator
from dataclasses import dataclass
from itertools import zip_longest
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


def _frozen_rows() -> list[FrozenRegex]:
    fixture = json.loads(FIXTURE.read_text())
    return [FrozenRegex(**row) for row in fixture["rows"]]


def proof_work() -> dict[str, list[dict[str, object]]]:
    return {"patterns": comparison_rows(_live_rows(), _frozen_rows(), _recorded_inputs())}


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


def frozen_inventory_issues() -> list[str]:
    """Verify recorded P0 dispositions and match each occurrence to live YAML."""
    from tests.contracts.regex_audit_record import live_domain

    frozen = _frozen_rows()
    live = _live_rows()
    baseline_sites = [
        tool.FoundRegex(row.source, row.location, row.pattern, row.consumer, "fixture")
        for row in frozen
    ]
    domain = live_domain([*baseline_sites, *live])
    originals: dict[tuple[str, str, str], list[FrozenRegex]] = defaultdict(list)
    current: dict[tuple[str, str, str], list[tool.FoundRegex]] = defaultdict(list)
    for row in frozen:
        originals[_key(row)].append(row)
    for item in live:
        current[_key(item)].append(item)

    issues: list[str] = []
    for key in sorted(originals.keys() | current.keys()):
        occurrences = zip_longest(originals.get(key, ()), current.get(key, ()))
        for index, (original, item) in enumerate(occurrences, start=1):
            source, location, consumer = key
            site = f"{source}:{location} ({consumer}, occurrence {index})"
            if original is None:
                issues.append(f"{site}: missing frozen row for {item}")
                continue
            if item is None:
                issues.append(f"{site}: extra frozen row for {original.pattern!r}")
                continue

            verdict = check.classify(original.pattern, consumer, domain)
            try:
                disposition = _disposition(verdict.kind, verdict.reason, original.pattern)
            except ValueError as exc:
                issues.append(f"{site}: {exc}")
                continue
            if disposition != original.disposition:
                issues.append(f"{site}: expected {disposition!r}, found {original.disposition!r}")

            if item.pattern == original.pattern:
                continue
            live_verdict = check.classify(item.pattern, consumer, domain)
            if live_verdict.kind == "fail":
                issues.append(f"{site}: live P0 classifier failed: {live_verdict.reason}")
            elif live_verdict.kind == "reported" and live_verdict.reason in FALLBACK_REASONS:
                issues.append(f"{site}: changed row, expected fallback with {item.pattern!r}")
            elif disposition in KEEP_TEXT:
                issues.append(f"{site}: changed row, expected frozen pattern {item.pattern!r}")
    return issues


if __name__ == "__main__":
    print(json.dumps(proof_work()))
