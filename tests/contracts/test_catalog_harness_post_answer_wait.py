"""A v3 case's post-answer wait: the declaration's shape in the loader, and the file condition.

The shape vectors in ``catalog/post_answer_wait_vectors.json`` are shared with the Rust loader
test: each vector's wait is set on one pilot case in the loader's key order, and the loader either
accepts it or refuses it with the vector's text. The file condition is polled against a temporary
run root through ``post_answer_wait.settle``, with its poll gap and clock replaced: the replaced
gap is where the background work lands, and the replaced clock moves only when a gap passes, so
no test waits on the wall clock. The row condition is proven end to end against an isolated
daemon in ``test_catalog_harness_post_answer_wait_daemon.py``.
"""

from __future__ import annotations

import json
from collections.abc import Callable, Iterator, Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import corpus_v3
from tests.contracts.catalog import post_answer_wait
from tests.contracts.catalog.post_answer_wait import WAIT_KEY, PostAnswerWaitTimeout
from tests.contracts.http_corpus import CorpusError

VECTORS_FILE = Path(post_answer_wait.__file__).with_name("post_answer_wait_vectors.json")
VECTORS: list[dict[str, Any]] = json.loads(VECTORS_FILE.read_text())["vectors"]
BY_ID = {str(vector["id"]): vector for vector in VECTORS}
# The pilot case each vector's wait is set on; the Rust loader test reads the same case.
BASE_CASE = corpus_v3.V3_DIR / "tasks_http_create_large_body.json"
# The wait sits after the case's side effects, just before ``cors_headers`` in the key order.
WAIT_BEFORE = "cors_headers"
MARKER = "outputs/marker.txt"
UNUSED_RUN_URL = "postgresql://unused"


def _with_wait(wait: Any) -> dict[str, Any]:
    case = json.loads(BASE_CASE.read_text())
    ordered: dict[str, Any] = {}
    for key in corpus_v3.V3_KEY_ORDER:
        if key == WAIT_BEFORE:
            ordered[WAIT_KEY] = wait
        if key in case:
            ordered[key] = case[key]
    return ordered


def _corpus(tmp_path: Path, case: Mapping[str, Any]) -> Path:
    directory = tmp_path / "corpus"
    directory.mkdir()
    (directory / f"{case['name']}.json").write_text(json.dumps(case))
    manifest = {
        "schema_version": 3,
        "cases": [f"{case['name']}.json"],
        "families": {str(case["family"]): {"parity": "proxy", "origin": "python"}},
    }
    (directory / "manifest.json").write_text(json.dumps(manifest))
    return directory


def _loader_refusal(tmp_path: Path, wait: Any) -> tuple[list[dict[str, Any]], str | None]:
    try:
        return corpus_v3.load_cases(_corpus(tmp_path, _with_wait(wait))), None
    except CorpusError as error:
        return [], str(error)


ACCEPTED = sorted(name for name, vector in BY_ID.items() if vector["refusal"] is None)
REFUSED = sorted(name for name, vector in BY_ID.items() if vector["refusal"] is not None)


@pytest.mark.parametrize("vector_id", ACCEPTED)
def test_loader_accepts_a_well_formed_wait(tmp_path: Path, vector_id: str) -> None:
    wait = BY_ID[vector_id]["wait"]

    loaded, refusal = _loader_refusal(tmp_path, wait)

    assert refusal is None, f"{vector_id}: the loader refused the wait: {refusal}"
    assert [case.get(WAIT_KEY) for case in loaded] == [wait], f"{vector_id}: the wait was dropped"


@pytest.mark.parametrize("vector_id", REFUSED)
def test_loader_refuses_a_misshapen_wait(tmp_path: Path, vector_id: str) -> None:
    vector = BY_ID[vector_id]

    _, refusal = _loader_refusal(tmp_path, vector["wait"])

    assert refusal is not None and vector["refusal"] in refusal, (
        f"{vector_id}: the loader said {refusal}, not {vector['refusal']!r}"
    )


@dataclass
class Gaps:
    """The replaced poll gap and clock: each gap moves the clock by its length and runs the
    background step the test scripted for it, if any is left."""

    steps: list[Callable[[], None]] = field(default_factory=list)
    now: float = 0.0
    taken: list[float] = field(default_factory=list)

    def pause(self, seconds: float) -> None:
        self.taken.append(seconds)
        self.now += seconds
        if self.steps:
            self.steps.pop(0)()

    def clock(self) -> float:
        return self.now


@pytest.fixture
def gaps() -> Iterator[Gaps]:
    replaced = Gaps()
    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(post_answer_wait, "pause", replaced.pause)
        patch.setattr(post_answer_wait, "clock", replaced.clock)
        yield replaced


def _file_wait(contains: str | None = None, deadline: float = 2.0) -> dict[str, Any]:
    condition: dict[str, Any] = {"path": MARKER}
    if contains is not None:
        condition["contains"] = contains
    return {"file": condition, "deadline_seconds": deadline}


def _write(path: Path, text: str) -> Callable[[], None]:
    def step() -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    return step


def _timeout(wait: Mapping[str, Any], run_root: Path) -> str | None:
    try:
        post_answer_wait.settle(wait, run_url=UNUSED_RUN_URL, run_root=run_root)
    except PostAnswerWaitTimeout as error:
        return str(error)
    return None


def test_a_file_wait_returns_only_once_the_file_lands(tmp_path: Path, gaps: Gaps) -> None:
    marker = tmp_path / MARKER
    # The background work lands in the second gap: two polls see no file.
    gaps.steps = [lambda: None, _write(marker, "synthetic outcome\n")]

    post_answer_wait.settle(_file_wait(), run_url=UNUSED_RUN_URL, run_root=tmp_path)

    assert marker.exists(), f"the wait returned before the file landed, after gaps {gaps.taken}"
    assert gaps.taken == [post_answer_wait.POLL_SECONDS] * 2, f"the gaps taken: {gaps.taken}"


def test_a_file_wait_with_contains_waits_for_the_text(tmp_path: Path, gaps: Gaps) -> None:
    marker = tmp_path / MARKER
    _write(marker, "synthetic pending\n")()
    gaps.steps = [_write(marker, "synthetic settled\n")]

    post_answer_wait.settle(
        _file_wait(contains="settled"), run_url=UNUSED_RUN_URL, run_root=tmp_path
    )

    text = marker.read_text()
    assert "settled" in text, f"the wait returned on the text {text!r}"


def test_a_file_wait_that_never_holds_fails_at_its_deadline(tmp_path: Path, gaps: Gaps) -> None:
    refusal = _timeout(_file_wait(deadline=1.0), tmp_path)

    assert refusal is not None, f"no deadline failure after gaps {gaps.taken}"
    assert MARKER in refusal and "absent" in refusal, f"the failure names {refusal!r}"
    assert sum(gaps.taken) >= 1.0, f"the wait failed before its deadline: {gaps.taken}"


def test_a_file_wait_names_the_last_text_it_saw(tmp_path: Path, gaps: Gaps) -> None:
    marker = tmp_path / MARKER
    _write(marker, "synthetic pending\n")()

    refusal = _timeout(_file_wait(contains="settled", deadline=0.5), tmp_path)

    assert refusal is not None, f"no deadline failure after gaps {gaps.taken}"
    assert "settled" in refusal and "synthetic pending" in refusal, f"the failure: {refusal!r}"
