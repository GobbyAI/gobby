"""The WS chat corpus: the 17 WS chat message types, recorded against scripted fake agents.

Every corpus test reads the committed corpus and first requires the family or its cases to
exist, so none passes on an absent corpus. The family records each of the 17 chat message types
of the daemon's WS dispatch table on the isolated daemon, with the web chat sandbox off and the
agent wire family's fake claude, codex and grok agents on that daemon's PATH. Where a handler
answers with a frame of its own, a case records that frame; where it has an inline error path, a
case records the error frame. POST /api/sessions/web-chat is the sessions family's row: this
family only enters chat through it and records no case of that route.
"""

from __future__ import annotations

import json
import os
import shutil
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import pilot_family, recorder_v3_agents
from tests.contracts.agent_wire.loader import CLIENTS
from tests.contracts.comms.credential_scan import find_credential_shapes
from tests.contracts.recorder_v3_isolation import PATH_BIN_NAME
from tests.contracts.recorder_v3_stores import ENGINES_KEY

FAMILY = "chat_ws"
PIN = ("chat_ws", "CHAT_WS")
# The 17 chat message types of the WS dispatch table, in the ledger's alphabetical order.
CHAT_TYPES = (
    "ask_user_response",
    "attach_to_session",
    "chat_message",
    "clear_chat",
    "continue_in_chat",
    "delete_chat",
    "detach_from_session",
    "heartbeat",
    "plan_approval_response",
    "send_to_cli_session",
    "set_agent",
    "set_mode",
    "set_project",
    "set_provider",
    "set_worktree",
    "stop_chat",
    "tool_approval_response",
)
# The frame each handler sends itself on its success path. heartbeat, stop_chat, set_mode,
# ask_user_response and tool_approval_response send none, and plan_approval_response answers
# only for a plan a live session holds.
REPLY_FRAMES = {
    "chat_message": "chat_stream",
    "clear_chat": "chat_cleared",
    "delete_chat": "chat_deleted",
    "set_project": "project_switched",
    "set_worktree": "worktree_switched",
    "set_agent": "agent_changed",
    "set_provider": "provider_switched",
    "continue_in_chat": "session_continued",
    "attach_to_session": "attach_to_session_result",
    "detach_from_session": "detach_from_session_result",
    "send_to_cli_session": "send_to_cli_session_result",
}
# The types whose handler refuses a malformed message inline with an error frame.
ERROR_TYPES = (
    "chat_message",
    "set_mode",
    "plan_approval_response",
    "set_project",
    "set_worktree",
    "set_agent",
    "set_provider",
    "continue_in_chat",
    "attach_to_session",
    "detach_from_session",
    "send_to_cli_session",
)
WELCOME = "connection_established"
WEB_CHAT_ROUTE_KEY = "HTTP POST /api/sessions/web-chat"


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, f"the {FAMILY} corpus has no recorded case"
    return cases


def _frames(texts: Any) -> list[dict[str, Any]]:
    frames: list[dict[str, Any]] = []
    for text in texts if isinstance(texts, list) else []:
        frame = json.loads(text) if isinstance(text, str) else None
        if isinstance(frame, dict):
            frames.append(frame)
    return frames


def _sent(case: dict[str, Any]) -> list[dict[str, Any]]:
    return _frames((case.get("invocation") or {}).get("frames"))


def _replies(case: dict[str, Any]) -> list[dict[str, Any]]:
    return _frames(case.get("response"))


def _reply_types(case: dict[str, Any]) -> set[str]:
    return {str(frame.get("type")) for frame in _replies(case)}


def _by_type() -> dict[str, list[dict[str, Any]]]:
    keys = set(pilot_family.ledger_keys())
    unledgered = [kind for kind in CHAT_TYPES if f"WS message {kind}" not in keys]
    assert not unledgered, f"chat types without a ledger row: {unledgered}"
    grouped: dict[str, list[dict[str, Any]]] = {kind: [] for kind in CHAT_TYPES}
    for case in _cases():
        kind = str(case.get("ledger_key", "")).removeprefix("WS message ")
        if case.get("kind") == "ws" and kind in grouped:
            grouped[kind].append(case)
    return grouped


