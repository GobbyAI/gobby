"""Shared case checks for the agents launch family's test modules.

A required case is a kind plus the production seam (``module[:object]``, attribute) it
exercises. The helpers here look cases up in the committed corpus, break a seam so a reach
check can tell whether it ran, and install recording tripwires over the launch and signal
entry points so no test can start or signal a real process.
"""

from __future__ import annotations

import importlib
import subprocess
from collections.abc import Iterable, Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, NoReturn

import pytest

from tests.contracts import agents_launch_corpus

CORPUS_DIR = Path(__file__).resolve().parent / "agents_launch"
SIGNAL_CALLS = ("os.kill", "os.killpg")
# Text no recorded output contains, so a stubbed path cannot pass as recorded output.
BROKEN_PATH = "corpus reach check: production path broken"


@dataclass(frozen=True)
class Required:
    """One required case: its kind and the production seam (``module[:object]``, name)."""

    kind: str
    seam: tuple[str, str]


class PathBrokenError(BaseException):
    """Raised by a seam the reach checks have stubbed out.

    It derives from ``BaseException`` so no ``except Exception`` handler on the launch path
    can swallow it and hide that the stubbed seam ran.
    """


def broken(*_args: object, **_kwargs: object) -> NoReturn:
    raise PathBrokenError(BROKEN_PATH)


def launch_then_break(*_args: object, **_kwargs: object) -> NoReturn:
    """Stand in for a seam by starting a process, which the launcher guard must refuse."""
    subprocess.run(["synthetic-provider"], check=False)
    raise PathBrokenError(BROKEN_PATH)


@dataclass
class Tripwires:
    """The recording stubs standing in for entry points, and which of them were reached."""

    reached: list[str] = field(default_factory=list)


def install_tripwires(monkeypatch: pytest.MonkeyPatch, names: Iterable[str]) -> Tripwires:
    """Replace each dotted ``module.attribute`` that exists with a stub that records it."""
    wires = Tripwires()
    for name in names:
        module_name, attribute = name.rsplit(".", 1)
        module = importlib.import_module(module_name)
        if not hasattr(module, attribute):
            continue

        def tripwire(*_args: object, _name: str = name, **_kwargs: object) -> None:
            wires.reached.append(_name)

        monkeypatch.setattr(module, attribute, tripwire)
    return wires


def seam_target(seam: tuple[str, str]) -> tuple[object, str]:
    """Resolve ``module[:object]`` to the object that owns the seam's attribute."""
    path, attribute = seam
    module_name, _, qualname = path.partition(":")
    target: object = importlib.import_module(module_name)
    for part in filter(None, qualname.split(".")):
        target = getattr(target, part)
    return target, attribute


def committed() -> tuple[dict[str, Any], list[dict[str, Any]]]:
    return agents_launch_corpus.load_corpus(CORPUS_DIR)


def find_case(case_id: str) -> dict[str, Any] | None:
    _manifest, cases = committed()
    return next((case for case in cases if case.get("id") == case_id), None)


def outcome(case: dict[str, Any]) -> object:
    """Replay ``case``, answering ``BROKEN_PATH`` when a broken seam ran."""
    try:
        return agents_launch_corpus.replay_case(case)
    except PathBrokenError:
        return BROKEN_PATH


def expect_of(case_id: str) -> dict[str, Any]:
    """The recorded output of ``case_id``, asserting first that the corpus holds the case."""
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    expect: dict[str, Any] = case.get("expect", {})
    return expect


def calls_named(expect: Mapping[str, Any], method: str) -> list[dict[str, Any]]:
    return [call for call in expect.get("calls", []) if call.get("method") == method]


def sent(expect: Mapping[str, Any], command: str) -> list[dict[str, Any]]:
    return [frame for frame in expect.get("frames", []) if frame.get("command") == command]
