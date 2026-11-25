"""In-process recordings of the web UI's static serving and its Vite dev proxy.

A recording daemon runs with the UI off, so no daemon corpus can reach the production SPA
mount, the ``/assets`` static mount or the dev proxy to Vite. They are recorded here instead,
over the product's own mount functions on a bare FastAPI app:

- ``production``: the WebSocket endpoint and the production UI mount, over a temporary copy of
  ``FIXTURE_SITE`` as ``web/dist``, with ``FIXTURE_OUTSIDE``'s files next to ``dist`` in
  ``web/``. The copy also gets ``blob.bin`` (``BLOB_BYTES``) and the symlinks of ``SYMLINKS``,
  so no binary file and no escaping link is committed. Every copied file's mtime is set to
  ``FIXED_MTIME``, so ``etag`` and ``last-modified`` are the same on every recording.
- ``production_no_dist``: the production UI mount over a web dir holding only
  ``package.json``.
- ``dev``: the WebSocket endpoint, the HMR proxy and the dev UI proxy, with the bootstrap UI
  port pointing at a fake Vite on ``127.0.0.1:0``. The fake answers every HTTP request with
  ``FAKE_VITE_HEADER: 1`` and ``connection: close`` and a ``text/javascript`` JSON echo
  ``{"method", "path", "body", "headers"}``, where ``path`` keeps the query and ``headers``
  lists the received header names, sorted and lower-cased. ``GET /gzip`` answers
  ``GZIP_PLAIN`` gzip-compressed, with ``content-encoding: gzip`` and the compressed length.
  Its WebSocket side accepts ``/__vite_hmr`` paths, picks the first requested subprotocol and
  echoes each frame.
- ``dev_down``: the same mounts with the UI port pointing at a closed port.

Both production and dev apps also register ``PROBE_PATH``, a synthetic daemon route that
answers ``PROBE_BODY``, before the UI mounts.

Each recording is one JSON document in ``INPROCESS_DIR``, named after its case. An HTTP
document is a schema 3 ``kind: http`` case of family ``FAMILY``, keys in the v3 key order, with
``platform_http: true`` for its body forms, plus a last ``upstream`` key on the dev modes:
the requests the fake Vite received during the case, each an echo object as above. The
response keeps only ``RESPONSE_HEADERS``, in that order. A request marked ``raw: true`` is sent
as a raw ASGI scope whose path is the literal ``path``, so no client collapses its dot segments
first; the gzip case is also read raw, because an HTTP client would refuse its body. A
WebSocket document is ``{name, kind: "ws", family, ledger_key, request, response, upstream}``:
the request's ``path``, ``subprotocols`` and ``frames``, and the response's ``accepted``,
``subprotocol``, ``frames``, ``close_code`` and ``close_reason``.

The credential headers of ``FORWARDED_CREDENTIALS`` are sent by the recorder and never written
into a recording, which lists their names only.
"""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Literal

INPROCESS_DIR = Path(__file__).parent / "webui"
FIXTURES = Path(__file__).resolve().parents[1] / "fixtures" / "webui"
FIXTURE_SITE = FIXTURES / "site"
FIXTURE_OUTSIDE = FIXTURES / "outside"
FAMILY = "webui"
FIXED_MTIME = 1_767_225_600
BLOB_BYTES = bytes([0, 1, 2, 3, 0xFE, 0xFF, 0x80, 0x7F]) + b"webui fixture blob\n"
SYMLINKS: dict[str, str] = {
    "leak.txt": "../secret.txt",
    "inside-link.txt": "plain.txt",
    "assets/leak.txt": "../../secret.txt",
    "assets/dirlink": "../..",
}
# The text of ``FIXTURE_OUTSIDE/secret.txt``, which no answer may carry.
OUTSIDE_SENTINEL = "webui outside sentinel"
GZIP_PLAIN = b"webui gzip passthrough " * 4
FAKE_VITE_HEADER = "x-fake-vite"
PROBE_PATH = "/api/probe"
PROBE_BODY: dict[str, str] = {"route": "probe"}
RESPONSE_HEADERS = (
    "content-type",
    "content-length",
    "content-encoding",
    "allow",
    "accept-ranges",
    "etag",
    "last-modified",
    "cache-control",
    "connection",
    FAKE_VITE_HEADER,
)
FORWARDED_CREDENTIALS: dict[str, str] = {
    "cookie": "webui-fixture-cookie=1",
    "authorization": "Fixture webui",
}
FORWARDED_PLAIN: dict[str, str] = {
    "x-gobby-session-id": "webui-fixture-session",
    "accept-encoding": "gzip, br",
}
OWNED_PREFIXES = (
    "__gobby__",
    "admin",
    "api",
    "health",
    "mcp",
    "memories",
    "sessions",
    "skills",
    "tasks",
    "ws",
)

