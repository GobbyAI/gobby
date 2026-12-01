"""The pilot send policy, checked on the materialized request with a counting transport.

A counting transport stands in for the socket: a refused request must never reach it. The
operator bearer is a generated bootstrap key in a temporary run home; every other credential is
built here in the header shape its recipe sends.
"""

from __future__ import annotations

import hashlib
import itertools
import json
import re
import secrets
import shutil
import time
import uuid
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import httpx
import pytest

from gobby.files_home_http import FILES_PROXY_HOP_HEADER
from gobby.servers.auth_service import _AGENT_CAPABILITY_MATRIX
from gobby.servers.browser_sessions import PREFIX as BROWSER_COOKIE_PREFIX
from tests.contracts import (
    pilot_key_set,
    pilot_policy,
    pilot_scan,
    pilot_send,
    recorder_v3_credentials,
)
from tests.contracts.pilot_policy import FamilyPolicyError, LivenessError, SendRefusedError
from tests.contracts.pilot_send import ClientPool, PolicyTransport
from tests.contracts.recorder_v3_seeds import case_project_id

pytestmark = pytest.mark.unit

CONTRACTS = Path(__file__).resolve().parent
REPO_ROOT = CONTRACTS.parents[1]
PORT = 47301
ORIGIN = f"http://127.0.0.1:{PORT}"
ACTIVATION = ("/api/admin/restart", "/api/admin/shutdown")
ADMITTING = ("operator", "api_key:holder", "cookie:holder", "break_glass", "agent_run:seat")
REFUSED_ON_ACTIVATION = (*ADMITTING, "signed:seat", "none")
SELECTORS = (
    "X-Gobby-Session-Id",
    "X-Gobby-Agent-Run-Id",
    "X-Gobby-Managed-Execution-Id",
    "X-Gobby-Terminal-Context",
)
PROOF_SHAPE_PINS = {
    ("tests/contracts/v3/grant_encoding.json", "/header"): (
        "5315d30e14e8b2c34c807f26146f912b5831fa06859da79671080b3414c4f3f2"
    ),
    ("tests/contracts/comms/edge/teams.json", "/routes/0/body/keys/0/n"): (
        "65d77d62b015eec21694341a2da40b5b510482088e48d26209fca7e2db0263e3"
    ),
    (
        "tests/contracts/v3/catalog_ai_decisions_box.json",
        "/seed/1/file/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/catalog_ai_decisions_box.json",
        "/seed/2/file/content_base64",
    ): "f6f080eff0aa9036287c6a5e5c9b1aba0fa929d7a6cec4e113c2d335214a3e32",
    (
        "tests/contracts/v3/catalog_ai_decisions_box.json",
        "/side_effects/0/recorded/0/body/questions/logo/instructions/1/image_url/url",
    ): "58b01db52addce15ac93e3a4f3c54b6323aac6219db9538c67c911459a83f1cf",
    (
        "tests/contracts/v3/catalog_ai_decisions_box.json",
        "/side_effects/0/recorded/0/body/questions/button/instructions/1/image_url/url",
    ): "2ff9ee26df9ee8261f72c295f9c017d5360a6cf82957076290158e877cb93284",
    (
        "tests/contracts/v3/templates/catalog_ai_decisions_box.json",
        "/seed/1/file/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/templates/catalog_ai_decisions_box.json",
        "/seed/2/file/content_base64",
    ): "f6f080eff0aa9036287c6a5e5c9b1aba0fa929d7a6cec4e113c2d335214a3e32",
    (
        "tests/contracts/v3/catalog_ai_decisions_box_dimensions.json",
        "/seed/1/file/content_base64",
    ): "c7028342c20f062c4969f4da52b33ca80611843ecfc308d30f412ada4094fc9d",
    (
        "tests/contracts/v3/templates/catalog_ai_decisions_box_dimensions.json",
        "/seed/1/file/content_base64",
    ): "c7028342c20f062c4969f4da52b33ca80611843ecfc308d30f412ada4094fc9d",
    (
        "tests/contracts/v3/catalog_ai_vision_local_upload.json",
        "/seed/1/file/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/catalog_ai_vision_local_upload.json",
        "/request/multipart/0/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/catalog_ai_vision_local_upload.json",
        "/side_effects/0/recorded/1/body/messages/1/content/0/image_url/url",
    ): "58b01db52addce15ac93e3a4f3c54b6323aac6219db9538c67c911459a83f1cf",
    (
        "tests/contracts/v3/templates/catalog_ai_vision_local_upload.json",
        "/seed/1/file/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/templates/catalog_ai_vision_local_upload.json",
        "/request/multipart/0/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/catalog_ai_vision_error_mapping.json",
        "/seed/1/file/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/catalog_ai_vision_error_mapping.json",
        "/request/multipart/0/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/catalog_ai_vision_error_mapping.json",
        "/side_effects/0/recorded/1/body/messages/1/content/0/image_url/url",
    ): "58b01db52addce15ac93e3a4f3c54b6323aac6219db9538c67c911459a83f1cf",
    (
        "tests/contracts/v3/templates/catalog_ai_vision_error_mapping.json",
        "/seed/1/file/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/templates/catalog_ai_vision_error_mapping.json",
        "/request/multipart/0/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/catalog_ai_vision_invalid_description.json",
        "/seed/1/file/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/catalog_ai_vision_invalid_description.json",
        "/request/multipart/0/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/catalog_ai_vision_invalid_description.json",
        "/side_effects/0/recorded/1/body/messages/1/content/0/image_url/url",
    ): "58b01db52addce15ac93e3a4f3c54b6323aac6219db9538c67c911459a83f1cf",
    (
        "tests/contracts/v3/templates/catalog_ai_vision_invalid_description.json",
        "/seed/1/file/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
    (
        "tests/contracts/v3/templates/catalog_ai_vision_invalid_description.json",
        "/request/multipart/0/content_base64",
    ): "620344115048be77d08e487064d481c51771bdfd94724cc597d756265f1e6e62",
}
# The content_base64 archive seed of each skills ZIP and scanner-companion install, in its
# template and its recording (tests/contracts/catalog/catalog_skills/zip_seeds.py).
ARCHIVE_SEED_PINS = {
    "zip_valid": "b5649c73e63d5d55b68afe58636ff53faed0135c1facf2da3c2ac47ccba7a8ba",
    "zip_traversal": "c1521f03a3fdec0d5de8a5802934f23697c65c34338b499f375f78ebc78cbca2",
    "zip_absolute": "edea88aef7e7bb326fa34e9fe2657ecf00341bab0964e542fdaadae58fcace8d",
    "zip_symlink": "955c3c28084fed7329d351ae361bf92ccc85356e22cee8f64a7a8f2bc28a5790",
    "zip_many_members": "4e7537b53c3dd11fbf781eeb6245175407e01f977b9fd6f941de3bacb67026bc",
    "zip_ratio": "a317fd39c275d98e7fa3800dd9c0163a9398514de0052e9abc452f05606e23bd",
    "zip_failure_cleanup": "e06749e95e84344adca7e45a6ca954623fef76ee8f61eaf50d4625cb8493a4ac",
    "scanner_companion": "d841fcf404de3618b992bf9a73929e34427475786a455ac7924772331a77b999",
}
PROOF_SHAPE_PINS |= {
    (
        f"tests/contracts/v3/{folder}catalog_skills_mcp_install_skill_{scenario}.json",
        "/seed/2/file/content_base64",
    ): digest
    for scenario, digest in ARCHIVE_SEED_PINS.items()
    for folder in ("", "templates/")
}
ROUTE_COUNTS = {
    "tasks_http": 17,
    "gateway": 9,
    "matrix_get": 18,
    "matrix_post_safe": 11,
    "matrix_post_refusal_only": 8,
    "activation": 2,
    "hooks": 1,
    "recipes": 3,
    "a1_runtime": 4,
}
TOOL_COUNTS = {
    "gobby": 4,
    "gobby-tasks": 37,
    "gobby-tasks-ops": 12,
    "gobby-tasks-unknown": 4,
    "gobby-hub": 2,
    "gobby-config": 3,
    "gobby-results": 1,
    "gobby-sessions": 2,
    "corpus-stdio": 8,
}
MCP_CREDENTIALS = {
    "paths": ["/mcp"],
    "methods": ["POST", "GET", "DELETE"],
    "credentials": ["operator"],
    "selector_headers": False,
    "exceptions": {"gateway_mcp_agent_run_rejected": "agent_run"},
}


class _Counting(httpx.BaseTransport):
    """Answers every request it receives and counts it; a refused request never arrives."""

    def __init__(self, answer: httpx.Response | None = None) -> None:
        self.requests: list[httpx.Request] = []
        self._answer = answer

    def handle_request(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        if self._answer is not None and len(self.requests) == 1:
            return self._answer
        return httpx.Response(200, json={})


def _run_root(tmp_path: Path) -> tuple[Path, str]:
    """A run root whose home holds a generated bootstrap key; returns the root and the key."""
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    return home.parent, operator


def _headers(credential: str, operator: str) -> dict[str, str]:
    """The headers a recipe of this credential kind sends."""
    kind = credential.split(":", 1)[0]
    agent = "gobby-agent-v1." + secrets.token_urlsafe(48)
    shapes: dict[str, dict[str, str]] = {
        "none": {},
        "operator": {"Authorization": f"Bearer {operator}"},
        "grant": {"Authorization": f"Bearer {operator}", "X-Gobby-Runtime-Grant": "g" * 32},
        "api_key": {"Authorization": "Bearer gobby_" + secrets.token_hex(24)},
        "cookie": {"Cookie": "gobby_session=" + secrets.token_hex(32)},
        "break_glass": {"X-Gobby-Break-Glass": secrets.token_urlsafe(32)},
        "session": {"Authorization": f"Bearer {agent}", "X-Gobby-Session-Id": str(uuid.uuid4())},
        "agent_run": {
            "Authorization": f"Bearer {agent}",
            "X-Gobby-Agent-Run-Id": str(uuid.uuid4()),
            "X-Gobby-Session-Id": str(uuid.uuid4()),
        },
        "signed": {
            "X-Gobby-Signed-Payload": secrets.token_urlsafe(32),
            "X-Gobby-Signed-Nonce": secrets.token_urlsafe(32),
            "X-Gobby-Signed-Mac": secrets.token_hex(32),
        },
        "grant_for": {"Authorization": f"Bearer {agent}", "X-Gobby-Runtime-Grant": "g" * 32},
    }
    return dict(shapes[kind])


def _case(name: str, credential: str, method: str, path: str, **request: Any) -> dict[str, Any]:
    return {
        "name": name,
        "kind": "http",
        "credential": credential,
        "request": {"method": method, "path": path, "query": {}, "headers": {}, **request},
    }


def _send(
    tmp_path: Path,
    case: Mapping[str, Any],
    *,
    url: str | httpx.URL | None = None,
    headers: Mapping[str, str] | list[tuple[str, str]] | None = None,
    body: Any = None,
    policy: Mapping[str, Any] | None = None,
    extra_headers: Mapping[str, str] | None = None,
) -> tuple[_Counting, BaseException | None]:
    """Send ``case`` (or the given request parts) through a PolicyTransport over a counter.

    Without ``headers`` the case's recipe headers for this run root are sent, with
    ``extra_headers`` merged over them.
    """
    run_root, operator = _run_root(tmp_path)
    counting = _Counting()
    transport = PolicyTransport(
        counting, case=case, run_root=run_root, origin=ORIGIN, policy=policy
    )
    request = case["request"]
    merged: Any = headers
    if headers is None:
        merged = {**_headers(case["credential"], operator), **(extra_headers or {})}
    target = url if url is not None else f"{ORIGIN}{request['path']}"
    with httpx.Client(transport=transport, trust_env=False) as client:
        try:
            client.request(request["method"], target, headers=merged, json=body)
        except SendRefusedError as error:
            return counting, error
    return counting, None


def _assert_refused(counting: _Counting, error: BaseException | None, what: str) -> None:
    assert len(counting.requests) == 0, f"{what} reached the transport"
    assert isinstance(error, SendRefusedError), f"{what} was not refused by the policy"


def _tool_call(server: str, tool: str, arguments: Mapping[str, Any]) -> dict[str, Any]:
    return {
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "call_tool",
            "arguments": {"server_name": server, "tool_name": tool, "arguments": dict(arguments)},
        },
    }


UNLISTED_TOOLS = json.loads(
    '[{"server": "synthetic-agents", "tool": "spawn_worker"},'
    ' {"server": "synthetic-agents", "tool": "stop_worker"},'
    ' {"server": "synthetic-sessions", "tool": "type_keys"}]'
)


def test_unlisted_tool_refused_before_dispatch(tmp_path: Path) -> None:
    for entry in UNLISTED_TOOLS:
        server, tool = entry["server"], entry["tool"]
        rest = _case("synthetic_rest", "operator", "POST", f"/api/mcp/{server}/tools/{tool}")
        _assert_refused(*_send(tmp_path / f"r-{tool}", rest, body={}), f"REST {server}:{tool}")
        mcp = _case("synthetic_mcp", "operator", "POST", "/mcp")
        sent = _send(tmp_path / f"m-{tool}", mcp, body=_tool_call(server, tool, {}))
        _assert_refused(*sent, f"/mcp {server}:{tool}")


@pytest.mark.parametrize("path", ACTIVATION)
@pytest.mark.parametrize("credential", REFUSED_ON_ACTIVATION)
def test_admitting_credentials_refused_on_activation_routes(
    tmp_path: Path, credential: str, path: str
) -> None:
    case = _case("synthetic_activation", credential, "POST", path)
    _assert_refused(*_send(tmp_path, case), f"{credential} on {path}")


def test_session_credential_allowed_on_activation_routes_with_liveness_check(
    tmp_path: Path,
) -> None:
    for pid, alive, auth_status in ((11, True, 200), (10, False, 200), (10, True, 503)):
        with pytest.raises(LivenessError):
            pilot_policy.check_activation_liveness(
                expected_pid=10, pid=pid, alive=alive, auth_status=auth_status
            )
    pilot_policy.check_activation_liveness(expected_pid=10, pid=10, alive=True, auth_status=200)
    for path in ACTIVATION:
        case = _case("synthetic_activation", "session:live", "POST", path)
        counting, error = _send(tmp_path / path.rsplit("/", 1)[1], case)
        assert error is None and len(counting.requests) == 1, f"a session case on {path} is refused"


def _pool_client(tmp_path: Path, transport: httpx.BaseTransport, case: Mapping[str, Any]) -> Any:
    run_root, _operator = _run_root(tmp_path)
    return ClientPool(ORIGIN, run_root=run_root, transport=transport).client(case)


def test_client_ignores_proxy_environment(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "all_proxy"):
        monkeypatch.setenv(name, "http://203.0.113.9:3128")
    counting = _Counting()
    client = _pool_client(
        tmp_path, counting, _case("synthetic_probe", "none", "GET", "/api/auth/status")
    )
    assert client.trust_env is False, "the policy client reads proxy settings from the environment"
    client.get("/api/auth/status")
    assert len(counting.requests) == 1, "the request did not go through the policy transport"


def test_client_does_not_follow_redirects(tmp_path: Path) -> None:
    redirect = httpx.Response(302, headers={"Location": "http://203.0.113.9/elsewhere"})
    counting = _Counting(redirect)
    case = _case("synthetic_probe", "none", "GET", "/api/auth/status")
    client = _pool_client(tmp_path, counting, case)
    with pytest.raises(SendRefusedError):
        client.get("/api/auth/status", follow_redirects=True)
    assert len(counting.requests) == 1, "the redirect target was requested"
    assert client.follow_redirects is False, "the policy client follows redirects by default"


@pytest.mark.parametrize(
    "target",
    [
        "http://203.0.113.9/api/tasks",
        f"http://user@127.0.0.1:{PORT}/api/tasks",
        f"{ORIGIN}//203.0.113.9/api/tasks",
        f"{ORIGIN}/api/tasks%0d%0aX-Injected:%201",
    ],
    ids=["absolute", "userinfo", "double-slash", "control-character"],
)
def test_non_origin_form_paths_refused(tmp_path: Path, target: str) -> None:
    case = _case("synthetic_tasks", "operator", "GET", "/api/tasks")
    _assert_refused(*_send(tmp_path, case, url=target), f"the request target {target!r}")


def test_fresh_cookie_jar_per_credential(tmp_path: Path) -> None:
    setter = httpx.Response(200, headers={"Set-Cookie": "gobby_session=" + "c" * 64 + "; Path=/"})
    counting = _Counting(setter)
    run_root, operator = _run_root(tmp_path)
    pool = ClientPool(ORIGIN, run_root=run_root, transport=counting)
    cookie_case = _case("synthetic_cookie", "cookie:holder", "GET", "/api/auth/status")
    pool.client(cookie_case).get("/api/auth/status", headers=_headers("cookie", operator))
    none_case = _case("synthetic_none", "none", "GET", "/api/auth/status")
    pool.client(none_case).get("/api/auth/status")
    crossed = "cookie" in counting.requests[-1].headers  # computed first: no value is printed
    assert not crossed, "a cookie crossed to another credential"
    assert pool.client(cookie_case) is not pool.client(none_case), "credentials share a client"


def test_unlisted_header_override_refused(tmp_path: Path) -> None:
    evil = {"X-Evil": "1"}
    case = _case("synthetic_tasks", "operator", "GET", "/api/tasks", headers=evil)
    _assert_refused(*_send(tmp_path / "evil", case, extra_headers=evil), "an unlisted header")
    accept = {"Accept": "application/json"}
    listed = _case("synthetic_tasks", "operator", "GET", "/api/tasks", headers=accept)
    counting, error = _send(tmp_path / "listed", listed, extra_headers=accept)
    assert error is None and len(counting.requests) == 1, "a listed header override is refused"
    kept = counting.requests[0].headers["accept"] == "application/json"
    assert kept, "the override is lost"


def test_path_argument_outside_run_root_refused(tmp_path: Path) -> None:
    path = "/api/mcp/gobby-tasks/tools/close_task"
    for name, argument in (("absolute", "/var/tmp/elsewhere"), ("parent", "../escape")):
        case = _case("synthetic_close", "operator", "POST", path)
        body = {"task_id": "#1", "project_path": argument}
        _assert_refused(*_send(tmp_path / name, case, body=body), f"a {name} project_path")
    inside = _case("synthetic_close", "operator", "POST", path)
    root = tmp_path / "inside" / "run" / "projects" / "synthetic_close"
    counting, error = _send(
        tmp_path / "inside", inside, body={"task_id": "#1", "project_path": str(root)}
    )
    assert error is None and len(counting.requests) == 1, "a path under the run root is refused"


def test_inner_tool_of_mcp_call_tool_and_rest_routes_checked(tmp_path: Path) -> None:
    mcp = _case("synthetic_mcp", "operator", "POST", "/mcp")
    unlisted = _tool_call("synthetic-unlisted", "anything", {})
    _assert_refused(*_send(tmp_path / "mcp", mcp, body=unlisted), "an unlisted /mcp inner call")
    rest = _case("synthetic_body", "operator", "POST", "/api/mcp/tools/call")
    body = {"server_name": "synthetic-unlisted", "tool_name": "anything", "arguments": {}}
    _assert_refused(*_send(tmp_path / "rest", rest, body=body), "an unlisted body-route call")
    listed = _tool_call("gobby-tasks", "get_task", {"task_id": "#1"})
    counting, error = _send(tmp_path / "listed", mcp, body=listed)
    assert error is None and len(counting.requests) == 1, "a listed inner call is refused"


def test_proxy_discovery_refusal_allowed_only_for_listed_targets(tmp_path: Path) -> None:
    mcp = _case("synthetic_mcp", "operator", "POST", "/mcp")
    refused = (
        _tool_call("corpus-elsewhere", "echo", {}),
        _tool_call("corpus-stdio", "another_missing_tool", {}),
    )
    for index, body in enumerate(refused):
        _assert_refused(*_send(tmp_path / f"no-{index}", mcp, body=body), "an unlisted target")
    listing = _case("synthetic_listing", "operator", "GET", "/api/mcp/corpus-elsewhere/tools")
    _assert_refused(*_send(tmp_path / "listing", listing), "an unlisted server listing")
    for index, body in enumerate(
        (_tool_call("corpus-unknown", "echo", {}), _tool_call("corpus-stdio", "no_such_tool", {}))
    ):
        counting, error = _send(tmp_path / f"ok-{index}", mcp, body=body)
        assert error is None and len(counting.requests) == 1, (
            "a listed discovery refusal is refused"
        )


def _ledger_keys() -> set[str]:
    text = (REPO_ROOT / "docs" / "port" / "ledger.md").read_text()
    return set(re.findall(r"`HTTP ([A-Z*]+ /\S*)`", text))


def test_inventory_pair_counts_pinned_and_every_pair_known() -> None:
    policy = pilot_policy.load_policy()
    routes, tools = policy["routes"], policy["tools"]
    assert {block: len(routes.get(block, [])) for block in ROUTE_COUNTS} == ROUTE_COUNTS, (
        "a route block's pair count differs from its pin"
    )
    assert {server: len(tools.get(server, [])) for server in TOOL_COUNTS} == TOOL_COUNTS
    assert policy["pipelines"] == ["synthetic-big-step"], "the pipeline list differs from its pin"
    assert len(policy["daemon_side"]) == 4, "the daemon-side list differs from its pin"
    assert len(policy["header_overrides"]) == 16, "the header override list differs from its pin"
    assert policy["mcp_credentials"] == MCP_CREDENTIALS, "the /mcp credential block differs"
    assert len(policy["CONFINED_FIELDS"]) == 1, "the confined-value list differs from its pin"
    entries = pilot_scan.load_proof_shape_allowed(policy)
    assert {(entry.file, entry.pointer): entry.sha256 for entry in entries} == PROOF_SHAPE_PINS
    for (file, pointer), digest in PROOF_SHAPE_PINS.items():
        node: Any = json.loads((REPO_ROOT / file).read_text())
        for token in pointer.lstrip("/").split("/"):
            node = node[int(token)] if isinstance(node, list) else node[token]
        assert hashlib.sha256(node.encode()).hexdigest() == digest, f"{file}{pointer} changed"
    known = _ledger_keys() | {f"{row.method} {row.route}" for row in _AGENT_CAPABILITY_MATRIX}
    for block, pairs in routes.items():
        for pair in pairs:
            text = f"{pair['method']} {pair['route']}"
            assert text in known or pair.get("reason"), f"{block}: {text} is not a known pair"


def test_daemon_side_entries_name_what_their_kind_calls() -> None:
    entries = pilot_policy.load_policy()["daemon_side"]
    calls = [entry for entry in entries if entry["kind"] in ("mcp_call", "pipeline_mcp_step")]
    commands = [entry for entry in entries if entry["kind"] == "run_command"]
    assert len(calls) + len(commands) == len(entries), "a daemon-side entry has an unknown kind"
    unnamed = [entry for entry in calls if not (entry.get("server") and entry.get("tool"))]
    assert unnamed == [], "a daemon-side call entry names no server or no tool"
    assert all(entry.get("argv") for entry in commands), "a run_command entry names no argv"


def test_tasks_preflight_block_holds_one_options_pair_per_tasks_route() -> None:
    routes = pilot_policy.load_policy()["routes"]
    preflight = routes.get("tasks_http_preflight", [])
    pairs = [(pair.get("method"), pair.get("route")) for pair in preflight]
    templates = {pair["route"] for pair in routes["tasks_http"]}
    assert {route for _method, route in pairs} == templates, (
        "the preflight routes differ from the tasks route templates"
    )
    assert len(pairs) == len(set(pairs)), "the preflight block repeats a pair"
    assert all(pair.get("method") == "OPTIONS" and pair.get("reason") for pair in preflight), (
        "a preflight pair is not OPTIONS or carries no reason"
    )


def test_pct23_task_ref_matches_its_route_and_a_literal_hash_is_refused(tmp_path: Path) -> None:
    literal = _case("synthetic_get_ref", "operator", "GET", "/api/tasks/#12")
    _assert_refused(*_send(tmp_path / "literal", literal), "a literal # in the path")
    encoded = _case("synthetic_get_ref", "operator", "GET", "/api/tasks/%2312")
    counting, error = _send(tmp_path / "encoded", encoded)
    assert error is None and len(counting.requests) == 1, "a %23 task ref does not match its route"


# A route segment ``{name:converter}``: ``path`` takes one or more remaining segments, every
# other converter takes exactly one.
_CONVERTER = re.compile(r"\{[a-z_]+:[a-z]+\}")
CONVERTER_VECTORS = (
    ("/api/synthetic/{rest:path}", "/api/synthetic/one", True),
    ("/api/synthetic/{rest:path}", "/api/synthetic/one/two/three.md", True),
    ("/api/synthetic/{item:int}", "/api/synthetic/7", True),
    ("/api/synthetic/{item:str}/tail", "/api/synthetic/one/tail", True),
    ("/api/synthetic/{rest:path}", "/api/synthetic", False),
    ("/api/synthetic/{rest:path}", "/api/synthetic/", False),
    ("/api/synthetic/{rest:path}", "/api/other/one", False),
    ("/api/synthetic/{item:int}", "/api/synthetic/7/8", False),
    ("/api/synthetic/{item:str}/tail", "/api/synthetic/one/two/tail", False),
)


def _converter_pairs() -> list[tuple[str, str]]:
    """Every inventory pair, the family files' included, whose route has a converter segment."""
    policy = pilot_policy.load_policy()
    merged = pilot_policy.effective_policy(policy, pilot_policy.load_family_policies(policy=policy))
    return sorted(
        {
            (str(pair["method"]), str(pair["route"]))
            for pairs in merged["routes"].values()
            for pair in pairs
            if _CONVERTER.search(str(pair["route"]))
        }
    )


CONVERTER_PAIRS = _converter_pairs()


def _concrete(route: str, rest: str) -> str:
    """``route`` with each placeholder filled: a path converter by ``rest``, others by one word."""
    filled = []
    for segment in route.split("/"):
        if segment.startswith("{") and segment.endswith(":path}"):
            filled.append(rest)
        elif segment.startswith("{"):
            filled.append("synthetic")
        else:
            filled.append(segment)
    return "/".join(filled)


def test_converter_segment_matches_by_its_converter() -> None:
    assert CONVERTER_PAIRS, "no inventory pair uses a converter segment"
    wrong = {
        f"{template} ~ {path}": expected
        for template, path, expected in CONVERTER_VECTORS
        if pilot_policy.route_matches(template, path) is not expected
    }
    assert wrong == {}, f"route_matches disagrees with the converter rule (expected shown): {wrong}"


@pytest.mark.parametrize("pair", CONVERTER_PAIRS, ids=[f"{m} {r}" for m, r in CONVERTER_PAIRS])
def test_inventory_converter_pair_admits_a_concrete_path(
    tmp_path: Path, pair: tuple[str, str]
) -> None:
    method, route = pair
    refused: dict[str, str] = {}
    for label, rest in (("one", "synthetic.md"), ("nested", "synthetic-dir/synthetic.md")):
        path = _concrete(route, rest)
        case = _case("synthetic_converter", "operator", method, path)
        counting, error = _send(tmp_path / label, case)
        if error is not None or len(counting.requests) != 1:
            refused[path] = str(error)
    assert refused == {}, f"{method} {route} refuses its concrete paths: {refused}"


def test_landed_block_regenerates_and_landed_cases_pass_policy(tmp_path: Path) -> None:
    policy = pilot_policy.load_policy()
    assert policy["landed"], "the landed block is empty"
    assert pilot_policy.landed_block() == policy["landed"], "the landed block does not regenerate"
    _check_landed_templates(tmp_path)


def test_landed_block_ignores_a_shared_family_template(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    templates = tmp_path / "templates"
    shutil.copytree(pilot_policy.TEMPLATE_DIR, templates)
    probe = _case("tasks_http_synthetic_browser_probe", "browser", "GET", "/api/tasks")
    (templates / f"{probe['name']}.json").write_text(
        json.dumps({"schema_version": 3, "family": "tasks_http", **probe})
    )
    monkeypatch.setattr(pilot_policy, "TEMPLATE_DIR", templates)
    block = pilot_policy.landed_block()
    assert block == pilot_policy.load_policy()["landed"], (
        "a shared-family template entered the landed block"
    )
    _check_landed_templates(tmp_path / "run-root")


def _check_landed_templates(tmp_path: Path) -> None:
    """Send every landed http template through the policy as its recipe builds it."""
    run_root, operator = _run_root(tmp_path)
    for path in pilot_policy.landed_templates():
        template = json.loads(path.read_text())
        if template.get("kind") != "http":
            continue
        request = template["request"]
        headers = {**_headers(template["credential"], operator), **request.get("headers", {})}
        built = httpx.Request(
            request["method"],
            f"{ORIGIN}{request['path']}",
            headers=headers,
            json=request.get("body"),
        )
        pilot_policy.check_send(built, case=template, run_root=run_root, origin=ORIGIN)


def test_ws_send_fixed_to_loopback_port_without_proxy() -> None:
    uri, options = pilot_send.ws_connect_arguments(47302)
    assert uri == "ws://127.0.0.1:47302/", "the WebSocket send is not fixed to the loopback port"
    assert "proxy" in options and options["proxy"] is None, "the WebSocket send may use a proxy"


@pytest.mark.parametrize(
    ("kind", "invocation"),
    [
        ("ws", {"frames": ['{"type": "ping"}']}),
        ("cli", {"argv": ["status"]}),
        ("mcp", {"server": "gobby", "tool": "list_tools", "arguments": {}, "transport": "stdio"}),
    ],
    ids=["ws", "cli", "stdio"],
)
def test_pilot_lint_refuses_ws_cli_and_stdio_kinds(kind: str, invocation: dict[str, Any]) -> None:
    case = {"name": "synthetic_transport", "kind": kind, "credential": "operator"}
    assert pilot_scan.lint_pilot_case({**case, "invocation": invocation}), f"{kind} passes the lint"


def test_pipeline_run_body_name_limited_to_inventory(tmp_path: Path) -> None:
    case = _case("synthetic_pipeline", "operator", "POST", "/api/pipelines/run")
    project = case_project_id("synthetic_pipeline")
    good = {"name": "synthetic-big-step", "project_id": project, "inputs": {}, "background": False}
    refused = {
        "another pipeline": {**good, "name": "synthetic-other"},
        "no name": {key: value for key, value in good.items() if key != "name"},
        "a foreign project": {**good, "project_id": str(uuid.uuid4())},
        "an extra key": {**good, "extra": 1},
    }
    for what, body in refused.items():
        _assert_refused(*_send(tmp_path / what.replace(" ", "-"), case, body=body), what)
    assert project, "the case has no fixed project id"
    counting, error = _send(tmp_path / "good", case, body=good)
    assert error is None and len(counting.requests) == 1, "the listed pipeline is refused"


CANONICAL = {
    "dot-segment": "/api/tasks/../admin/shutdown",
    "encoded-dots": "/api/tasks/%2e%2e/abc",
    "encoded-slash": "/api/tasks%2Fabc",
    "double-encoded": "/api/tasks/%252e%252e/abc",
    "empty-segment": "/api/tasks//abc",
}


@pytest.mark.parametrize("variant", [*CANONICAL, "host", "port"])
def test_canonicalization_mismatch_sends_nothing(tmp_path: Path, variant: str) -> None:
    case = _case("synthetic_task", "operator", "GET", "/api/tasks/abc")
    if variant == "host":
        target = httpx.URL(f"http://127.0.0.2:{PORT}/api/tasks/abc")
    elif variant == "port":
        target = httpx.URL(f"http://127.0.0.1:{PORT + 1}/api/tasks/abc")
    else:
        target = httpx.URL(ORIGIN).copy_with(raw_path=CANONICAL[variant].encode())
    _assert_refused(*_send(tmp_path, case, url=target), f"the {variant} request")


def _disagreements(operator: str) -> dict[str, tuple[dict[str, Any], Any]]:
    agent = _headers("session", operator)
    return {
        "second-authorization": (
            _case("synthetic_op", "operator", "GET", "/api/auth/status"),
            [("Authorization", f"Bearer {operator}"), ("Authorization", agent["Authorization"])],
        ),
        "other-bearer-kind": (_case("synthetic_op", "operator", "GET", "/api/auth/status"), agent),
        "cookie-on-none": (
            _case("synthetic_none", "none", "GET", "/api/auth/status"),
            _headers("cookie", operator),
        ),
        "break-glass-on-operator": (
            _case("synthetic_op", "operator", "GET", "/api/auth/status"),
            {**_headers("operator", operator), **_headers("break_glass", operator)},
        ),
        "operator-merged-on-activation": (
            _case("synthetic_restart", "session:live", "POST", "/api/admin/restart"),
            {**agent, "Authorization": f"Bearer {operator}"},
        ),
    }


@pytest.mark.parametrize(
    "variant",
    [
        "second-authorization",
        "other-bearer-kind",
        "cookie-on-none",
        "break-glass-on-operator",
        "operator-merged-on-activation",
    ],
)
def test_credential_and_header_disagreement_sends_nothing(tmp_path: Path, variant: str) -> None:
    _run, operator = _run_root(tmp_path / "keys")
    case, headers = _disagreements(operator)[variant]
    run_root, _ = _run_root(tmp_path)
    (run_root / ".gobby-home" / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    counting = _Counting()
    transport = PolicyTransport(counting, case=case, run_root=run_root, origin=ORIGIN)
    request = case["request"]
    with httpx.Client(transport=transport, trust_env=False) as client:
        with pytest.raises(SendRefusedError):
            client.request(request["method"], f"{ORIGIN}{request['path']}", headers=headers)
    assert len(counting.requests) == 0, f"the {variant} request reached the transport"


def test_refusal_only_grant_status_row_refuses_admitting_credential(tmp_path: Path) -> None:
    status_row = {
        "method": "GET",
        "route": "/api/embeddings/status",
        "status": "refusal_only",
        "reason": "synthetic row",
        "read": [],
    }
    pilot = pilot_policy.load_policy()
    kept = [row for row in pilot["grant_status"] if row["route"] != status_row["route"]]
    policy = {**pilot, "grant_status": [*kept, status_row]}
    admitting = _case("synthetic_status", "grant_for:holder", "GET", "/api/embeddings/status")
    counting, error = _send(tmp_path / "grant", admitting, policy=policy)
    _assert_refused(counting, error, "an admitting grant on a refusal-only row")
    for credential in ("none", "invalid:grant_foreign"):
        refusal = _case("synthetic_status", credential, "GET", "/api/embeddings/status")
        headers = {} if credential == "none" else {"X-Gobby-Runtime-Grant": "f" * 32}
        counting, error = _send(tmp_path / credential, refusal, headers=headers, policy=policy)
        assert error is None and len(counting.requests) == 1, f"the {credential} form is refused"


# Kinds the daemon refuses on a grant route when no grant header comes with them.
GRANTLESS_CALLERS = ("session:live", "session:ended", "agent_run:live", "agent_run:done")


def _refusal_only_rows(policy: Mapping[str, Any]) -> list[tuple[str, str]]:
    """The refusal-only POST rows and the grant status rows marked refusal_only."""
    rows = [
        (pair["method"], pair["route"]) for pair in policy["routes"]["matrix_post_refusal_only"]
    ]
    rows += [
        (row["method"], row["route"])
        for row in policy["grant_status"]
        if row["status"] == "refusal_only"
    ]
    return rows


def _post_body(method: str) -> dict[str, Any] | None:
    return {} if method == "POST" else None


def _sent_or_refused(tmp_path: Path, case: Mapping[str, Any], **parts: Any) -> str:
    counting, error = _send(tmp_path, case, **parts)
    if error is None and len(counting.requests) == 1:
        return "sent"
    return "refused" if isinstance(error, SendRefusedError) and not counting.requests else "other"


def test_refusal_only_rows_are_decided_by_the_grant_header_not_the_caller_kind(
    tmp_path: Path,
) -> None:
    policy = pilot_policy.load_policy()
    rows = _refusal_only_rows(policy)
    assert len(rows) == 11, f"{len(rows)} refusal-only rows, not 8 POST and 3 grant status rows"
    sends = itertools.count()
    admitting: list[str] = []
    for method, route in rows:
        body = _post_body(method)
        for credential in ("grant", "grant_for:holder"):
            case = _case("synthetic_refusal_row", credential, method, route)
            if _sent_or_refused(tmp_path / str(next(sends)), case, body=body) != "refused":
                admitting.append(f"{method} {route}: {credential}")
        if method == "GET":
            browser = _case("synthetic_refusal_row", "browser:holder", method, route)
            cookie = BROWSER_COOKIE_PREFIX + secrets.token_urlsafe(32)
            headers = {"Cookie": f"gobby_session={cookie}"}
            if _sent_or_refused(tmp_path / str(next(sends)), browser, headers=headers) != "refused":
                admitting.append(f"{method} {route}: browser:holder")
    assert not admitting, f"admitting forms the policy sends on refusal-only rows: {admitting}"
    refused: list[str] = []
    for method, route in rows:
        body = _post_body(method)
        for credential in GRANTLESS_CALLERS:
            case = _case("synthetic_refusal_row", credential, method, route)
            if _sent_or_refused(tmp_path / str(next(sends)), case, body=body) != "sent":
                refused.append(f"{method} {route}: {credential}")
    assert not refused, f"grantless session and run cases refused on refusal-only rows: {refused}"


def test_refusal_only_row_sends_a_declared_expired_agent_run(tmp_path: Path) -> None:
    policy = pilot_policy.load_policy()
    rows = _refusal_only_rows(policy)
    assert rows, "the policy lists no refusal-only row"
    # The expired-run recipe presents the run token with the run and session headers.
    headers = _headers("agent_run:caller", "")
    refused: list[str] = []
    for index, (method, route) in enumerate(rows):
        case = _case("synthetic_expired_run", "agent_run_expired:caller", method, route)
        outcome = _sent_or_refused(
            tmp_path / str(index), case, headers=headers, body=_post_body(method)
        )
        if outcome != "sent":
            refused.append(f"{method} {route}: {outcome}")
    assert not refused, f"an expired agent run is refused on refusal-only rows: {refused}"
    # The daemon refuses the presented expired token, so the kind is classed as refusing.
    assert "agent_run_expired" in pilot_policy.REFUSING_KINDS, (
        "the expired agent run is not a refusing kind"
    )


# The invalid runtime-grant forms: the operator bearer with a grant the daemon refuses.
GRANT_FORMS = (
    "grant_tampered",
    "grant_wrong_deployment",
    "grant_wrong_schema",
    "grant_wrong_api_contract",
    "grant_stale_epoch",
    "grant_expired",
    "grant_revoked",
    "grant_wrong_capability",
)
GRANT_CONFIG_ROUTE = "/api/runtime/config"


def _operator_send(tmp_path: Path, credential: str, *, grant: bool) -> str:
    """Send the config route with the run's operator bearer, and a grant header when asked."""
    run_root, operator = _run_root(tmp_path)
    case = _case("synthetic_grant_form", credential, "GET", GRANT_CONFIG_ROUTE)
    headers = {"Authorization": f"Bearer {operator}"}
    if grant:
        headers["X-Gobby-Runtime-Grant"] = secrets.token_urlsafe(48)
    counting = _Counting()
    transport = PolicyTransport(counting, case=case, run_root=run_root, origin=ORIGIN)
    with httpx.Client(transport=transport, trust_env=False) as client:
        try:
            client.get(f"{ORIGIN}{GRANT_CONFIG_ROUTE}", headers=headers)
        except SendRefusedError:
            return "refused" if not counting.requests else "other"
    return "sent" if len(counting.requests) == 1 else "other"


def test_an_invalid_grant_form_sends_the_operator_bearer_with_its_grant(tmp_path: Path) -> None:
    assert _operator_send(tmp_path / "grant", "grant", grant=True) == "sent", (
        "the grant credential is refused on the config route"
    )
    other = _operator_send(tmp_path / "garbage", "invalid:bearer_garbage", grant=True)
    assert other == "refused", "another invalid form presents the operator bearer and a grant"
    bare: list[str] = []
    sent: list[str] = []
    for form in GRANT_FORMS:
        credential = f"invalid:{form}"
        assert pilot_policy._declared_kind(credential) in pilot_policy.REFUSING_KINDS
        if _operator_send(tmp_path / f"{form}-bare", credential, grant=False) != "refused":
            bare.append(form)
        if _operator_send(tmp_path / form, credential, grant=True) != "sent":
            sent.append(form)
    assert not bare, f"grant forms sent with the operator bearer and no grant: {bare}"
    assert not sent, f"grant forms refused with the operator bearer and a grant: {sent}"


def test_files_proxy_hop_header_is_a_listed_template_override(tmp_path: Path) -> None:
    case = _case(
        "synthetic_files_hop",
        "operator",
        "GET",
        "/api/files/user-md",
        headers={FILES_PROXY_HOP_HEADER: "1"},
    )
    unlisted = _case(
        "synthetic_files_hop",
        "operator",
        "GET",
        "/api/files/user-md",
        headers={"X-Gobby-Files-Proxy-Hops": "1"},
    )
    outcome = _sent_or_refused(
        tmp_path / "unlisted", unlisted, extra_headers={"X-Gobby-Files-Proxy-Hops": "1"}
    )
    assert outcome == "refused", "a header one letter off the hop header is sent"
    outcome = _sent_or_refused(tmp_path / "hop", case, extra_headers={FILES_PROXY_HOP_HEADER: "1"})
    assert outcome == "sent", "a template carrying the files proxy hop header is refused"


@pytest.mark.parametrize("target", ["front_door", "backend"])
def test_forged_front_door_recipe_sends_the_header_it_builds(tmp_path: Path, target: str) -> None:
    case = _case("synthetic_forged_door", "invalid:front_door_forged", "GET", "/api/tasks")
    if target == "backend":
        case["target"] = "backend"
    stray = {"X-Gobby-Front-Doors": secrets.token_urlsafe(16)}
    assert _sent_or_refused(tmp_path / "stray", case, headers=stray) == "refused", (
        "a header one letter off the front door header is sent"
    )
    forged = {recorder_v3_credentials.FRONT_DOOR_HEADER: secrets.token_urlsafe(16)}
    assert _sent_or_refused(tmp_path / "forged", case, headers=forged) == "sent", (
        "the forged front door recipe's own header is refused"
    )


# An HTTP field value (RFC 9110): visible characters with inner spaces or tabs, and
# no leading or trailing whitespace, which HTTP clients refuse to write.
FIELD_VALUE = re.compile(r"(?:[!-~\x80-\xff](?:[\t !-~\x80-\xff]*[!-~\x80-\xff])?)?")


def test_empty_bearer_recipe_builds_a_header_the_http_client_can_send() -> None:
    assert FIELD_VALUE.fullmatch("Bearer ") is None, "a trailing space passes the field grammar"
    assert FIELD_VALUE.fullmatch("Bearer") is not None, "the bare scheme fails the field grammar"
    # The empty bearer carries no value, so its recipe reads nothing from the run context.
    valueless: Any = None
    built = recorder_v3_credentials.credential_headers("invalid:bearer_empty", context=valueless)
    assert set(built) == {"Authorization"}, f"the empty bearer recipe builds {sorted(built)}"
    assert FIELD_VALUE.fullmatch(built["Authorization"]) is not None, (
        "the empty bearer recipe's header is not a value an HTTP client sends"
    )


MCP_VARIANTS = (
    *(
        f"credential:{kind}"
        for kind in ("session", "agent_run", "cookie", "api_key", "grant", "none")
    ),
    *(f"template:{name}" for name in SELECTORS),
    *(f"merge:{name}" for name in SELECTORS),
    "exception",
)


@pytest.mark.parametrize("variant", MCP_VARIANTS)
def test_mcp_path_refuses_non_operator_credential_and_selector_headers(
    tmp_path: Path, variant: str
) -> None:
    body = _tool_call("gobby-tasks", "get_task", {"task_id": "#1"})
    _run, operator = _run_root(tmp_path / "keys")
    mode, _, detail = variant.partition(":")
    if mode == "exception":
        named = "gateway_mcp_agent_run_rejected"
        session = _case(named, "session:caller", "POST", "/mcp")
        _assert_refused(*_send(tmp_path / "session", session, body=body), "a session on /mcp")
        run = _case(named, "agent_run:caller", "POST", "/mcp")
        counting, error = _send(tmp_path / "run", run, body=body)
        assert error is None and len(counting.requests) == 1, "the named exception is refused"
        return
    if mode == "credential":
        label = "" if detail in ("grant", "none") else ":caller"
        case = _case("synthetic_mcp", f"{detail}{label}", "POST", "/mcp")
        _assert_refused(*_send(tmp_path, case, body=body), f"a {detail} credential on /mcp")
        return
    template = {detail: str(uuid.uuid4())} if mode == "template" else {}
    case = _case("synthetic_mcp", "operator", "POST", "/mcp", headers=template)
    headers = {**_headers("operator", operator), detail: str(uuid.uuid4())}
    _assert_refused(*_send(tmp_path, case, headers=headers, body=body), f"{detail} by {mode}")


# No pilot case issues a maintenance role: the handshake refuses a maintenance token's execution,
# which is bound already while the token is live.
ROLE_CLASSES = {"gobby_agent_": 5, "gobby_ix_": 8, "gobby_mnt_": 0}
HANDSHAKES = {
    "a1_runtime_handshake_operator_ok": "gobby_ix_",
    "a1_runtime_handshake_agent_run_ok": "gobby_agent_",
    "a1_runtime_handshake_tool_ok": "gobby_agent_",
}


def test_closed_blocks_are_complete_and_agree() -> None:
    policy = pilot_policy.load_policy()
    gateway = [row["case"] for row in policy["gateway_cases"]]
    assert len(gateway) == 72 and len(set(gateway)) == 72, "the gateway enumeration is not 72"
    assert all(name.startswith("gateway_") for name in gateway), "a gateway case lacks its prefix"
    pairs = policy["transport_pairs"]
    assert len(pairs) == 16, "the transport pair table differs from its pin"
    assert {name for pair in pairs for name in (pair["mcp"], pair["rest"])} <= set(gateway)
    failures = {pair["failure"]: {pair["mcp"], pair["rest"]} for pair in pairs if "failure" in pair}
    assert set(failures) == {"pre_dispatch", "after_pass"}, "a failure pair is not marked"
    assert failures["after_pass"] == set(policy["after_pass_observation"]["cases"])
    assert set(policy["mcp_credentials"]["exceptions"]) <= set(gateway)
    issuers = policy["role_issuers"]
    assert {kind: len(names) for kind, names in issuers.items()} == ROLE_CLASSES
    for name, kind in HANDSHAKES.items():
        assert name in issuers[kind], f"{name} is not a {kind} issuer"
    assert len(policy["backend_twins"]) == 8, "the backend twin shapes differ from their pin"
    cannot = policy["cannot_record"]
    assert len(cannot) == 37 and all(row["item"] and row["owner"] for row in cannot)
    seams = [row for row in cannot if "rest_cases" in row]
    assert len(seams) == 3 and {n for row in seams for n in row["rest_cases"]} <= set(gateway)
    grant_rows = next(row["rows"] for row in cannot if "rows" in row)
    refusal_only = [
        f"{row['method']} {row['route']}"
        for row in policy["grant_status"]
        if row["status"] == "refusal_only"
    ]
    assert grant_rows == refusal_only, "the grant status entry differs from the refusal-only rows"
    for row in policy["global_state"]:
        if row["handling"] == "isolated":
            assert row.get("daemon") == "own" or row.get("groups"), f"{row['state']}: no isolation"


def test_global_state_check_requires_isolation_and_tags() -> None:
    def case(name: str, **extra: Any) -> dict[str, Any]:
        return {"name": name, "tags": [], **extra}

    cases = [
        case("gateway_rest_store_failure_inline"),
        case("gateway_mcp_store_failure_inline", group="store_failure"),
        case("tasks_mcp_list_cross_project_tasks_ok"),
        case("tasks_ops_reindex_tasks_all_projects", daemon="own"),
        case("hooks_fence_operator_unpinned"),
        case("hooks_fence_operator_mismatch", tags=["scope:peer-resolvable"]),
        case("agents_http_cancel_foreign_machine"),
        case("agents_http_cancel_foreign_machine", daemon="own"),
        case("gateway_rest_native_ok"),
    ]
    problems = pilot_scan.check_global_state("synthetic", cases=cases)
    flagged = sorted(line.split(":", 1)[0] for line in problems)
    assert flagged == [
        "agents_http_cancel_foreign_machine",
        "gateway_rest_store_failure_inline",
        "hooks_fence_operator_unpinned",
        "tasks_mcp_list_cross_project_tasks_ok",
    ], problems


def _send_bearer(
    run_root: Path, case: Mapping[str, Any], bearer: str
) -> tuple[_Counting, BaseException | None]:
    """Send ``case`` with ``bearer`` as its only credential through a PolicyTransport."""
    counting = _Counting()
    transport = PolicyTransport(counting, case=case, run_root=run_root, origin=ORIGIN, families={})
    request = case["request"]
    with httpx.Client(transport=transport, trust_env=False) as client:
        try:
            client.request(
                request["method"],
                f"{ORIGIN}{request['path']}",
                headers={"Authorization": f"Bearer {bearer}"},
            )
        except SendRefusedError as error:
            return counting, error
    return counting, None


def test_bootstrap_machine_key_is_admitted_on_the_backend_leg_only(tmp_path: Path) -> None:
    run_root, operator = _run_root(tmp_path)
    minted = "gobby_" + secrets.token_hex(24)
    backend = _case("callers_backend_probe_tasks", "machine:bootstrap", "GET", "/api/tasks")
    backend["target"] = "backend"
    counting, error = _send_bearer(run_root, backend, operator)
    admitted = error is None and len(counting.requests) == 1
    assert admitted, f"the bootstrap bearer on a machine:bootstrap backend case is refused: {error}"
    front = _case("callers_probe_tasks", "machine:bootstrap", "GET", "/api/tasks")
    counting, error = _send_bearer(run_root, front, operator)
    _assert_refused(counting, error, "the bootstrap bearer on a front-door machine:bootstrap case")
    counting, error = _send_bearer(run_root, backend, minted)
    _assert_refused(counting, error, "another API key on a machine:bootstrap backend case")
    other = {**backend, "name": "callers_backend_probe_minted", "credential": "machine:minted"}
    counting, error = _send_bearer(run_root, other, operator)
    _assert_refused(counting, error, "the bootstrap bearer on a machine:minted backend case")


def test_harness_holds_no_literal_of_the_class_b_browser_cookie_prefix() -> None:
    # The product's prefix is the one source; any spelling of its words in a harness file counts.
    words = [word for word in re.split(r"[-_.]", BROWSER_COOKIE_PREFIX) if word]
    spelled = re.compile("[-_ ]".join(re.escape(word) for word in words), re.IGNORECASE)
    harness = sorted((*CONTRACTS.glob("*.py"), *CONTRACTS.glob("*.json")))
    holders = [p.name for p in harness if spelled.search(p.read_text(encoding="utf-8"))]
    assert not holders, f"harness files spelling the class B browser cookie prefix: {holders}"


# A family file's issued token: the bearer a provider presents on its webhook route. The send
# policy is handed no run key, so it admits a bearer by its declared shape (the declaration's key
# id, issuer and audience) on the declaration's route for the declaring family only; that the
# bearer is minted from the run's own key set is pinned with the recipe in
# test_pilot_issued_recipe.py. Every family, route, host, claim and key id is synthetic, the
# key-set host sits under the reserved ``.test`` suffix, and every request below is a built
# ``httpx.Request`` handed to check_send, so nothing opens a socket.
ISSUED_FAMILY = "synthetic_issuer_alpha"
ISSUED_OTHER = "synthetic_issuer_beta"
ISSUED_BLOCK = "issuer_alpha_inbound"
ISSUED_CREDENTIAL = f"issued:{ISSUED_BLOCK}"
ISSUED_ROUTE = {"method": "POST", "route": "/api/synthetic-issuer/hooks/{hook_name}"}
ISSUED_PLAIN = {"method": "POST", "route": "/api/synthetic-issuer/plain"}
ISSUED_BETA = {"method": "POST", "route": "/api/synthetic-issuer-beta/hooks/{hook_name}"}
ISSUED_PATH = "/api/synthetic-issuer/hooks/inbound"
ISSUED_KID = "synthetic-issuer-kid-1"
ISSUED_DECLARATION: dict[str, Any] = {
    "route": "POST /api/synthetic-issuer/hooks/{hook_name}",
    "header": "Authorization",
    "value": "Bearer {token}",
    "key_set": "https://keys.synthetic-issuer.test/v1/synthetic-keys",
    "kid": ISSUED_KID,
    "claims": {"iss": "https://issuer.synthetic.test", "aud": "synthetic-app-id"},
    "body_claims": {"serviceUrl": "/serviceUrl"},
    "lifetime_seconds": 300,
}
ISSUED_WIRE = json.dumps(
    {"type": "message", "serviceUrl": "https://service.synthetic.test/region/", "text": "hi"},
    separators=(",", ":"),
).encode()


def _issued_document(family: str, **extra: Any) -> dict[str, Any]:
    return {"family": family, "cannot_record": [], "admits": [], **extra}


def _issued_families(declaration: Mapping[str, Any] | None = None) -> dict[str, dict[str, Any]]:
    """Alpha declares the issued token on its hook route; beta has a hook route of its own."""
    chosen = dict(declaration if declaration is not None else ISSUED_DECLARATION)
    return {
        ISSUED_FAMILY: _issued_document(
            ISSUED_FAMILY,
            routes={"hooks": [ISSUED_ROUTE, ISSUED_PLAIN]},
            issued_tokens={ISSUED_BLOCK: chosen},
        ),
        ISSUED_OTHER: _issued_document(ISSUED_OTHER, routes={"hooks": [ISSUED_BETA]}),
    }


def _issued_token(
    key: pilot_key_set.RunKey, *, without: tuple[str, ...] = (), **claims: Any
) -> str:
    """A token over the declaration's claims with ``claims`` overriding and ``without`` dropped."""
    merged = {**ISSUED_DECLARATION["claims"], **claims}
    kept = {name: value for name, value in merged.items() if name not in without}
    declaration = {**ISSUED_DECLARATION, "claims": kept}
    return pilot_key_set.issue_token(declaration, key, body=ISSUED_WIRE, now=int(time.time()))


def _issued_case(family: str, credential: str, path: str) -> dict[str, Any]:
    return {
        "name": f"{family}_probe",
        "kind": "http",
        "family": family,
        "credential": credential,
        "request": {"method": "POST", "path": path, "query": {}, "headers": {}},
    }


def _issued_request(path: str, headers: Mapping[str, str]) -> httpx.Request:
    return httpx.Request(
        "POST",
        f"{ORIGIN}{path}",
        headers={"Content-Type": "application/json", **headers},
        content=ISSUED_WIRE,
    )


def _issued_refusal(
    run_root: Path,
    case: Mapping[str, Any],
    headers: Mapping[str, str],
    families: Mapping[str, Mapping[str, Any]] | None = None,
) -> str | None:
    """The policy's refusal of ``case`` sent with ``headers``, or None when it is admitted."""
    request = _issued_request(str(case["request"]["path"]), headers)
    try:
        pilot_policy.check_send(
            request,
            case=case,
            run_root=run_root,
            origin=ORIGIN,
            families=families if families is not None else _issued_families(),
        )
    except SendRefusedError as error:
        return str(error)
    return None


def _bearer_header(value: str) -> dict[str, str]:
    return {"Authorization": f"Bearer {value}"}


def test_a_declared_bearer_is_admitted_on_its_declared_route(tmp_path: Path) -> None:
    run_root, _operator = _run_root(tmp_path)
    bearer = _bearer_header(_issued_token(pilot_key_set.mint_run_key(ISSUED_KID)))
    plain = _issued_case(ISSUED_FAMILY, "none", ISSUED_PATH)
    declared = _issued_case(ISSUED_FAMILY, ISSUED_CREDENTIAL, ISSUED_PATH)
    # Guards that hold before and after the issued token lands: the bearer's own wire class
    # stays invalid, a case declaring none may not carry it, a bare none case still goes
    # through, and the bearer beside a second credential is refused as two credentials.
    wire_class = pilot_policy.effective_credential(
        _issued_request(ISSUED_PATH, bearer), run_root=run_root
    )
    assert wire_class == "invalid", f"the declared bearer's wire class changed to {wire_class}"
    on_none = _issued_refusal(run_root, plain, bearer)
    refused_on_none = on_none is not None and "present invalid, the case declares none" in on_none
    assert refused_on_none, f"the bearer on a case declaring none is not refused: {on_none}"
    bare = _issued_refusal(run_root, plain, {})
    assert bare is None, f"a bare none case on the route is refused: {bare}"
    beside = {**bearer, "X-Gobby-Break-Glass": secrets.token_urlsafe(32)}
    doubled = _issued_refusal(run_root, declared, beside)
    refused_as_two = doubled is not None and "the request carries two credentials" in doubled
    assert refused_as_two, f"the bearer beside break-glass is not refused as two: {doubled}"
    refusal = _issued_refusal(run_root, declared, bearer)
    assert refusal is None, f"the declared bearer on its declared route is refused: {refusal}"


def _key_id_token(_key: pilot_key_set.RunKey, _operator: str) -> str:
    return _issued_token(pilot_key_set.mint_run_key("synthetic-issuer-kid-2"))


# Each undeclared bearer: the case's family, its credential, its path, how the bearer is made
# from the run key and the operator key, the refusal it gets, and its wire class (None where the
# bearer is another kind's credential rather than an unknown bearer).
ISSUED_UNDECLARED: dict[str, tuple[str, str, str, Any, str, str | None]] = {
    "garbage": (
        ISSUED_FAMILY,
        ISSUED_CREDENTIAL,
        ISSUED_PATH,
        lambda _key, _operator: secrets.token_urlsafe(32),
        "is not the token",
        "invalid",
    ),
    "another key id": (
        ISSUED_FAMILY,
        ISSUED_CREDENTIAL,
        ISSUED_PATH,
        _key_id_token,
        "is not the token",
        "invalid",
    ),
    "a missing audience claim": (
        ISSUED_FAMILY,
        ISSUED_CREDENTIAL,
        ISSUED_PATH,
        lambda key, _operator: _issued_token(key, without=("aud",)),
        "is not the token",
        "invalid",
    ),
    "another audience": (
        ISSUED_FAMILY,
        ISSUED_CREDENTIAL,
        ISSUED_PATH,
        lambda key, _operator: _issued_token(key, aud="synthetic-other-app-id"),
        "is not the token",
        "invalid",
    ),
    "another issuer": (
        ISSUED_FAMILY,
        ISSUED_CREDENTIAL,
        ISSUED_PATH,
        lambda key, _operator: _issued_token(key, iss="https://other-issuer.synthetic.test"),
        "is not the token",
        "invalid",
    ),
    "the declared bearer on another route of its family": (
        ISSUED_FAMILY,
        ISSUED_CREDENTIAL,
        ISSUED_PLAIN["route"],
        lambda key, _operator: _issued_token(key),
        "is not declared on",
        "invalid",
    ),
    "the declared bearer on another family's route": (
        ISSUED_OTHER,
        ISSUED_CREDENTIAL,
        "/api/synthetic-issuer-beta/hooks/inbound",
        lambda key, _operator: _issued_token(key),
        "is not declared on",
        "invalid",
    ),
    "a block no family declares": (
        ISSUED_FAMILY,
        f"issued:{ISSUED_BLOCK}_missing",
        ISSUED_PATH,
        lambda key, _operator: _issued_token(key),
        "is not declared on",
        "invalid",
    ),
    "the operator key": (
        ISSUED_FAMILY,
        ISSUED_CREDENTIAL,
        ISSUED_PATH,
        lambda _key, operator: operator,
        "is not the token",
        None,
    ),
    "an agent token": (
        ISSUED_FAMILY,
        ISSUED_CREDENTIAL,
        ISSUED_PATH,
        lambda _key, _operator: "gobby-agent-v1." + secrets.token_urlsafe(48),
        "is not the token",
        None,
    ),
    "an API key": (
        ISSUED_FAMILY,
        ISSUED_CREDENTIAL,
        ISSUED_PATH,
        lambda _key, _operator: "gobby_" + secrets.token_hex(24),
        "is not the token",
        None,
    ),
}


@pytest.mark.parametrize("shape", sorted(ISSUED_UNDECLARED))
def test_an_undeclared_bearer_is_classed_invalid_and_refused(tmp_path: Path, shape: str) -> None:
    family, credential, path, make, expected, wire = ISSUED_UNDECLARED[shape]
    run_root, operator = _run_root(tmp_path)
    bearer = _bearer_header(make(pilot_key_set.mint_run_key(ISSUED_KID), operator))
    if wire is not None:
        # A guard that holds before and after the issued token lands: an unknown bearer's wire
        # class stays invalid whatever route or family it is sent for.
        found = pilot_policy.effective_credential(_issued_request(path, bearer), run_root=run_root)
        assert found == wire, f"{shape}: the bearer's wire class changed to {found}"
    refusal = _issued_refusal(run_root, _issued_case(family, credential, path), bearer)
    refused = refusal is not None and expected in refusal
    assert refused, f"{shape}: the bearer is not refused with {expected!r}: {refusal}"


def _issued_load(
    directory: Path, *documents: Mapping[str, Any]
) -> tuple[str | None, dict[str, dict[str, Any]]]:
    """The loader's refusal of ``documents`` and, when it loads them, the loaded families."""
    directory.mkdir(parents=True, exist_ok=True)
    for document in documents:
        (directory / f"{document['family']}.json").write_text(json.dumps(document))
    try:
        return None, pilot_policy.load_family_policies(directory)
    except FamilyPolicyError as error:
        return str(error), {}


def _issued_load_error(directory: Path, *documents: Mapping[str, Any]) -> str | None:
    return _issued_load(directory, *documents)[0]


def test_a_well_formed_issued_token_declaration_loads(tmp_path: Path) -> None:
    full_error, loaded = _issued_load(tmp_path / "full", *_issued_families().values())
    bare = {k: v for k, v in ISSUED_DECLARATION.items() if k != "body_claims"}
    bare_error = _issued_load_error(tmp_path / "bare", *_issued_families(bare).values())
    blocks = loaded.get(ISSUED_FAMILY, {}).get("issued_tokens")
    problems = [
        *([f"the full declaration is refused: {full_error}"] if full_error else []),
        *([] if blocks == {ISSUED_BLOCK: ISSUED_DECLARATION} else ["it is not loaded as written"]),
        *([f"a declaration without body claims is refused: {bare_error}"] if bare_error else []),
    ]
    assert not problems, f"a well-formed issued token declaration does not load: {problems}"


ISSUED_MALFORMED: dict[str, tuple[dict[str, Any], str]] = {
    "route outside the inventory": (
        {"route": "POST /api/synthetic-issuer/elsewhere"},
        "issues a token on a route outside the inventory",
    ),
    "another header": ({"header": "X-Synthetic-Token"}, "presents its token other than as"),
    "another scheme": ({"value": "Token {token}"}, "presents its token other than as"),
    "plain key set": (
        {"key_set": "http://keys.synthetic-issuer.test/v1/synthetic-keys"},
        "names a key set that is not an https URL with a host",
    ),
    "no key id": ({"kid": ""}, "names no key id"),
    "claims not a mapping": ({"claims": ["aud"]}, "claims must map claim names to values"),
    "claims set the expiry": (
        {"claims": {"aud": "synthetic-app-id", "exp": 1}},
        "leave iat, nbf and exp to the issuer",
    ),
    "body claim not a pointer": (
        {"body_claims": {"serviceUrl": "serviceUrl"}},
        "body_claims must map claim names to JSON pointers",
    ),
    "zero lifetime": ({"lifetime_seconds": 0}, "lifetime_seconds must be a positive whole number"),
    "text lifetime": (
        {"lifetime_seconds": "300"},
        "lifetime_seconds must be a positive whole number",
    ),
    "unknown field": ({"secret": "synthetic_secret"}, "may give only ['body_claims'] besides"),
    "missing field": ({"kid": None}, "must give"),
}


@pytest.mark.parametrize("shape", sorted(ISSUED_MALFORMED))
def test_a_malformed_issued_token_declaration_is_refused(tmp_path: Path, shape: str) -> None:
    change, expected = ISSUED_MALFORMED[shape]
    declaration = {**ISSUED_DECLARATION, **change}
    declaration = {k: v for k, v in declaration.items() if v is not None}
    error = _issued_load_error(tmp_path, *_issued_families(declaration).values())
    prefix = f"{ISSUED_FAMILY}.json: the issued token {ISSUED_BLOCK} "
    assert error is not None and error.startswith(prefix) and expected in error, (
        f"{shape}: the declaration is not refused with {expected!r}: {error}"
    )


def test_an_issued_tokens_list_is_refused(tmp_path: Path) -> None:
    routes = _issued_families()[ISSUED_FAMILY]["routes"]
    malformed = _issued_document(ISSUED_FAMILY, routes=routes, issued_tokens=["x"])
    error = _issued_load_error(tmp_path, malformed)
    expected = f"{ISSUED_FAMILY}.json: issued_tokens must map block names to declarations"
    assert error == expected, f"an issued_tokens list is not refused as such: {error}"


def test_a_second_issued_token_on_one_route_is_refused(tmp_path: Path) -> None:
    alpha = _issued_families()[ISSUED_FAMILY]
    again = dict(ISSUED_DECLARATION, kid="synthetic-issuer-kid-3")
    twice = dict(
        alpha, issued_tokens={ISSUED_BLOCK: ISSUED_DECLARATION, "issuer_alpha_again": again}
    )
    error = _issued_load_error(tmp_path, twice)
    refused = error is not None and "its route already carries an issued token" in error
    assert refused, f"a second issued token on one route is not refused: {error}"


def test_an_issued_token_block_name_declared_by_two_families_is_refused(tmp_path: Path) -> None:
    families = _issued_families()
    beta = dict(
        families[ISSUED_OTHER],
        issued_tokens={
            ISSUED_BLOCK: dict(ISSUED_DECLARATION, route="POST " + ISSUED_BETA["route"])
        },
    )
    error = _issued_load_error(tmp_path, families[ISSUED_FAMILY], beta)
    refused = error is not None and f"the issued token {ISSUED_BLOCK} is already declared" in error
    assert refused, f"an issued token block name declared by two families is not refused: {error}"


# A declaration may name a route another family file owns. The loader reads the family files in
# sorted name order, so each pair below is written twice: once with the owner sorting before the
# declarer and once after it. The family names are synthetic and differ only in their sort key.
ORDER_FIRST = "synthetic_order_alpha"
ORDER_LAST = "synthetic_order_beta"
ORDER_ROUTE = {"method": "POST", "route": "/api/synthetic-order/hooks/{hook_name}"}
ORDER_UNOWNED = "POST /api/synthetic-order/unowned"
ORDER_SIGNED: dict[str, Any] = {
    "route": "POST " + ORDER_ROUTE["route"],
    "secret": "synthetic_order_hmac_secret",
    "kind": "hmac_sha256",
    "header": "X-Synthetic-Order-Signature",
    "timestamp_header": "X-Synthetic-Order-Timestamp",
    "signs": "v0:{timestamp}:{body}",
    "value": "v0={signature}",
    "encoding": "hex",
}
ORDER_SECTIONS: dict[str, tuple[str, dict[str, Any]]] = {
    "issued_tokens": (
        ISSUED_BLOCK,
        dict(ISSUED_DECLARATION, route="POST " + ORDER_ROUTE["route"]),
    ),
    "signed_headers": ("order_hmac", ORDER_SIGNED),
}


def _order_documents(
    section: str, declarer: str, owner: str, route: str | None = None
) -> list[dict[str, Any]]:
    """The owner lists the hook route; the declarer declares ``section`` on ``route``."""
    block, declaration = ORDER_SECTIONS[section]
    chosen = dict(declaration, route=route) if route is not None else dict(declaration)
    return [
        _issued_document(owner, routes={"hooks": [ORDER_ROUTE]}),
        _issued_document(declarer, **{section: {block: chosen}}),
    ]


@pytest.mark.parametrize("section", sorted(ORDER_SECTIONS))
def test_a_declaration_on_another_familys_route_loads_whatever_order_they_sort_in(
    tmp_path: Path, section: str
) -> None:
    block, declaration = ORDER_SECTIONS[section]
    orders = {
        "owner sorts first": (ORDER_LAST, ORDER_FIRST),
        "owner sorts last": (ORDER_FIRST, ORDER_LAST),
    }
    problems: list[str] = []
    for order, (declarer, owner) in orders.items():
        directory = tmp_path / order.replace(" ", "_")
        error, loaded = _issued_load(directory, *_order_documents(section, declarer, owner))
        if error is not None:
            problems.append(f"{order}: refused with {error}")
        elif loaded.get(declarer, {}).get(section) != {block: declaration}:
            problems.append(f"{order}: the {section} declaration is not loaded as written")
    assert not problems, f"the {section} declaration's load depends on file order: {problems}"


@pytest.mark.parametrize("section", sorted(ORDER_SECTIONS))
def test_a_declaration_on_a_route_no_family_owns_is_refused_whatever_order(
    tmp_path: Path, section: str
) -> None:
    expected = {
        "issued_tokens": "issues a token on a route outside the inventory",
        "signed_headers": "signs a route outside the inventory",
    }[section]
    orders = {
        "declarer sorts first": (ORDER_FIRST, ORDER_LAST),
        "declarer sorts last": (ORDER_LAST, ORDER_FIRST),
    }
    unrefused: list[str] = []
    for order, (declarer, owner) in orders.items():
        documents = _order_documents(section, declarer, owner, route=ORDER_UNOWNED)
        error = _issued_load(tmp_path / order.replace(" ", "_"), *documents)[0]
        if error is None or not error.startswith(f"{declarer}.json: ") or expected not in error:
            unrefused.append(f"{order}: {error}")
    assert not unrefused, (
        f"an unowned {section} route is not refused with {expected!r}: {unrefused}"
    )
