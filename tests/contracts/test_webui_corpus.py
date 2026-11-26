"""The in-process web UI recordings: committed, fresh and answering as pinned.

Every test first requires the committed recordings it reads, so none passes while they are
absent, and none reaches the recorder before that check. ``EXPECTED`` names each HTTP case's
status, content type and body as Python's production mount, static mount and dev proxy
answered them over the same fixture tree and fake Vite.
"""

from __future__ import annotations

import base64
import gzip
import json
from typing import Any

import pytest

from gobby.servers._app_ui import _DAEMON_OWNED_UI_PREFIXES
from tests.contracts import pilot_family, pilot_scan, rules_corpus
from tests.contracts import webui_inprocess as webui
from tests.contracts.corpus_v3 import V3_KEY_ORDER, V3_REQUIRED_KEYS

pytestmark = pytest.mark.unit

HTML = "text/html; charset=utf-8"
JS = "text/javascript; charset=utf-8"
TEXT = "text/plain; charset=utf-8"
OCTET = "application/octet-stream"
JSON_TYPE = "application/json"
UPSTREAM_JS = "text/javascript"
NOT_FOUND: dict[str, str] = {"detail": "Not Found"}
NOT_ALLOWED: dict[str, str] = {"detail": "Method Not Allowed"}
VITE_DOWN: dict[str, str] = {"detail": "Vite dev server unavailable"}
INDEX = ("file", "index.html")
EMPTY = ("empty", "")
ECHO = ("echo", "")
BLOB = ("blob", "")
PROBE = ("probe", "")
GZIP = ("gzip", "")
Body = tuple[str, str] | dict[str, str]


def _file(name: str) -> tuple[str, str]:
    return ("file", name)


def _base64_file(name: str) -> tuple[str, str]:
    return ("base64_file", name)


TRAVERSAL = tuple(
    name
    for name in webui.HTTP_CASES
    if name.startswith(("traversal_", "raw_")) or name.endswith("_out")
)
OWNED = tuple(f"owned_{prefix.strip('_')}" for prefix in webui.OWNED_PREFIXES)
DEV_OWNED = tuple(f"dev_{name}" for name in OWNED)
SPA_FALLBACK = (
    "root_index",
    "assets_bare",
    "spa_route",
    "favicon_fallback",
    "index_file",
    "memory_not_owned",
    "bridge_over_http",
)
EXPECTED: dict[str, tuple[int, str, Body]] = {
    **dict.fromkeys(SPA_FALLBACK, (200, HTML, INDEX)),
    "root_head": (405, JSON_TYPE, EMPTY),
    "root_post": (405, JSON_TYPE, NOT_ALLOWED),
    "asset_file": (200, JS, _file("assets/app.js")),
    "asset_head": (200, JS, EMPTY),
    "asset_missing": (404, JSON_TYPE, NOT_FOUND),
    "asset_post": (405, JSON_TYPE, NOT_ALLOWED),
    "assets_slash": (404, JSON_TYPE, NOT_FOUND),
    "plain_text": (200, TEXT, _file("plain.txt")),
    "binary_blob": (200, OCTET, BLOB),
    "no_extension": (200, OCTET, _base64_file("noext")),
    "source_map": (200, OCTET, _base64_file("page.map")),
    "api_bare": (404, JSON_TYPE, NOT_FOUND),
    "api_missing_post": (405, JSON_TYPE, NOT_ALLOWED),
    "registered_route_wins": (200, JSON_TYPE, PROBE),
    **dict.fromkeys((*OWNED, *TRAVERSAL), (404, JSON_TYPE, NOT_FOUND)),
    "symlink_inside": (200, TEXT, _file("plain.txt")),
    "production_no_dist": (404, JSON_TYPE, NOT_FOUND),
    "dev_root": (200, UPSTREAM_JS, ECHO),
    "dev_head": (200, UPSTREAM_JS, EMPTY),
    "dev_module_query": (200, UPSTREAM_JS, ECHO),
    "dev_post_body": (200, UPSTREAM_JS, ECHO),
    "dev_registered_route": (200, JSON_TYPE, PROBE),
    **dict.fromkeys(DEV_OWNED, (404, JSON_TYPE, NOT_FOUND)),
    "dev_encoded_dotdot": (200, UPSTREAM_JS, ECHO),
    "dev_raw_dotdot": (200, UPSTREAM_JS, ECHO),
    "dev_forwarded_credentials": (200, UPSTREAM_JS, ECHO),
    "dev_named_hop_header": (200, UPSTREAM_JS, ECHO),
    "dev_gzip_passthrough": (200, "text/plain", GZIP),
    "vite_down_root": (502, JSON_TYPE, VITE_DOWN),
    "vite_down_module": (502, JSON_TYPE, VITE_DOWN),
    "vite_down_post": (502, JSON_TYPE, VITE_DOWN),
}
# The path each echoing dev case's request reached the fake Vite with.
UPSTREAM_PATHS: dict[str, str] = {
    "dev_root": "/",
    "dev_head": "/",
    "dev_module_query": "/src/main.tsx?x=1",
    "dev_post_body": "/src/x",
    "dev_encoded_dotdot": "/secret.txt",
    "dev_raw_dotdot": "/b.js",
    "dev_forwarded_credentials": "/src/x.js",
    "dev_named_hop_header": "/src/hop.js",
    "dev_gzip_passthrough": "/gzip",
}
ALLOW: dict[str, str] = {
    "root_head": "GET",
    "root_post": "GET",
    "api_missing_post": "GET",
    "asset_post": "GET, HEAD",
}
SERVED_FILES = (*SPA_FALLBACK, "asset_file", "plain_text", "binary_blob", "symlink_inside")
WS_SERVER_UNAVAILABLE = (1013, "WebSocket server unavailable")