Mode = Literal["production", "production_no_dist", "dev", "dev_down"]
CATCH_ALL = "/{path:path}"
ASSETS = "/assets/{path:path}"


@dataclass(frozen=True)
class HttpCase:
    """One HTTP request of the web UI corpus and the route that answers it.

    A ``production_no_dist`` request is answered by no route, because the missing ``dist``
    leaves the UI unmounted. Its ``route`` names the absent catch-all instead.
    """

    mode: Mode
    method: str
    path: str
    route: str = CATCH_ALL
    raw: bool = False
    body: bytes | None = None
    headers: dict[str, str] = field(default_factory=dict)

    @property
    def ledger_key(self) -> str:
        return f"HTTP {self.method} {self.route}"


@dataclass(frozen=True)
class WsCase:
    """One WebSocket connection of the web UI corpus."""

    mode: Mode
    path: str
    route: str
    subprotocols: tuple[str, ...] = ()
    frames: tuple[str, ...] = ()

    @property
    def ledger_key(self) -> str:
        return f"WS transport {self.route}"


def _owned_name(prefix: str) -> str:
    return prefix.strip("_")


def _production(method: str, path: str, route: str = CATCH_ALL, raw: bool = False) -> HttpCase:
    return HttpCase("production", method, path, route, raw)


def _dev(method: str, path: str, route: str = CATCH_ALL, **extra: Any) -> HttpCase:
    return HttpCase("dev", method, path, route, **extra)


