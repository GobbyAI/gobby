"""Corpus v3 loader rules for ``cli`` cases: the multi-word ledger key and the argv-prefix rule.

A ledger row names a full Click command path, ``CLI gobby <word> [<word> ...]``, with its words
separated by single spaces. A case filed under that row runs an argv whose leading items are the
key's words, in order. The Rust loader pins the same rules in ``http_replay/cli_key_tests.rs``.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import corpus_v3
from tests.contracts.http_corpus import CorpusError

FAMILIES: dict[str, dict[str, str]] = {"probe": {"parity": "proxy", "origin": "python"}}


def _cli(ledger_key: str, argv: list[str]) -> dict[str, Any]:
    """A schema 3 cli case in the loader's key order."""
    return {
        "schema_version": 3,
        "name": "probe_cli",
        "kind": "cli",
        "family": "probe",
        "backend": "up",
        "credential": "none",
        "ledger_key": ledger_key,
        "invocation": {"argv": argv, "stdin": None},
        "response": {"exit": 0, "stdout": "", "stderr": ""},
        "mask": [],
    }


def _load_or_refusal(root: Path, case: dict[str, Any]) -> Any:
    """The loaded cases, or ``refused: <message>`` when the loader refuses the corpus."""
    root.mkdir(parents=True)
    manifest = {"schema_version": 3, "cases": [f"{case['name']}.json"], "families": FAMILIES}
    (root / "manifest.json").write_text(json.dumps(manifest))
    (root / f"{case['name']}.json").write_text(json.dumps(case))
    try:
        return corpus_v3.load_cases(root)
    except CorpusError as error:
        return f"refused: {error}"


@pytest.mark.unit
@pytest.mark.parametrize(
    ("words", "argv"),
    [
        ("tasks list", ["tasks", "list", "--json"]),
        ("rollback hold set", ["rollback", "hold", "set", "--hours", "1"]),
        ("comms channels list-default", ["comms", "channels", "list-default"]),
    ],
    ids=["two-words", "three-words", "hyphenated-leaf"],
)
def test_a_multi_word_cli_key_loads_and_only_single_spaces_separate_its_words(
    tmp_path: Path, words: str, argv: list[str]
) -> None:
    keyed = _cli(f"CLI gobby {words}", argv)
    assert _load_or_refusal(tmp_path / "keyed", keyed) == [keyed], (
        f"a case keyed 'CLI gobby {words}' running {argv} does not load"
    )
    malformed = {
        "double-space": f"CLI gobby {words.replace(' ', '  ', 1)}",
        "trailing-space": f"CLI gobby {words} ",
        "tab-separated": f"CLI gobby {words.replace(' ', chr(9), 1)}",
    }
    for label, key in malformed.items():
        refusal = _load_or_refusal(tmp_path / label, _cli(key, argv))
        assert isinstance(refusal, str) and "is not a cli key" in refusal, (
            f"the {label} key {key!r} loads"
        )


@pytest.mark.unit
@pytest.mark.parametrize(
    "argv",
    [["tasks"], ["tasks", "show", "list"], ["list", "tasks"], ["tasks", "lists"]],
    ids=["shorter-than-key", "other-leaf", "words-reordered", "word-differs"],
)
def test_a_cli_argv_must_start_with_every_word_of_its_ledger_key(
    tmp_path: Path, argv: list[str]
) -> None:
    refusal = _load_or_refusal(tmp_path / "case", _cli("CLI gobby tasks list", argv))
    assert isinstance(refusal, str) and "argv" in refusal and "ledger_key" in refusal, (
        f"argv {argv} is not refused for its argv under 'CLI gobby tasks list': {refusal}"
    )
