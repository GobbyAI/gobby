"""Corpus v3 loader rules for ``cli`` cases: the ledger key, the argv prefix and the native answer.

A ledger row names a full Click command path, ``CLI gobby <word> [<word> ...]``, with its words
separated by single spaces. A case filed under that row runs an argv whose leading items are the
key's words, in order. The Rust loader pins the same rules in ``http_replay/cli_key_tests.rs``.

A case that cites a waiver carries a ``native_response`` with its kind's response shape, and a
case that cites none carries no ``native_response``. A re-record keeps the template's waiver and
native answer. The Rust loader pins the native-answer rule in
``http_replay/native_answer_tests.rs``.

A cli case may declare an ``external_argv`` side effect, the argv its run gave the stubbed
external tools its ``match.tools`` list names. No other kind may declare one. The Rust loader
pins the same rule in ``http_replay/external_argv_tests.rs``.
"""

from __future__ import annotations

import json
from collections.abc import Callable
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from tests.contracts import corpus_v3, recorder_v3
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


# The native-answer rule: a waiver and a native_response travel together.

BEHAVIOUR_WAIVER = "probe.surface.waived"
NATIVE_EXTENSION_WAIVER = "probe.surface.native-extension"
CLI_NATIVE = {"exit": 0, "stdout": "native answer\n", "stderr": ""}
HTTP_NATIVE = {"status": 200}


def _http() -> dict[str, Any]:
    """A schema 3 http case in the loader's key order."""
    return {
        "schema_version": 3,
        "name": "probe_http",
        "kind": "http",
        "family": "probe",
        "backend": "up",
        "credential": "none",
        "ledger_key": "HTTP GET /api/probe",
        "request": {"method": "GET", "path": "/api/probe"},
        "response": {"status": 200},
        "mask": [],
    }


def _cli_tasks_list() -> dict[str, Any]:
    return _cli("CLI gobby tasks list", ["tasks", "list"])


def _cited(case: dict[str, Any], waiver: str, **native: Any) -> dict[str, Any]:
    """``case`` citing ``waiver``; a ``native_response`` keyword adds the native answer.

    A native-extension citation drops the Python response, as the loader requires.
    """
    cited = {key: value for key, value in case.items() if key != "response"}
    if not waiver.endswith(".native-extension"):
        cited["response"] = case["response"]
    # Restore the key order: response sits before mask; waiver and native_response come last.
    cited = {key: cited[key] for key in corpus_v3.V3_KEY_ORDER if key in cited}
    cited["waiver"] = waiver
    if "native_response" in native:
        cited["native_response"] = native["native_response"]
    return cited


def _refused_for_native(refusal: Any) -> bool:
    return isinstance(refusal, str) and "native_response" in refusal


@pytest.mark.unit
@pytest.mark.parametrize("waiver", [BEHAVIOUR_WAIVER, NATIVE_EXTENSION_WAIVER])
@pytest.mark.parametrize(
    ("build", "native"),
    [
        (_cli_tasks_list, CLI_NATIVE),
        (_http, HTTP_NATIVE),
    ],
    ids=["cli", "http"],
)
def test_a_cited_case_loads_only_with_its_native_response(
    tmp_path: Path,
    waiver: str,
    build: Callable[[], dict[str, Any]],
    native: dict[str, Any],
) -> None:
    answered = _cited(build(), waiver, native_response=native)
    assert _load_or_refusal(tmp_path / "answered", answered) == [answered], (
        f"a case citing {waiver!r} with a well-formed native_response does not load"
    )
    unanswered = _cited(build(), waiver)
    refusal = _load_or_refusal(tmp_path / "unanswered", unanswered)
    assert _refused_for_native(refusal), (
        f"a case citing {waiver!r} without a native_response is not refused for it: {refusal}"
    )


@pytest.mark.unit
@pytest.mark.parametrize(
    ("case", "native"),
    [
        (_cli_tasks_list(), CLI_NATIVE),
        (_http(), HTTP_NATIVE),
    ],
    ids=["cli", "http"],
)
def test_an_uncited_case_cannot_carry_a_native_response(
    tmp_path: Path, case: dict[str, Any], native: dict[str, Any]
) -> None:
    uncited = {**case, "native_response": native}
    refusal = _load_or_refusal(tmp_path / "case", uncited)
    assert _refused_for_native(refusal), (
        f"a {case['kind']} case that cites no waiver loads with a native_response: {refusal}"
    )


