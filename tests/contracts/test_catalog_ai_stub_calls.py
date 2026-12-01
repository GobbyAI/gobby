"""The catalog_ai cases that capture their CLI stub's calls as a stub_calls side effect.

A case listed here declares the capture in its template, and its recording holds the calls.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from tests.contracts.catalog.fakes.stubs import STUB_CALLS_CHANNEL, stub_calls_problem

pytestmark = pytest.mark.unit

V3 = Path(__file__).resolve().parent / "v3"
# Each case and the stubs its request calls.
CASES: dict[str, tuple[str, ...]] = {
    "catalog_ai_decisions_transport_failure": ("lms",),
    "catalog_ai_embeddings_lmstudio_down_cooldown": ("lms",),
    "catalog_ai_embeddings_lmstudio_down_recover_case": ("lms",),
    "catalog_ai_embeddings_lmstudio_no_models_reload": ("lms",),
    "catalog_ai_switch_start_lmstudio_loaded_model": ("lms",),
    "catalog_ai_chat_claude_text": ("claude",),
    "catalog_ai_chat_claude_tool_callback": ("claude", "gcode"),
    "catalog_ai_chat_codex_events": ("codex",),
    "catalog_ai_chat_droid_text": ("droid",),
}


def _declared(case: dict[str, Any]) -> list[dict[str, Any]]:
    effects = case.get("side_effects", [])
    return [effect for effect in effects if effect["channel"] == STUB_CALLS_CHANNEL]


def _match(name: str) -> dict[str, Any]:
    """Return the case's match. The calls of two stubs are compared sorted by argv."""
    stubs = list(CASES[name])
    return {"stubs": stubs} if len(stubs) == 1 else {"stubs": stubs, "order": "argv"}


@pytest.mark.parametrize("name", CASES)
def test_a_template_declares_its_stub_calls(name: str) -> None:
    template = json.loads((V3 / "templates" / f"{name}.json").read_text())
    match = _match(name)
    assert stub_calls_problem(match) is None
    assert _declared(template) == [{"channel": STUB_CALLS_CHANNEL, "match": match}], (
        f"{name} declares {_declared(template)}"
    )
    manifest = json.loads((V3 / "manifest.json").read_text())
    stubs = manifest["groups"]["catalog_ai"][template["group"]]["stubs"]
    assert {*CASES[name]} <= {stub["name"] for stub in stubs}, (
        f"{name} lacks a stub of {CASES[name]}"
    )


@pytest.mark.parametrize("name", CASES)
def test_a_recording_holds_its_stub_calls(name: str) -> None:
    path = V3 / f"{name}.json"
    assert path.exists(), f"{name} is not recorded"
    declared = _declared(json.loads(path.read_text()))
    assert len(declared) == 1, f"{name} is recorded without its stub_calls"
    (effect,) = declared
    assert effect["match"] == _match(name), f"{name} captures {effect['match']}"
    recorded = effect["recorded"]
    called = {call["name"] for call in recorded}
    # A cooldown request calls no lms, but a chat case calls every stub it declares.
    quiet = CASES[name] == ("lms",) and not called
    assert quiet or called == {*CASES[name]}, f"{name} recorded {recorded}"