def _recorded() -> dict[str, dict[str, Any]]:
    recorded = webui.recorded_cases()
    assert recorded, "no in-process web UI case is recorded"
    return recorded


def _case(name: str) -> dict[str, Any]:
    case = _recorded().get(name)
    assert case is not None, f"the in-process web UI case {name} is not recorded"
    return case


def _response(name: str) -> dict[str, Any]:
    response = _case(name).get("response")
    assert isinstance(response, dict), f"{name} records no response object"
    return response


def _headers(name: str) -> dict[str, str]:
    headers = _response(name).get("headers") or {}
    assert isinstance(headers, dict), f"{name} records headers {headers!r}"
    return headers


def _echo(name: str) -> dict[str, Any]:
    body = _response(name).get("body")
    assert isinstance(body, str), f"{name} answers {body!r}, not the fake Vite's echo"
    echo: dict[str, Any] = json.loads(body)
    return echo


def _expected_body(spec: Body) -> Any:
    if isinstance(spec, dict):
        return spec
    kind, name = spec
    if kind == "file":
        return (webui.FIXTURE_SITE / name).read_text()
    if kind == "base64_file":
        return {"base64": base64.b64encode((webui.FIXTURE_SITE / name).read_bytes()).decode()}
    if kind == "blob":
        return {"base64": base64.b64encode(webui.BLOB_BYTES).decode()}
    if kind == "probe":
        return webui.PROBE_BODY
    if kind == "gzip":
        return webui.GZIP_PLAIN.decode()
    return None


def test_every_case_is_recorded_on_its_table_row() -> None:
    recorded = _recorded()
    assert sorted(recorded) == sorted(webui.CASE_NAMES), (
        f"the web UI recordings are {sorted(recorded)}"
    )
    wrong = [
        f"{name}: {case.get('ledger_key')}"
        for name, case in recorded.items()
        if case.get("ledger_key") != webui.LEDGER_KEYS.get(name)
    ]
    assert not wrong, f"web UI cases off their table row: {wrong}"
    sent = {
        name: (request.get("method"), request.get("path"), request.get("raw", False))
        for name, request in ((name, recorded[name].get("request") or {}) for name in recorded)
        if name in webui.HTTP_CASES
    }
    table = {name: (case.method, case.path, case.raw) for name, case in webui.HTTP_CASES.items()}
    assert sent == table, "a recorded request differs from its table row"