@pytest.mark.unit
@pytest.mark.parametrize("waiver", [BEHAVIOUR_WAIVER, NATIVE_EXTENSION_WAIVER])
@pytest.mark.parametrize(
    "native",
    [
        {"exit": "0", "stdout": "", "stderr": ""},
        {"exit": 0, "stdout": ""},
        {"exit": 0, "stdout": "", "stderr": None},
        {"status": 200},
        ["exit", 0],
        None,
    ],
    ids=["text-exit", "no-stderr", "null-stderr", "http-shape", "a-list", "null"],
)
def test_a_cited_cli_native_response_must_have_the_cli_response_shape(
    tmp_path: Path, waiver: str, native: Any
) -> None:
    cited = _cited(_cli_tasks_list(), waiver, native_response=native)
    refusal = _load_or_refusal(tmp_path / "case", cited)
    assert _refused_for_native(refusal), (
        f"a cli case citing {waiver!r} loads with the malformed native_response {native!r}"
    )


@pytest.mark.unit
@pytest.mark.parametrize("waiver", [BEHAVIOUR_WAIVER, NATIVE_EXTENSION_WAIVER])
def test_a_re_record_keeps_the_templates_waiver_and_native_response(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, waiver: str
) -> None:
    python_answer = {"exit": 0, "stdout": "python answer\n", "stderr": ""}

    def observed_run(*_args: Any, **_kwargs: Any) -> tuple[recorder_v3.Observation, None]:
        return recorder_v3.Observation(response=python_answer), None

    monkeypatch.setattr(recorder_v3, "_run_case", observed_run)
    unused: Any = SimpleNamespace()

    def re_record(template: dict[str, Any]) -> dict[str, Any]:
        return recorder_v3.record_template(
            unused, unused, template, operator={}, scratch=tmp_path / "scratch"
        )

    case = _cli_tasks_list()
    cited = _cited(case, waiver, native_response=CLI_NATIVE)
    template = {key: value for key, value in cited.items() if key != "response"}
    recorded = re_record(template)
    assert (recorded.get("waiver"), recorded.get("native_response")) == (waiver, CLI_NATIVE), (
        f"the re-record of a template citing {waiver!r} drops its waiver or native answer"
    )
    assert _load_or_refusal(tmp_path / "recorded", recorded) == [recorded], (
        f"the re-recorded case citing {waiver!r} does not load"
    )
    unanswered = {key: value for key, value in template.items() if key != "native_response"}
    refusal = _load_or_refusal(tmp_path / "unanswered", re_record(unanswered))
    assert _refused_for_native(refusal), (
        f"a re-record of a template citing {waiver!r} with no native answer loads: {refusal}"
    )


def _with_side_effect(case: dict[str, Any], effect: Any) -> dict[str, Any]:
    """``case`` with one side effect, placed before ``mask`` in the loader's key order."""
    shaped = {key: value for key, value in case.items() if key != "mask"}
    return {**shaped, "side_effects": [effect], "mask": case["mask"]}


def _external_argv(match: Any) -> dict[str, Any]:
    return {"channel": "external_argv", "match": match}


@pytest.mark.unit
def test_a_cli_case_loads_with_an_external_argv_side_effect(tmp_path: Path) -> None:
    case = _with_side_effect(
        _cli("CLI gobby service install", ["service", "install"]),
        _external_argv({"tools": ["launchctl", "docker"]}),
    )
    assert _load_or_refusal(tmp_path / "case", case) == [case]


@pytest.mark.unit
@pytest.mark.parametrize(
    "match",
    [{}, {"tools": []}, {"tools": [""]}, {"tools": "launchctl"}, {"tools": [1]}],
    ids=["no-tools", "empty-tools", "empty-name", "a-string", "a-number"],
)
def test_an_external_argv_side_effect_needs_a_list_of_tool_names(
    tmp_path: Path, match: dict[str, Any]
) -> None:
    case = _with_side_effect(
        _cli("CLI gobby service install", ["service", "install"]), _external_argv(match)
    )
    refusal = _load_or_refusal(tmp_path / "case", case)
    assert isinstance(refusal, str) and "external_argv" in refusal and "tools" in refusal, (
        f"an external_argv side effect matching {match!r} is not refused for its tools: {refusal}"
    )


