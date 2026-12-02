"""A synthetic cited cli case over a fixture waiver manifest, replayed through the corpus loader.

The fixture corpus under ``fixtures/cli_cited`` carries one cli case that cites a waiver from the
fixture waiver manifest beside it, never from the committed manifest. Its self-replay is Waived
with the entry's id and decision, and the Python answer it recorded is a diff against the native
answer it asserts. An unknown waiver or a foreign surface refuses the replay, and the same case
without its citation passes on its recording. The Rust driver pins the same outcomes in
``http_replay/cited_fixture_tests.rs``.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from scripts.parity_waivers import DIFF, PASSED, WAIVED, WaiverError
from tests.contracts import cli_cited_replay, corpus_v3, http_corpus
from tests.contracts.http_corpus import CorpusError, ReplayResult

CASE = "cli_cited_schema_help"
WAIVER = "probe.cli-schema.native-help"
SURFACE = "CLI gobby schema"
FOREIGN_SURFACE = "CLI gobby schema apply"
DECISION = "#25947"
NATIVE_ANSWER: dict[str, Any] = {
    "exit": 0,
    "stdout": (
        "Usage: gobby schema [OPTIONS] COMMAND [ARGS]...\n\n"
        "  Inspect or apply the hub schema migration chain.\n\n"
        "Options:\n  --help  Show this message and exit.\n\n"
        "Commands:\n  apply  Apply every pending migration.\n"
        "  plan   Print the pending migration plan.\n"
    ),
    "stderr": "",
}


def _fixture_case() -> dict[str, Any]:
    """The one case of the fixture corpus, as the corpus v3 loader returns it."""
    (case,) = corpus_v3.load_cases(cli_cited_replay.FIXTURE_CORPUS)
    return case


def _replay_or_refusal(corpus_dir: Path, waivers_path: Path) -> Any:
    """The self-replay outcomes, or ``refused: <message>`` when the replay refuses."""
    try:
        return cli_cited_replay.self_replay_corpus(corpus_dir, waivers_path)
    except (CorpusError, WaiverError) as error:
        return f"refused: {error}"


def _waivers_file(path: Path, entries: list[dict[str, str]]) -> Path:
    """A waiver manifest at ``path`` holding ``entries``."""
    path.write_text(json.dumps({"schema_version": 1, "waivers": entries}))
    return path


def _fixture_entry(**changes: str) -> dict[str, str]:
    """The fixture manifest's one entry, with ``changes`` applied."""
    document = json.loads(cli_cited_replay.FIXTURE_WAIVERS.read_text())
    (entry,) = document["waivers"]
    return {**entry, **changes}


def _corpus_copy(root: Path, case: dict[str, Any]) -> Path:
    """A copy of the fixture corpus under ``root`` whose one case is ``case``."""
    root.mkdir(parents=True)
    manifest = (cli_cited_replay.FIXTURE_CORPUS / "manifest.json").read_text()
    (root / "manifest.json").write_text(manifest)
    (root / f"{case['name']}.json").write_text(json.dumps(case))
    return root


@pytest.mark.unit
def test_the_fixture_cited_cli_case_self_replays_waived_over_the_fixture_manifest() -> None:
    replayed = _replay_or_refusal(cli_cited_replay.FIXTURE_CORPUS, cli_cited_replay.FIXTURE_WAIVERS)
    expected = {CASE: ReplayResult(outcome=WAIVED, waiver=WAIVER, decision=DECISION)}
    assert replayed == expected, (
        f"the fixture corpus does not self-replay as one Waived citation of {WAIVER}: {replayed}"
    )
    case = _fixture_case()
    assert case["native_response"] == NATIVE_ANSWER, "the fixture case asserts another answer"
    waivers = http_corpus.load_replay_waivers(cli_cited_replay.FIXTURE_WAIVERS)
    python_leg = http_corpus.classify_replay(
        case, case["response"], waivers, observed={"db_delta": [], "side_effects": []}
    )
    assert (python_leg.outcome, python_leg.pointer) == (DIFF, "/response/stdout"), (
        f"the recorded Python answer is not a diff against the native answer: {python_leg}"
    )


@pytest.mark.unit
def test_a_cited_self_replay_refuses_a_waiver_the_manifest_does_not_hold(tmp_path: Path) -> None:
    waivers = _waivers_file(tmp_path / "parity-waivers.json", [])
    refusal = _replay_or_refusal(cli_cited_replay.FIXTURE_CORPUS, waivers)
    assert isinstance(refusal, str) and "unknown waiver" in refusal and WAIVER in refusal, (
        f"a citation of {WAIVER} over an empty waiver manifest is not refused: {refusal}"
    )


@pytest.mark.unit
def test_a_cited_self_replay_refuses_a_waiver_for_another_surface(tmp_path: Path) -> None:
    entry = _fixture_entry(surface=FOREIGN_SURFACE)
    waivers = _waivers_file(tmp_path / "parity-waivers.json", [entry])
    refusal = _replay_or_refusal(cli_cited_replay.FIXTURE_CORPUS, waivers)
    assert isinstance(refusal, str) and FOREIGN_SURFACE in refusal and WAIVER in refusal, (
        f"a citation of {WAIVER} whose entry names {FOREIGN_SURFACE!r} is not refused: {refusal}"
    )


@pytest.mark.unit
def test_the_fixture_case_without_its_citation_passes_on_its_recording(tmp_path: Path) -> None:
    uncited = {
        key: value
        for key, value in _fixture_case().items()
        if key not in ("waiver", "native_response")
    }
    corpus = _corpus_copy(tmp_path / "corpus", uncited)
    replayed = _replay_or_refusal(corpus, cli_cited_replay.FIXTURE_WAIVERS)
    assert replayed == {CASE: ReplayResult(outcome=PASSED)}, (
        f"the fixture case without its citation does not pass on its recording: {replayed}"
    )
