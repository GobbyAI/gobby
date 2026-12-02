import ast
from pathlib import Path
from unittest.mock import patch

import httpx
import pytest

from gobby.hooks import inbox
from gobby.hooks.envelope_dedupe import ENVELOPE_ID_HEADER
from gobby.utils import daemon_url


@pytest.mark.asyncio
async def test_replay_sends_one_canonical_marker_envelope_id_and_bearer() -> None:
    envelope = {
        "headers": {
            "x-GOBBY-hook-replay": "0",
            "X-Gobby-Hook-Replay": "other",
            ENVELOPE_ID_HEADER.swapcase(): "stored",
            "aUtHoRiZaTiOn": "Bearer stored",
            "x-test-envelope-field": "retained",
        },
    }
    requests: list[httpx.Request] = []

    def receive(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        return httpx.Response(200)

    client = httpx.AsyncClient(
        base_url="http://replay.test", transport=httpx.MockTransport(receive)
    )
    with (
        patch.object(inbox, "read_local_api_token", return_value="operator-token"),
        patch.object(daemon_url, "resolve_daemon_url", return_value="http://replay.test"),
        patch.object(httpx, "AsyncClient", return_value=client),
    ):
        response = await inbox._post_envelope(envelope, envelope_id="actual")

    assert response.status_code == 200
    (request,) = requests
    assert request.url.raw_path == b"/api/hooks/execute"
    assert request.headers.get_list("X-Gobby-Hook-Replay") == ["1"]
    assert request.headers.get_list(ENVELOPE_ID_HEADER) == ["actual"]
    assert request.headers.get_list("Authorization") == ["Bearer operator-token"]
    assert request.headers["x-test-envelope-field"] == "retained"


@pytest.mark.unit
def test_record_read_handlers_with_qualified_dispatch_calls(tmp_path: Path) -> None:
    source = Path(__file__).resolve().parents[2] / "src" / "gobby"
    roots = (source / "servers" / "routes", source / "mcp_proxy")
    methods = {"get", "head", "options"}
    sinks = {
        "mailbox.send",
        "mailbox_service.send",
        "wake_dispatcher.dispatch_live_wake",
        "wake_dispatcher.dispatch_live_wakes",
        "wake_dispatcher.wake",
        "terminal_delivery.wake_sessions",
    }
    examined = 0
    findings: list[str] = []
    for root in roots:
        for path in sorted(root.rglob("*.py")):
            for handler in ast.walk(ast.parse(path.read_text(encoding="utf-8"))):
                if not isinstance(handler, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    continue
                decorators = [
                    item.func.attr
                    for item in handler.decorator_list
                    if isinstance(item, ast.Call) and isinstance(item.func, ast.Attribute)
                ]
                if not methods.intersection(decorators):
                    continue
                examined += 1
                for call in ast.walk(handler):
                    if not isinstance(call, ast.Call) or not isinstance(call.func, ast.Attribute):
                        continue
                    qualified = ast.unparse(call.func)
                    if any(qualified == sink or qualified.endswith(f".{sink}") for sink in sinks):
                        findings.append(
                            f"{path.relative_to(source)}:{call.lineno} {handler.name} {qualified}"
                        )

    evidence = tmp_path / "read-handler-dispatch.txt"
    evidence.write_text(
        f"Read handlers examined: {examined}\n" + "\n".join(findings), encoding="utf-8"
    )
    assert examined > 0
