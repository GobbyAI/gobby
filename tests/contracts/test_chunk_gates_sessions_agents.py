"""Whole-chunk gates over every sessions, agents, worktrees and messaging family.

The schema 3 families are recorded on isolated daemons and the in-process families are JSON
corpora replayed in this process. Each family's own tests check its cases; these gates check
the chunk as one recording: every schema 3 case carries the one head the chunk was recorded at,
every committed file is the writer's own bytes, no file names a bundled item, and every family's
replay target sits in the time gate's second tuple. The two-schedule differential runs as the
recorder's forward and ``--reverse`` passes, whose outputs are compared with ``diff -r``.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

import pytest

from tests.contracts import pilot_family, pilot_time_gate, pilot_writer, rules_corpus

pytestmark = pytest.mark.unit

CONTRACTS_DIR = Path(__file__).resolve().parent
# The schema 3 families this chunk records, each with its replay target of the same name.
V3_FAMILIES = ("sessions_http", "sessions_mcp", "agents_http", "agents_mcp", "worktrees")
# The in-process families, each a corpus directory of JSON cases.
IN_PROCESS_DIRS = (
    "sessions_transcripts",
    "sessions_lifecycle",
    "turn_attention",
    "agents_messaging",
    "agents_launch",
    "agents_completion",
    "checkouts_remote",
)
HEAD_TAG = re.compile(r"head:[0-9a-f]{40}")


def _v3_case_paths() -> list[Path]:
    paths = [
        pilot_family.V3_DIR / f"{case['name']}.json"
        for family in V3_FAMILIES
        for case in pilot_family.family_cases(family)
    ]
    assert paths, "the chunk's schema 3 families have no case"
    return sorted(paths)


def _in_process_paths() -> list[Path]:
    paths = [
        path
        for name in IN_PROCESS_DIRS
        for path in (CONTRACTS_DIR / name).rglob("*.json")
        if path.is_file()
    ]
    assert paths, "the chunk's in-process families have no file"
    return sorted(paths)


def _strings(node: object) -> list[str]:
    if isinstance(node, str):
        return [node]
    if isinstance(node, dict):
        return [text for key, value in node.items() for text in (key, *_strings(value))]
    if isinstance(node, list):
        return [text for item in node for text in _strings(item)]
    return []


def test_every_schema_3_case_is_recorded_at_one_head() -> None:
    heads: dict[str, list[str]] = {}
    for path in _v3_case_paths():
        tags = HEAD_TAG.findall(" ".join(map(str, json.loads(path.read_text()).get("tags", []))))
        assert len(tags) == 1, f"{path.name} carries {len(tags)} head tags"
        heads.setdefault(tags[0], []).append(path.name)

    assert len(heads) == 1, (
        "the chunk's schema 3 cases are recorded at more than one head: "
        + ", ".join(f"{head} ({len(names)} cases)" for head, names in sorted(heads.items()))
    )


def test_every_schema_3_case_file_is_the_writers_bytes() -> None:
    differing = [
        path.name
        for path in _v3_case_paths()
        if pilot_writer.serialize(json.loads(path.read_text())) != path.read_text()
    ]

    assert not differing, f"case files that are not the writer's serialization: {differing}"


def test_no_chunk_file_names_a_bundled_item() -> None:
    cases = [case for family in V3_FAMILIES for case in pilot_family.family_cases(family)]
    names = sorted(pilot_family.bundled_definition_names())
    assert names, "no bundled definition name was found"

    v3_findings = pilot_family.bundled_name_findings(cases, V3_FAMILIES)
    in_process_findings = rules_corpus.find_bundled_name_mentions_in_texts(
        (
            (
                str(path.relative_to(CONTRACTS_DIR)),
                "\n".join(_strings(json.loads(path.read_text()))),
            )
            for path in _in_process_paths()
        ),
        names,
    )

    assert not v3_findings, f"schema 3 files name bundled items: {v3_findings}"
    assert not in_process_findings, f"in-process files name bundled items: {in_process_findings}"


def test_every_schema_3_family_replay_target_is_in_the_time_gate() -> None:
    targets = pilot_time_gate.SESSIONS_AGENTS_TARGETS
    missing = [family for family in V3_FAMILIES if family not in targets]
    absent = [
        target
        for target in targets
        if not (CONTRACTS_DIR / f"test_pilot_replay_{target}.py").is_file()
    ]

    assert not missing, f"families with no replay target in the time gate: {missing}"
    assert not absent, f"time gate targets with no replay test file: {absent}"
