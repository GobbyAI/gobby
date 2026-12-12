"""Check the published chat contract against the Python corpus and focused tests."""

import json
import re
from pathlib import Path

from tests.contracts.test_chat_ws_corpus import CHAT_TYPES, ERROR_TYPES, REPLY_FRAMES, WELCOME

ROOT = Path(__file__).resolve().parents[2]
CAPTURES = ROOT / "tests/contracts/v3"
CONTRACT = ROOT / "docs/contracts/ws-chat.md"
POST_CASES = {
    "HTTP POST /api/sessions/web-chat": ("web_chat", "web_chat"),
    "HTTP POST /api/sessions/{session_id}/acp/close": ("acp_close", "session_id_acp_close"),
    "HTTP POST /api/sessions/{session_id}/acp/delete": ("acp_delete", "session_id_acp_delete"),
}
PYTHON_BRANCHES = {
    "Live ask-user response",
    "Live tool approval response",
    "Live plan approval response",
    "Provider stream error",
    "Interrupted stream",
    "ACP close success",
    "ACP delete success",
}


def _contract_rows() -> list[tuple[str, str, str]]:
    assert CONTRACT.is_file(), "missing docs/contracts/ws-chat.md"
    return re.findall(
        r"^\| (WS message [a-z_]+|HTTP POST [^|]+?|Python [^|]+?) \| `([^`]+)` \| `([^`]+)` \|$",
        CONTRACT.read_text(encoding="utf-8"),
        re.MULTILINE,
    )


def _check_python_oracle(handler: str, oracle: str) -> None:
    source_file, _, source_line = handler.partition(":")
    test_file, _, test_name = oracle.partition("::")
    source = ROOT / source_file
    test = ROOT / test_file
    assert source_file.startswith("src/") and source.is_file(), handler
    assert source_line.isdecimal() and 0 < int(source_line) <= len(
        source.read_text(encoding="utf-8").splitlines()
    ), handler
    assert test_file.startswith("tests/") and test.is_file(), oracle
    assert test_name.startswith("test_") and re.search(
        rf"^\s*(?:async )?def {re.escape(test_name)}\(",
        test.read_text(encoding="utf-8"),
        re.MULTILINE,
    ), oracle


def test_wire_contract_covers_dispatch_and_post_routes() -> None:
    rows = _contract_rows()
    assert {key for key, _, _ in rows if key.startswith("WS message ")} == {
        f"WS message {kind}" for kind in CHAT_TYPES
    }
    http_rows = [(key, file, status) for key, file, status in rows if key.startswith("HTTP POST ")]
    assert {key for key, _, _ in http_rows} == set(POST_CASES)
    for key, (route_case, admission_case) in POST_CASES.items():
        route_files = list(CAPTURES.glob(f"sessions_http_{route_case}*.json"))
        admission_files = [
            file
            for file in CAPTURES.glob(
                f"sessions_http_admission_post_sessions_{admission_case}_*.json"
            )
            if not file.name.endswith("_cors_preflight.json")
        ]
        assert route_files and admission_files, key
        assert sorted(file for row, file, _ in http_rows if row == key) == sorted(
            file.name for file in route_files + admission_files
        ), key
    for key, file, status in http_rows:
        case = json.loads((CAPTURES / file).read_text(encoding="utf-8"))
        assert case["ledger_key"] == key, file
        assert str(case["response"]["status"]) == status, file

    oracles = [
        (key.removeprefix("Python "), handler, test)
        for key, handler, test in rows
        if key.startswith("Python ")
    ]
    assert {branch for branch, _, _ in oracles} == PYTHON_BRANCHES
    for _, handler, test in oracles:
        _check_python_oracle(handler, test)


def test_wire_contract_cites_ordered_frame_sequences() -> None:
    rows = [
        (key, file, frames)
        for key, file, frames in _contract_rows()
        if key.startswith("WS message ")
    ]
    capture_files = sorted(file.name for file in CAPTURES.glob("chat_ws_*.json"))
    assert capture_files, "missing chat_ws corpus"
    assert sorted(file for _, file, _ in rows) == capture_files

    replies: dict[str, set[str]] = {kind: set() for kind in CHAT_TYPES}
    for key, file, documented in rows:
        case = json.loads((CAPTURES / file).read_text(encoding="utf-8"))
        assert case["ledger_key"] == key, file
        frames = [json.loads(frame) for frame in case["response"]]
        types = [str(frame["type"]) for frame in frames]
        assert types and types[0] == WELCOME, file
        sequence = [
            f"chat_stream[done={json.dumps(frame['done'])}]" if kind == "chat_stream" else kind
            for kind, frame in zip(types, frames, strict=True)
        ]
        assert documented.split(", ") == sequence, file
        replies[key.removeprefix("WS message ")].update(types[1:])

    assert {kind for kind, frames in replies.items() if "error" in frames} == set(ERROR_TYPES)
    for kind, reply in REPLY_FRAMES.items():
        assert reply in replies[kind], kind
