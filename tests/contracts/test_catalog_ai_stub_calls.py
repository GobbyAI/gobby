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
TOOL_CHAT = ("gcode", "grok")
PROVIDERS = ("claude", "codex", "droid", "grok", "agy")
# Each case and the stubs whose calls it captures. The tool_timeout case is left out: its tool is
# killed 1 ms after the spawn, so a stub may or may not log its call first.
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
    "catalog_ai_chat_error_mapping": TOOL_CHAT,
    "catalog_ai_chat_explicit_routing": TOOL_CHAT,
    "catalog_ai_chat_grok_stop_reason": TOOL_CHAT,
    "catalog_ai_chat_invalid_tool_policy": TOOL_CHAT,
    "catalog_ai_chat_limits": TOOL_CHAT,
    "catalog_ai_chat_managed_lease_adapter_failure": TOOL_CHAT,
    "catalog_ai_chat_managed_lease_overlay_mismatch": TOOL_CHAT,
    "catalog_ai_chat_managed_lease_success": TOOL_CHAT,
    "catalog_ai_chat_max_tool_calls": TOOL_CHAT,
    "catalog_ai_chat_max_turns": TOOL_CHAT,
    "catalog_ai_chat_missing_message_content": TOOL_CHAT,
    "catalog_ai_chat_provider_errors": TOOL_CHAT,
    "catalog_ai_chat_read_only_tool_call": TOOL_CHAT,
    "catalog_ai_chat_tool_result_cap": TOOL_CHAT,
    "catalog_ai_providers_all_installed": PROVIDERS,
    "catalog_ai_providers_health_available": PROVIDERS,
    "catalog_ai_providers_health_error": PROVIDERS,
}
# The stubs a case calls, where they are not every stub it captures.
CALLED: dict[str, tuple[str, ...]] = {
    "catalog_ai_chat_error_mapping": (),
    "catalog_ai_chat_explicit_routing": (),
    "catalog_ai_chat_grok_stop_reason": ("grok",),
    "catalog_ai_chat_invalid_tool_policy": (),
    "catalog_ai_chat_limits": ("gcode",),
    "catalog_ai_chat_managed_lease_adapter_failure": (),
    "catalog_ai_chat_managed_lease_overlay_mismatch": (),
    "catalog_ai_chat_managed_lease_success": ("gcode",),
    "catalog_ai_chat_max_tool_calls": ("gcode",),
    "catalog_ai_chat_max_turns": ("gcode",),
    "catalog_ai_chat_missing_message_content": (),
    "catalog_ai_chat_provider_errors": (),
    "catalog_ai_chat_read_only_tool_call": ("gcode",),
    "catalog_ai_chat_tool_result_cap": ("gcode",),
    "catalog_ai_providers_all_installed": (),
    "catalog_ai_providers_health_available": (),
    "catalog_ai_providers_health_error": (),
}


def _declared(case: dict[str, Any]) -> list[dict[str, Any]]:
    effects = case.get("side_effects", [])
    return [effect for effect in effects if effect["channel"] == STUB_CALLS_CHANNEL]


def _match(name: str) -> dict[str, Any]:
    """Return the case's match. The calls of two or more stubs are compared sorted by argv."""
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
    # A cooldown request calls no lms.
    quiet = CASES[name] == ("lms",) and not called
    assert quiet or called == {*CALLED.get(name, CASES[name])}, f"{name} recorded {recorded}"