def test_http_recordings_are_v3_shaped_platform_cases() -> None:
    malformed: list[str] = []
    for name in webui.HTTP_CASES:
        case = _case(name)
        keys = [key for key in case if key != "upstream"]
        positions = [V3_KEY_ORDER.index(key) for key in keys if key in V3_KEY_ORDER]
        if len(positions) != len(keys) or positions != sorted(positions):
            malformed.append(f"{name}: keys {list(case)}")
        if "upstream" in case and list(case)[-1] != "upstream":
            malformed.append(f"{name}: upstream is not the last key")
        if not V3_REQUIRED_KEYS <= set(case):
            malformed.append(f"{name}: missing {sorted(V3_REQUIRED_KEYS - set(case))}")
        shape = (
            case.get("schema_version"),
            case.get("kind"),
            case.get("family"),
            case.get("platform_http"),
            case.get("mask"),
        )
        if shape != (3, "http", webui.FAMILY, True, []):
            malformed.append(f"{name}: {shape}")
        unkept = sorted(set(_headers(name)) - set(webui.RESPONSE_HEADERS))
        if unkept:
            malformed.append(f"{name}: keeps headers {unkept}")
    assert not malformed, f"web UI http recordings off the v3 shape: {malformed}"


@pytest.mark.parametrize("name", sorted(EXPECTED))
def test_http_case_answers_as_pinned(name: str) -> None:
    response = _response(name)
    status, content_type, body = EXPECTED[name]
    found = (response.get("status"), _headers(name).get("content-type"))
    assert found == (status, content_type), f"{name} answers {found}"
    if body == ECHO:
        assert _echo(name).get("path") == UPSTREAM_PATHS[name], f"{name} echoes {_echo(name)}"
        return
    assert response.get("body") == _expected_body(body), f"{name} answers {response.get('body')!r}"


def test_expected_table_covers_every_http_case() -> None:
    _recorded()
    assert sorted(EXPECTED) == sorted(webui.HTTP_CASES), "EXPECTED and HTTP_CASES differ"


def test_owned_prefix_cases_are_the_products_owned_prefixes() -> None:
    _recorded()
    assert sorted(webui.OWNED_PREFIXES) == sorted(_DAEMON_OWNED_UI_PREFIXES), (
        f"the owned prefixes are {sorted(_DAEMON_OWNED_UI_PREFIXES)}"
    )
    answers = {name: _response(name).get("status") for name in (*OWNED, *DEV_OWNED)}
    assert set(answers.values()) == {404}, f"owned prefixes answer {answers}"
    assert len(answers) == 20, f"the owned prefix cases are {sorted(answers)}"


def test_owned_and_registered_paths_reach_no_upstream_in_dev() -> None:
    hits = {name: _case(name).get("upstream") for name in (*DEV_OWNED, "dev_registered_route")}
    assert all(upstream == [] for upstream in hits.values()), f"owned paths reached Vite: {hits}"


def test_each_proxied_request_reaches_the_fake_vite_once() -> None:
    reached = {name: _case(name).get("upstream") or [] for name in UPSTREAM_PATHS}
    paths = {name: [hit.get("path") for hit in hits] for name, hits in reached.items()}
    assert paths == {name: [path] for name, path in UPSTREAM_PATHS.items()}, (
        f"the fake Vite received {paths}"
    )
    assert reached["dev_post_body"][0].get("body") == "abc", "the posted body was not forwarded"
    assert reached["dev_head"][0].get("method") == "HEAD", "HEAD was not proxied as HEAD"


def test_no_traversal_answer_carries_the_outside_file() -> None:
    leaked = [
        name
        for name, case in _recorded().items()
        if webui.OUTSIDE_SENTINEL in json.dumps(case.get("response"))
    ]
    assert not leaked, f"answers carrying the file outside dist: {leaked}"
    assert len(TRAVERSAL) == 17, f"the traversal cases are {TRAVERSAL}"


def test_spa_fallback_and_file_match_differ_by_body() -> None:
    index = {_response(name).get("body") for name in SPA_FALLBACK}
    assert index == {(webui.FIXTURE_SITE / "index.html").read_text()}, f"SPA bodies: {index}"
    plain = _response("plain_text").get("body")
    assert plain not in index, "a file match answered the SPA shell"


def test_served_files_carry_validators_and_no_cache_control() -> None:
    headers = {name: _headers(name) for name in SERVED_FILES}
    missing = [
        name
        for name, found in headers.items()
        if "etag" not in found or "last-modified" not in found or "cache-control" in found
    ]
    assert not missing, f"served files off the validator form: {missing}"
    tags = {headers[name]["etag"] for name in SPA_FALLBACK}
    assert len(tags) == 1, f"the SPA shell answers several etags: {tags}"


