"""The skill_reference_pointer field normalizer: shared vectors, the loader, the replay pipeline.

A case declares ``skill_reference_pointer`` on a response string, and every skill reference path
token inside that string (``<skill-name>:references/<path>.md``) becomes one fixed placeholder
while the rest of the sentence stays pinned. The shared vector file is replayed here and by
``crates/gdaemon/tests/http_replay/skill_reference_tests.rs``. Every skill name is synthetic.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import corpus_v3, pilot_replay
from tests.contracts.http_corpus import CorpusError
from tests.contracts.normalizers_v3 import NormalizationError, Window, normalize_document
from tests.contracts.recorder_v3_redact import SecretRegistry

pytestmark = pytest.mark.unit

VECTORS_PATH = Path(__file__).resolve().parent / "skill_reference_vectors.json"
NAME = "skill_reference_pointer"
# The cases the ruling names, each by its vector id.
REQUIRED_VECTORS = frozenset(
    {
        "MID_SENTENCE",
        "WHOLE_VALUE",
        "TWO_PATHS",
        "NO_PATH",
        "NEAR_NO_REFERENCES_SEGMENT",
        "NEAR_WRONG_EXTENSION",
        "NEAR_PARENT_SEGMENT",
        "NEAR_UPPERCASE_NAME",
        "NOT_A_STRING",
    }
)
FAMILY = "catalog_harness_skillref"
HEAD_TAG = "head:" + "0" * 40
GUIDANCE_POINTER = "/response/body/guidance"
RECORDED_PATH = "synthskill-a:references/topic/x.md"
REPLAYED_PATH = "synthskill-b:references/other/deeper/y-z.md"


def _vector_file() -> dict[str, Any]:
    document: dict[str, Any] = json.loads(VECTORS_PATH.read_text())
    return document


def _window(file: Mapping[str, Any]) -> Window:
    bounds = file["window"]
    return Window(
        start=datetime.fromisoformat(bounds["start"]), end=datetime.fromisoformat(bounds["end"])
    )


def _vector_problem(vector: Mapping[str, Any], window: Window) -> str | None:
    """Why ``vector`` does not hold in the Python normalizer, or None when it does."""
    try:
        result: Any = normalize_document(vector["document"], vector["normalizers"], window=window)
    except NormalizationError as error:
        result = error
    if vector["expect"] == "pass":
        return None if result == vector["normalized"] else f"normalizes to {result}"
    if not isinstance(result, NormalizationError):
        return "is not refused"
    return None if vector["error"] in str(result) else f"refused with {result}"


def test_shared_vectors_replay_through_the_python_normalizer() -> None:
    file = _vector_file()
    window = _window(file)
    ids = {vector["id"] for vector in file["vectors"]}
    assert REQUIRED_VECTORS <= ids, f"the vector file lacks {sorted(REQUIRED_VECTORS - ids)}"

    problems = {
        vector["id"]: problem
        for vector in file["vectors"]
        if (problem := _vector_problem(vector, window)) is not None
    }

    assert problems == {}, f"these skill reference vectors do not hold: {problems}"


def _http_case(guidance: Any = None) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": f"{FAMILY}_synthetic",
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": "none",
        "tags": [HEAD_TAG],
        "ledger_key": "HTTP GET /api/synthetic",
        "request": {
            "method": "GET",
            "path": "/api/synthetic",
            "query": {},
            "headers": {},
            "body": None,
        },
        "response": {
            "status": 200,
            "headers": {"content-type": "application/json"},
            "body": {"guidance": guidance},
        },
        "normalizers": {GUIDANCE_POINTER: NAME},
        "mask": [],
    }


def _corpus(tmp_path: Path, case: Mapping[str, Any]) -> Path:
    directory = tmp_path / "corpus"
    directory.mkdir()
    (directory / f"{case['name']}.json").write_text(json.dumps(case))
    manifest = {
        "schema_version": 3,
        "cases": [f"{case['name']}.json"],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
    }
    (directory / "manifest.json").write_text(json.dumps(manifest))
    return directory


def test_loader_admits_the_named_normalizer_on_a_response_string(tmp_path: Path) -> None:
    case = _http_case("Read @skill_reference@ before you plan.")
    refused: str | None = None

    try:
        loaded = corpus_v3.load_cases(_corpus(tmp_path, case))
    except CorpusError as error:
        loaded, refused = [], str(error)

    assert refused is None, f"the loader refused the case: {refused}"
    assert [item.get("normalizers") for item in loaded] == [{GUIDANCE_POINTER: NAME}]


@dataclass
class _AnswerDaemon:
    """A group daemon stand-in that answers every case with one fixed guidance string."""

    run_home: Path
    registry: SecretRegistry
    guidance: str

    def send(self, case: Mapping[str, Any]) -> Any:
        return {
            "status": 200,
            "headers": {"content-type": "application/json"},
            "body": {"guidance": self.guidance},
        }


def _replay_problem(case: Mapping[str, Any], daemon: _AnswerDaemon) -> str | None:
    """Why the case does not replay against ``daemon``, or None when it matches."""
    try:
        pilot_replay.replay_case(case, daemon=daemon)
    except (pilot_replay.ReplayMismatchError, NormalizationError) as error:
        return str(error)
    return None


@pytest.mark.parametrize(
    ("sentence", "other_sentence"),
    [
        ("Read {path} before you plan.", "Skip {path} before you plan."),
        ("{path}", "{path} is gone"),
    ],
    ids=["mid_sentence", "whole_value"],
)
def test_another_path_in_the_same_sentence_replays_green_and_another_sentence_does_not(
    tmp_path: Path, sentence: str, other_sentence: str
) -> None:
    case = _http_case()
    recorder = _AnswerDaemon(tmp_path, SecretRegistry(), sentence.format(path=RECORDED_PATH))
    refused: str | None = None
    try:
        collected = pilot_replay.collect_redact_normalize(
            case, daemon=recorder, after_pass_observation=None
        )
        case["response"] = collected.response
    except NormalizationError as error:
        refused = str(error)

    assert refused is None, f"the recording leg refused the named normalizer: {refused}"
    assert RECORDED_PATH not in json.dumps(case["response"]), "the recording pins the path"
    same = _AnswerDaemon(tmp_path, SecretRegistry(), sentence.format(path=REPLAYED_PATH))
    assert _replay_problem(case, same) is None, "another path in the same sentence differs"
    other = _AnswerDaemon(tmp_path, SecretRegistry(), other_sentence.format(path=REPLAYED_PATH))
    problem = _replay_problem(case, other)
    assert problem is not None and "differs at" in problem, f"another sentence replays: {problem}"
