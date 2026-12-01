"""The ``stub_calls`` side-effect channel: the loader's shape check and the case capture.

A case lists the run-local stubs whose calls it captures. The capture starts at the case
boundary (after the seeds), keeps only the listed stubs' calls, writes the run's own paths as
placeholders and, with ``order: "argv"``, sorts the calls so concurrent probes record in one
order. Pure unit tests over a hand-written stub call log: no daemon, no database.
"""

from __future__ import annotations

import os
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import corpus_v3
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_v3_redact import RUN_PLACEHOLDER

pytestmark = pytest.mark.unit

CHANNEL = "stub_calls"


def _effect(match: Any) -> dict[str, Any]:
    return {"channel": CHANNEL, "match": match}


def _append_calls(log: Path, *calls: tuple[str, ...]) -> None:
    """Append calls in the stub log's NUL-field format: name, argument count, arguments."""
    with log.open("ab") as handle:
        for name, *argv in calls:
            fields = [name, str(len(argv)), *argv]
            handle.write("".join(f"{field}\0" for field in fields).encode("utf-8"))


def _refusal(match: Any) -> str | None:
    try:
        corpus_v3._check_side_effect(_effect(match), "probe.json")
    except CorpusError as error:
        return str(error)
    return None


def test_the_loader_lists_the_stub_calls_channel() -> None:
    assert CHANNEL in corpus_v3.CHANNELS, "corpus_v3.CHANNELS has no stub_calls channel"


@pytest.mark.parametrize(
    "match",
    [
        {"stubs": ["synthstub"]},
        {"stubs": ["synthstub", "otherstub"], "order": "argv"},
    ],
)
def test_the_loader_accepts_a_stub_calls_capture(match: dict[str, Any]) -> None:
    assert _refusal(match) is None, f"the loader refused {match}: {_refusal(match)}"


@pytest.mark.parametrize(
    ("match", "detail"),
    [
        ({}, "stubs list"),
        ({"stubs": []}, "stubs list"),
        ({"stubs": "synthstub"}, "stubs list"),
        ({"stubs": [""]}, "bare executable name"),
        ({"stubs": ["sub/synthstub"]}, "bare executable name"),
        ({"stubs": [".."]}, "bare executable name"),
        ({"stubs": ["synthstub", "synthstub"]}, "twice"),
        ({"stubs": ["synthstub"], "order": "arrival"}, "order"),
        ({"stubs": ["synthstub"], "extra": True}, "unknown match keys"),
    ],
)
def test_the_loader_refuses_a_malformed_stub_calls_capture(
    match: dict[str, Any], detail: str
) -> None:
    refusal = _refusal(match)
    assert refusal is not None, f"the loader accepted the malformed capture {match}"
    assert "stub_calls" in refusal and detail in refusal, refusal


def _capture(log: Path, match: dict[str, Any], run_root: Path) -> Any:
    from tests.contracts.catalog.fakes.stubs import StubCallsCapture
    from tests.contracts.recorder_v3_seeds import SeededCase, response_paths_as_placeholders

    seeded = SeededCase()

    def placeholders(value: Any) -> Any:
        return response_paths_as_placeholders(value, seeded=seeded, run_root=run_root)

    return StubCallsCapture(log, match, placeholders=placeholders)


def test_the_capture_holds_the_listed_stubs_calls_after_the_boundary(tmp_path: Path) -> None:
    run_root = tmp_path / "run"
    run_root.mkdir()
    log = run_root / "stub-calls.log"
    # Startup probes and seed calls sit before the boundary.
    _append_calls(log, ("synthstub", "--version"), ("synthstub", "server", "status"))
    capture = _capture(log, {"stubs": ["synthstub"]}, run_root)
    _append_calls(
        log,
        ("synthstub", "server", "status"),
        ("otherstub", "--version"),
        ("synthstub", "load", f"{run_root}/models/synthetic model"),
        ("synthstub", "load", f"{os.path.realpath(run_root)}/cache"),
    )
    assert capture.drain() == [
        {"name": "synthstub", "argv": ["server", "status"]},
        {"name": "synthstub", "argv": ["load", f"{RUN_PLACEHOLDER}/models/synthetic model"]},
        {"name": "synthstub", "argv": ["load", f"{RUN_PLACEHOLDER}/cache"]},
    ]


def test_the_recorder_capture_reads_the_run_log_and_writes_the_checkout_as_a_placeholder(
    tmp_path: Path,
) -> None:
    from types import SimpleNamespace

    from tests.contracts.catalog import daemon_cases
    from tests.contracts.recorder_v3_isolation import stub_call_log
    from tests.contracts.recorder_v3_seeds import CHECKOUT_PLACEHOLDER, SeededCase

    run_root = tmp_path / "run"
    checkout = run_root / "checkout"
    checkout.mkdir(parents=True)
    daemon = SimpleNamespace(home=run_root / ".gobby-home")
    capture = daemon_cases.stub_calls_capture(
        daemon, {"stubs": ["synthstub"]}, seeded=SeededCase(checkout=checkout)
    )
    _append_calls(stub_call_log(run_root), ("synthstub", "index", str(checkout)))
    assert capture.drain() == [{"name": "synthstub", "argv": ["index", CHECKOUT_PLACEHOLDER]}]


def test_the_capture_of_an_absent_log_is_empty(tmp_path: Path) -> None:
    capture = _capture(tmp_path / "stub-calls.log", {"stubs": ["synthstub"]}, tmp_path)
    assert capture.drain() == []


def test_an_argv_ordered_capture_sorts_by_stub_then_argv(tmp_path: Path) -> None:
    log = tmp_path / "stub-calls.log"
    capture = _capture(log, {"stubs": ["synthstub", "otherstub"], "order": "argv"}, tmp_path)
    _append_calls(
        log,
        ("synthstub", "--version"),
        ("otherstub", "--version"),
        ("synthstub", "--help"),
        ("otherstub", "--version", "--json"),
    )
    assert capture.drain() == [
        {"name": "otherstub", "argv": ["--version"]},
        {"name": "otherstub", "argv": ["--version", "--json"]},
        {"name": "synthstub", "argv": ["--help"]},
        {"name": "synthstub", "argv": ["--version"]},
    ]