def test_chat_ws_family_declared_with_the_sandbox_off_and_fake_agents() -> None:
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest does not declare the {FAMILY} family as a python proxy family"
    )
    entry = pilot_family.startup(FAMILY)
    engines = entry.get(ENGINES_KEY) or {}
    assert engines.get("web_chat_sandbox") is False, (
        f"the {FAMILY} startup does not turn the web chat sandbox off: {engines}"
    )
    agents = entry.get(recorder_v3_agents.FAKE_AGENTS_KEY) or {}
    missing = sorted(set(CLIENTS) - set(agents))
    assert not missing, f"the {FAMILY} startup puts no fake agent on PATH for {missing}"
    wrong = [c["name"] for c in _cases() if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"{FAMILY} cases outside the family prefix: {wrong}"


def test_every_ws_chat_type_has_a_case() -> None:
    grouped = _by_type()
    absent = [kind for kind, cases in grouped.items() if not cases]
    assert not absent, f"WS chat types with no {FAMILY} case: {absent}"


def test_chat_ws_cases_open_on_the_welcome_frame() -> None:
    cases = _cases()
    wrong: list[str] = []
    for case in cases:
        replies = _replies(case)
        if case.get("kind") != "ws" or not replies or replies[0].get("type") != WELCOME:
            wrong.append(str(case["name"]))
    assert not wrong, f"{FAMILY} cases that do not open on {WELCOME}: {wrong}"


def test_each_replying_type_records_its_reply_frame() -> None:
    grouped = _by_type()
    missing = [
        f"{kind}: {reply}"
        for kind, reply in REPLY_FRAMES.items()
        if not any(reply in _reply_types(case) for case in grouped[kind])
    ]
    assert not missing, f"WS chat types with no case recording their reply frame: {missing}"


def test_each_inline_error_path_records_an_error_frame() -> None:
    grouped = _by_type()
    missing = [
        kind
        for kind in ERROR_TYPES
        if not any("error" in _reply_types(case) for case in grouped[kind])
    ]
    assert not missing, f"WS chat types with no case recording their error frame: {missing}"


@pytest.mark.parametrize("provider", CLIENTS)
def test_chat_message_streams_from_each_fake_agent(provider: str) -> None:
    streamed = [
        str(case["name"])
        for case in _by_type()["chat_message"]
        if any(frame.get("provider") == provider for frame in _sent(case))
        and "chat_stream" in _reply_types(case)
    ]
    assert streamed, f"no chat_message case streams a reply from the fake {provider} agent"


def test_chat_ws_records_no_web_chat_route_case() -> None:
    cases = _cases()
    assert all(case.get("kind") == "ws" for case in cases), f"{FAMILY} holds a non-WS case"
    duplicates = [str(c["name"]) for c in cases if c.get("ledger_key") == WEB_CHAT_ROUTE_KEY]
    assert not duplicates, f"{FAMILY} records the sessions family's web chat route: {duplicates}"


def test_chat_ws_cases_hold_no_credential_shape() -> None:
    cases = _cases()
    findings = {
        str(case["name"]): shapes
        for case in cases
        if (shapes := find_credential_shapes(json.dumps(case, sort_keys=True)))
    }
    assert not findings, f"{FAMILY} cases hold credential shapes: {findings}"


def test_chat_ws_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, f"the {FAMILY} pin module is absent"
    assert sorted(pinned) == sorted(files), f"the {FAMILY} pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), f"{FAMILY} is not in the full pin"


def test_chat_ws_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"{FAMILY} files name bundled definitions: {findings}"


def _script(root: Path, binary: str) -> str:
    path = root / "scripts" / f"{binary}.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({"session": f"probe_{binary}", "lines": []}), encoding="utf-8")
    return f"scripts/{binary}.json"


def test_install_family_agents_puts_each_named_fake_first_on_the_run_path(tmp_path: Path) -> None:
    root = tmp_path / "corpus"
    path_bin = tmp_path / PATH_BIN_NAME
    path_bin.mkdir()
    block = {recorder_v3_agents.FAKE_AGENTS_KEY: {b: _script(root, b) for b in ("claude", "grok")}}
    launchers = recorder_v3_agents.install_family_agents(block, path_bin, root=root)
    assert sorted(launchers) == ["claude", "grok"], f"the installed launchers are {launchers}"
    for binary, launcher in launchers.items():
        assert shutil.which(binary, path=str(path_bin)) == str(launcher), (
            f"{binary} does not resolve to its launcher on the run PATH"
        )
        assert os.access(launcher, os.X_OK), f"the {binary} launcher is not executable"
        script = path_bin / f"{binary}.script.json"
        assert script.is_file() and script.read_text(encoding="utf-8") == (
            root / "scripts" / f"{binary}.json"
        ).read_text(encoding="utf-8"), f"the {binary} script is not beside its launcher"
    assert shutil.which("codex", path=str(path_bin)) is None, "an unnamed fake was installed"


@pytest.mark.parametrize(
    ("agents", "message"),
    [
        ({"droid": "scripts/droid.json"}, "droid"),
        ({"claude": "scripts/absent.json"}, "absent.json"),
    ],
)
def test_install_family_agents_refuses_an_unknown_binary_or_a_missing_script(
    tmp_path: Path, agents: dict[str, str], message: str
) -> None:
    root = tmp_path / "corpus"
    root.mkdir()
    path_bin = tmp_path / PATH_BIN_NAME
    path_bin.mkdir()
    block = {recorder_v3_agents.FAKE_AGENTS_KEY: agents}
    with pytest.raises(recorder_v3_agents.FakeAgentsError, match=message):
        recorder_v3_agents.install_family_agents(block, path_bin, root=root)
    assert not any(path_bin.iterdir()), "a refused block still wrote into the run PATH"