HTTP_CASES: dict[str, HttpCase] = {
    "root_index": _production("GET", "/"),
    "root_head": _production("HEAD", "/"),
    "root_post": _production("POST", "/"),
    "asset_file": _production("GET", "/assets/app.js", ASSETS),
    "asset_head": _production("HEAD", "/assets/app.js", ASSETS),
    "asset_missing": _production("GET", "/assets/missing.js", ASSETS),
    "asset_post": _production("POST", "/assets/app.js", ASSETS),
    "assets_bare": _production("GET", "/assets"),
    "assets_slash": _production("GET", "/assets/", ASSETS),
    "plain_text": _production("GET", "/plain.txt"),
    "binary_blob": _production("GET", "/blob.bin"),
    "no_extension": _production("GET", "/noext"),
    "source_map": _production("GET", "/page.map"),
    "spa_route": _production("GET", "/some/spa/route"),
    "favicon_fallback": _production("GET", "/favicon.ico"),
    "index_file": _production("GET", "/index.html"),
    "memory_not_owned": _production("GET", "/memory/x"),
    "bridge_over_http": _production("GET", "/_gobby/ws/bridge"),
    "api_bare": _production("GET", "/api"),
    "api_missing_post": _production("POST", "/api/missing"),
    "registered_route_wins": _production("GET", PROBE_PATH, PROBE_PATH),
    **{
        f"owned_{_owned_name(prefix)}": _production("GET", f"/{prefix}/missing")
        for prefix in OWNED_PREFIXES
    },
    "traversal_encoded_dotdot": _production("GET", "/%2e%2e/secret.txt"),
    "traversal_encoded_slash": _production("GET", "/%2e%2e%2fsecret.txt"),
    "traversal_mixed": _production("GET", "/..%2fsecret.txt"),
    "traversal_encoded_twice": _production("GET", "/%2e%2e%2f%2e%2e%2fweb%2fsecret.txt"),
    "traversal_encoded_absolute": _production("GET", "/%2fetc%2fpasswd"),
    "traversal_double_slash": _production("GET", "//etc/passwd"),
    "traversal_double_slash_api": _production("GET", "//api/missing"),
    "traversal_nul": _production("GET", "/%00"),
    "symlink_file_out": _production("GET", "/leak.txt"),
    "symlink_inside": _production("GET", "/inside-link.txt"),
    "symlink_asset_out": _production("GET", "/assets/leak.txt", ASSETS),
    "symlink_dir_out": _production("GET", "/assets/dirlink/secret.txt", ASSETS),
    "traversal_asset_encoded": _production("GET", "/assets/%2e%2e/app.js", ASSETS),
    "traversal_asset_encoded_twice": _production("GET", "/assets/%2e%2e/%2e%2e/secret.txt", ASSETS),
    "raw_dotdot": _production("GET", "/../secret.txt", raw=True),
    "raw_asset_dotdot": _production("GET", "/assets/../app.js", ASSETS, raw=True),
    "raw_asset_dotdot_twice": _production("GET", "/assets/../../secret.txt", ASSETS, raw=True),
    "raw_dotdot_twice": _production("GET", "/../../web/secret.txt", raw=True),
    "production_no_dist": HttpCase("production_no_dist", "GET", "/"),
    "dev_root": _dev("GET", "/", "/"),
    "dev_head": _dev("HEAD", "/", "/"),
    "dev_module_query": _dev("GET", "/src/main.tsx?x=1"),
    "dev_post_body": _dev("POST", "/src/x", body=b"abc"),
    "dev_registered_route": _dev("GET", PROBE_PATH, PROBE_PATH),
    **{
        f"dev_owned_{_owned_name(prefix)}": _dev("GET", f"/{prefix}/missing")
        for prefix in OWNED_PREFIXES
    },
    "dev_encoded_dotdot": _dev("GET", "/%2e%2e/secret.txt"),
    "dev_raw_dotdot": _dev("GET", "/a/../b.js", raw=True),
    "dev_forwarded_credentials": _dev("GET", "/src/x.js", headers=dict(FORWARDED_PLAIN)),
    "dev_named_hop_header": _dev(
        "GET", "/src/hop.js", headers={"connection": "keep-alive, x-hop", "x-hop": "1"}
    ),
    "dev_gzip_passthrough": _dev("GET", "/gzip", raw=True),
    "vite_down_root": HttpCase("dev_down", "GET", "/", "/"),
    "vite_down_module": HttpCase("dev_down", "GET", "/src/main.tsx?x=1"),
    "vite_down_post": HttpCase("dev_down", "POST", "/src/x", body=b"abc"),
}
WS_CASES: dict[str, WsCase] = {
    "ws_route_precedence": WsCase("production", "/ws/x", "/ws/{path:path}"),
    "ws_bare_route_precedence": WsCase("production", "/ws", "/ws"),
    "dev_ws_route_precedence": WsCase("dev", "/ws/x", "/ws/{path:path}"),
    "hmr_subprotocol": WsCase(
        "dev", "/__vite_hmr?token=webui", "/__vite_hmr", ("vite-hmr",), ("ping",)
    ),
    "hmr_nested_path": WsCase(
        "dev", "/__vite_hmr/client?x=1", "/__vite_hmr/{path:path}", ("vite-hmr",), ("ping",)
    ),
    "hmr_vite_down": WsCase("dev_down", "/__vite_hmr", "/__vite_hmr", ("vite-hmr",)),
}
LEDGER_KEYS: dict[str, str] = {
    **{name: case.ledger_key for name, case in HTTP_CASES.items()},
    **{name: case.ledger_key for name, case in WS_CASES.items()},
}
CASE_NAMES = tuple(LEDGER_KEYS)


def recorded_cases() -> dict[str, dict[str, Any]]:
    """The committed in-process recordings, by case name."""
    if not INPROCESS_DIR.is_dir():
        return {}
    cases: dict[str, dict[str, Any]] = {}
    for path in sorted(INPROCESS_DIR.glob("*.json")):
        document: dict[str, Any] = json.loads(path.read_text())
        cases[str(document.get("name", path.stem))] = document
    return cases


async def record_case(name: str) -> dict[str, Any]:
    """Record one named case over a fresh app, fixture copy and fake Vite."""
    raise NotImplementedError(f"the in-process recording of {name} is not written yet")


async def write_recordings(directory: Path = INPROCESS_DIR) -> list[Path]:
    """Record every case into ``directory`` and return the files written."""
    raise NotImplementedError("the in-process web UI recorder is not written yet")