@pytest.mark.unit
def test_only_a_cli_case_may_declare_an_external_argv_side_effect(tmp_path: Path) -> None:
    case = _with_side_effect(_http(), _external_argv({"tools": ["launchctl"]}))
    refusal = _load_or_refusal(tmp_path / "case", case)
    assert isinstance(refusal, str) and "external_argv" in refusal and "cli" in refusal, (
        f"an http case with an external_argv side effect is not refused as non-cli: {refusal}"
    )


def _cli_files(match: Any) -> dict[str, Any]:
    return {"channel": "cli_files_write", "match": match}


@pytest.mark.unit
@pytest.mark.parametrize("root", ["home", "cwd"])
def test_a_cli_case_loads_with_a_cli_files_write_side_effect(tmp_path: Path, root: str) -> None:
    case = _with_side_effect(
        _cli("CLI gobby service install", ["service", "install"]),
        _cli_files({"root": root, "glob": "Library/LaunchAgents/*.plist"}),
    )
    assert _load_or_refusal(tmp_path / "case", case) == [case]


@pytest.mark.unit
@pytest.mark.parametrize(
    "match",
    [
        {"glob": "**/*"},
        {"root": "files", "glob": "**/*"},
        {"root": "home"},
        {"root": "home", "glob": ""},
        {"root": "home", "glob": "/etc/*"},
        {"root": "cwd", "glob": "../outside/*"},
        {"root": "cwd", "glob": 1},
    ],
    ids=[
        "no-root",
        "daemon-root",
        "no-glob",
        "empty-glob",
        "absolute-glob",
        "escaping-glob",
        "number",
    ],
)
def test_a_cli_files_write_side_effect_needs_a_home_or_cwd_root_and_a_relative_glob(
    tmp_path: Path, match: dict[str, Any]
) -> None:
    case = _with_side_effect(
        _cli("CLI gobby service install", ["service", "install"]), _cli_files(match)
    )
    refusal = _load_or_refusal(tmp_path / "case", case)
    assert isinstance(refusal, str) and "cli_files_write" in refusal, (
        f"a cli_files_write side effect matching {match!r} is not refused: {refusal}"
    )


@pytest.mark.unit
def test_only_a_cli_case_may_declare_a_cli_files_write_side_effect(tmp_path: Path) -> None:
    case = _with_side_effect(_http(), _cli_files({"root": "home", "glob": "**/*"}))
    refusal = _load_or_refusal(tmp_path / "case", case)
    assert isinstance(refusal, str) and "cli_files_write" in refusal and "cli" in refusal, (
        f"an http case with a cli_files_write side effect is not refused as non-cli: {refusal}"
    )


def _startup_or_refusal(root: Path, entry: Any) -> Any:
    """The loaded manifest with ``entry`` as the probe family's startup, or its refusal."""
    root.mkdir(parents=True)
    manifest = {
        "schema_version": 3,
        "cases": [],
        "families": FAMILIES,
        "startup": {"probe": entry},
    }
    (root / "manifest.json").write_text(json.dumps(manifest))
    try:
        return corpus_v3.load_manifest(root)
    except CorpusError as error:
        return f"refused: {error}"


@pytest.mark.unit
def test_a_family_startup_may_declare_synthetic_only(tmp_path: Path) -> None:
    loaded = _startup_or_refusal(tmp_path / "corpus", {"synthetic_only": True})
    assert not isinstance(loaded, str), loaded
    assert loaded["startup"] == {"probe": {"synthetic_only": True}}


@pytest.mark.unit
@pytest.mark.parametrize("value", [False, "yes", 1, None], ids=repr)
def test_a_synthetic_only_startup_that_is_not_true_is_refused(tmp_path: Path, value: Any) -> None:
    refusal = _startup_or_refusal(tmp_path / "corpus", {"synthetic_only": value})
    assert isinstance(refusal, str) and "synthetic_only must be true" in refusal, (
        f"a synthetic_only startup of {value!r} is not refused: {refusal}"
    )