def test_method_refusals_name_the_allowed_methods() -> None:
    allowed = {name: _headers(name).get("allow") for name in ALLOW}
    assert allowed == ALLOW, f"the 405 answers allow {allowed}"


def test_dev_proxy_forwards_headers_both_ways() -> None:
    root = _headers("dev_root")
    assert root.get(webui.FAKE_VITE_HEADER) == "1", f"dev root headers are {root}"
    assert "connection" not in root, "the proxy forwarded the upstream connection header"
    sent = set(_echo("dev_forwarded_credentials").get("headers") or [])
    forwarded = {*webui.FORWARDED_CREDENTIALS, *webui.FORWARDED_PLAIN}
    assert forwarded <= sent, f"the fake Vite received only {sorted(sent)}"
    hop = set(_echo("dev_named_hop_header").get("headers") or [])
    assert "x-hop" in hop, f"the named hop-by-hop header was dropped: {sorted(hop)}"


def test_gzip_passthrough_keeps_the_compressed_length() -> None:
    headers = _headers("dev_gzip_passthrough")
    body = _response("dev_gzip_passthrough").get("body")
    assert headers.get("content-encoding") == "gzip", f"gzip headers are {headers}"
    assert body == webui.GZIP_PLAIN.decode(), f"the gzip case answers {body!r}"
    compressed = len(gzip.compress(webui.GZIP_PLAIN, 0, mtime=0))
    assert compressed != len(webui.GZIP_PLAIN), "the fixture's gzip bytes match the plain length"
    assert headers.get("content-length") == str(compressed), (
        f"the forwarded content-length is {headers.get('content-length')!r}, not the "
        f"{compressed} compressed bytes the fake Vite sent"
    )


@pytest.mark.parametrize(
    "name", ["ws_route_precedence", "ws_bare_route_precedence", "dev_ws_route_precedence"]
)
def test_ws_routes_win_over_the_ui(name: str) -> None:
    response = _response(name)
    found = (response.get("accepted"), response.get("close_code"), response.get("close_reason"))
    assert found == (True, *WS_SERVER_UNAVAILABLE), f"{name} answers {response}"
    assert not _case(name).get("upstream"), f"{name} reached the fake Vite"


@pytest.mark.parametrize(
    ("name", "upstream"),
    [("hmr_subprotocol", "/__vite_hmr?token=webui"), ("hmr_nested_path", "/__vite_hmr/client?x=1")],
)
def test_hmr_proxy_negotiates_and_echoes(name: str, upstream: str) -> None:
    response = _response(name)
    found = (response.get("accepted"), response.get("subprotocol"), response.get("frames"))
    assert found == (True, "vite-hmr", ["ping"]), f"{name} answers {response}"
    hits = _case(name).get("upstream")
    assert hits == [{"path": upstream, "subprotocols": ["vite-hmr"]}], f"Vite saw {hits}"


def test_hmr_proxy_closes_when_vite_is_down() -> None:
    response = _response("hmr_vite_down")
    found = (response.get("accepted"), response.get("close_code"))
    assert found == (False, 1011), f"the HMR proxy answers {response}"


def test_ws_recordings_are_webui_shaped() -> None:
    malformed = [
        name
        for name in webui.WS_CASES
        if list(_case(name))
        != ["name", "kind", "family", "ledger_key", "request", "response", "upstream"]
        or _case(name).get("kind") != "ws"
        or _case(name).get("family") != webui.FAMILY
    ]
    assert not malformed, f"web UI ws recordings off their shape: {malformed}"


@pytest.mark.parametrize("name", webui.CASE_NAMES)
async def test_case_rerecords_identically(name: str) -> None:
    committed = _case(name)
    fresh = await webui.record_case(name)
    assert fresh == committed, f"a fresh in-process recording of {name} differs"


def test_recordings_hold_no_refused_shape_or_bundled_name() -> None:
    _recorded()
    files = sorted(webui.INPROCESS_DIR.glob("*.json"))
    hits = pilot_scan.scan_dirs(files)
    assert not hits, f"web UI recordings hold refused shapes: {hits}"
    texts = [(path.name, path.read_text()) for path in files]
    findings = rules_corpus.find_bundled_name_mentions_in_texts(
        texts, sorted(pilot_family.bundled_definition_names())
    )
    assert not findings, f"web UI recordings name bundled definitions: {findings}"
    assert all(json.loads(path.read_text()).get("name") == path.stem for path in files)
