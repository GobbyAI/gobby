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
  ``GZIP_PLAIN`` gzip-encoded, with ``content-encoding: gzip`` and the encoded length. The
  encoding uses stored blocks and mtime 0, so its bytes do not depend on the zlib build.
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

import asyncio
import base64
import gzip
import json
import os
import shutil
import socket
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from typing import Any, Literal, cast

import httpx
import uvicorn
from fastapi import FastAPI
from starlette.types import Message, Receive, Scope, Send

from gobby.config.app import DaemonConfig
from gobby.config.bootstrap import BootstrapConfig
from gobby.servers._app_ui import (
    _mount_production_ui,
    _mount_vite_dev_ui,
    _mount_vite_hmr_proxy,
    _mount_ws_endpoint,
)
from tests.contracts import platform_http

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
    case: HttpCase | WsCase
    if name in HTTP_CASES:
        case = HTTP_CASES[name]
    elif name in WS_CASES:
        case = WS_CASES[name]
    else:
        raise KeyError(f"{name} is not a web UI case")
    with tempfile.TemporaryDirectory(prefix="webui-") as temp:
        root = Path(temp)
        if case.mode in ("dev", "dev_down"):
            vite = _FakeVite()
            port = await vite.start() if case.mode == "dev" else _closed_port()
            app = _dev_app(port)
            try:
                document = await _record(name, case, app, vite.hits)
            finally:
                await app.state.vite_proxy_client.aclose()
                await vite.stop()
        else:
            app = _production_app(root, with_dist=case.mode == "production")
            document = await _record(name, case, app, None)
    loaded: dict[str, Any] = json.loads(json.dumps(document))
    return loaded


def serialize(document: dict[str, Any]) -> str:
    """The committed text of one recording."""
    return json.dumps(document, indent=2, ensure_ascii=False) + "\n"


async def write_recordings(directory: Path = INPROCESS_DIR) -> list[Path]:
    """Record every case into ``directory`` and return the files written."""
    directory.mkdir(parents=True, exist_ok=True)
    written: list[Path] = []
    for name in CASE_NAMES:
        path = directory / f"{name}.json"
        path.write_text(serialize(await record_case(name)))
        written.append(path)
    return written


# Every in-process exchange is bounded, so a stuck mount fails the recording instead of hanging.
_EXCHANGE_SECONDS = 10.0
_BASE_URL = "http://testserver"
_SENT_CONTENT_TYPE = "text/plain"
# The cases whose request also carries ``FORWARDED_CREDENTIALS``.
_CREDENTIAL_CASES = frozenset({"dev_forwarded_credentials"})
# Production mode never reads the UI port; this is the bootstrap default.
_UNUSED_PORT = 60889


async def _record(
    name: str, case: HttpCase | WsCase, app: FastAPI, hits: list[dict[str, Any]] | None
) -> dict[str, Any]:
    if isinstance(case, WsCase):
        request, response = await asyncio.wait_for(_send_ws(app, case), _EXCHANGE_SECONDS)
        return {
            "name": name,
            "kind": "ws",
            "family": FAMILY,
            "ledger_key": case.ledger_key,
            "request": request,
            "response": response,
            "upstream": list(hits or []),
        }
    sent = case.headers | (FORWARDED_CREDENTIALS if name in _CREDENTIAL_CASES else {})
    send = _send_raw if case.raw else _send_client
    status, headers, content = await asyncio.wait_for(send(app, case, sent), _EXCHANGE_SECONDS)
    document: dict[str, Any] = {
        "schema_version": 3,
        "name": name,
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": "none",
        "ledger_key": case.ledger_key,
        "request": _request_record(case),
        "response": {
            "status": status,
            "headers": {key: headers[key] for key in RESPONSE_HEADERS if key in headers},
            "body": _body(headers.get("content-type", ""), content),
        },
        "platform_http": True,
        "mask": [],
    }
    if hits is not None:
        document["upstream"] = list(hits)
    return document


def _request_record(case: HttpCase) -> dict[str, Any]:
    request: dict[str, Any] = {"method": case.method, "path": case.path}
    if case.raw:
        request["raw"] = True
    if case.headers:
        request["headers"] = dict(case.headers)
    if case.body is not None:
        request["content"] = {
            "content_type": _SENT_CONTENT_TYPE,
            "base64": base64.b64encode(case.body).decode("ascii"),
        }
    return request


def _body(content_type: str, content: bytes) -> Any:
    """The recorded body, in the platform form: JSON, text, else base64; an empty body is null."""
    plain = httpx.Response(200, headers={"content-type": content_type}, content=content)
    return platform_http.response_body(plain)


def _sent_headers(case: HttpCase, sent: dict[str, str]) -> dict[str, str]:
    if case.body is None:
        return dict(sent)
    return {**sent, "content-type": _SENT_CONTENT_TYPE}


async def _send_client(
    app: FastAPI, case: HttpCase, sent: dict[str, str]
) -> tuple[int, dict[str, str], bytes]:
    """Send through an HTTP client with no default headers, to an absolute URL."""
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app)) as client:
        client.headers = httpx.Headers()
        response = await client.request(
            case.method,
            f"{_BASE_URL}{case.path}",
            headers=_sent_headers(case, sent),
            content=case.body,
        )
    return response.status_code, dict(response.headers), response.content


async def _send_raw(
    app: FastAPI, case: HttpCase, sent: dict[str, str]
) -> tuple[int, dict[str, str], bytes]:
    """Send one ASGI scope whose path is the literal path, and read the undecoded answer."""
    path, _, query = case.path.partition("?")
    headers = {"host": "testserver", **_sent_headers(case, sent)}
    body = case.body or b""
    if body:
        headers["content-length"] = str(len(body))
    scope: dict[str, Any] = {
        "type": "http",
        "asgi": {"version": "3.0"},
        "http_version": "1.1",
        "method": case.method,
        "scheme": "http",
        "path": path,
        "raw_path": path.encode(),
        "query_string": query.encode(),
        "root_path": "",
        "headers": [(key.encode(), value.encode()) for key, value in headers.items()],
        "server": ("testserver", 80),
        "client": ("127.0.0.1", 1),
    }
    complete = asyncio.Event()
    delivered = False
    start: dict[str, Any] = {}
    chunks: list[bytes] = []

    async def receive() -> Message:
        nonlocal delivered
        if not delivered:
            delivered = True
            return {"type": "http.request", "body": body, "more_body": False}
        await complete.wait()
        return {"type": "http.disconnect"}

    async def send(message: Message) -> None:
        if message["type"] == "http.response.start":
            start.update(message)
        elif message["type"] == "http.response.body":
            chunks.append(bytes(message.get("body", b"")))
            if not message.get("more_body", False):
                complete.set()

    await app(scope, receive, send)
    answered = {
        bytes(key).decode("latin-1").lower(): bytes(value).decode("latin-1")
        for key, value in start.get("headers", [])
    }
    return int(start["status"]), answered, b"".join(chunks)


async def _send_ws(app: FastAPI, case: WsCase) -> tuple[dict[str, Any], dict[str, Any]]:
    """Open one WebSocket over ASGI, send the frames, and read until the echoes or a close.

    The client disconnects once every frame is echoed. Nothing after that is recorded, so the
    proxy's teardown order never reaches a recording.
    """
    path, _, query = case.path.partition("?")
    headers = [(b"host", b"testserver")]
    if case.subprotocols:
        headers.append((b"sec-websocket-protocol", ", ".join(case.subprotocols).encode()))
    scope: dict[str, Any] = {
        "type": "websocket",
        "asgi": {"version": "3.0"},
        "http_version": "1.1",
        "scheme": "ws",
        "path": path,
        "raw_path": path.encode(),
        "query_string": query.encode(),
        "root_path": "",
        "headers": headers,
        "subprotocols": list(case.subprotocols),
        "server": ("testserver", 80),
        "client": ("127.0.0.1", 1),
    }
    inbox: asyncio.Queue[Message] = asyncio.Queue()
    inbox.put_nowait({"type": "websocket.connect"})
    response: dict[str, Any] = {
        "accepted": False,
        "subprotocol": None,
        "frames": [],
        "close_code": None,
        "close_reason": None,
    }
    finished = asyncio.Event()

    async def send(message: Message) -> None:
        if finished.is_set():
            return
        if message["type"] == "websocket.accept":
            response["accepted"] = True
            response["subprotocol"] = message.get("subprotocol")
            for frame in case.frames:
                inbox.put_nowait({"type": "websocket.receive", "text": frame})
        elif message["type"] == "websocket.send":
            response["frames"].append(message.get("text"))
            if case.frames and len(response["frames"]) >= len(case.frames):
                finished.set()
        elif message["type"] == "websocket.close":
            response["close_code"] = message.get("code", 1000)
            response["close_reason"] = message.get("reason") or ""
            finished.set()

    async def receive() -> Message:
        return await inbox.get()

    task = asyncio.create_task(app(scope, receive, send))
    waiter = asyncio.create_task(finished.wait())
    await asyncio.wait({task, waiter}, return_when=asyncio.FIRST_COMPLETED)
    finished.set()
    inbox.put_nowait({"type": "websocket.disconnect", "code": 1000})
    await task
    waiter.cancel()
    request = {
        "path": case.path,
        "subprotocols": list(case.subprotocols),
        "frames": list(case.frames),
    }
    return request, response


class _Server:
    """The attributes the UI mounts read from the daemon's HTTP server."""

    def __init__(self, config: DaemonConfig, ui_port: int) -> None:
        self.services = SimpleNamespace(config=config, websocket_server=None)
        self.websocket_server = None
        self.startup_config = config
        self.bootstrap_config = BootstrapConfig(ui_port=ui_port)


def _probe_route(app: FastAPI) -> None:
    @app.get(PROBE_PATH)
    async def probe() -> dict[str, str]:
        return dict(PROBE_BODY)


def _production_app(root: Path, *, with_dist: bool) -> FastAPI:
    web = root / "web"
    web.mkdir()
    app = FastAPI()
    if not with_dist:
        (web / "package.json").write_text("{}\n")
        config = DaemonConfig(ui={"enabled": True, "mode": "production", "web_dir": str(web)})
        _mount_production_ui(app, cast(Any, _Server(config, _UNUSED_PORT)))
        return app
    _write_site(web)
    config = DaemonConfig(ui={"enabled": True, "mode": "production", "web_dir": str(web)})
    server = cast(Any, _Server(config, _UNUSED_PORT))
    _probe_route(app)
    _mount_ws_endpoint(app, server)
    _mount_production_ui(app, server)
    return app


def _write_site(web: Path) -> None:
    dist = web / "dist"
    shutil.copytree(FIXTURE_SITE, dist)
    for outside in sorted(FIXTURE_OUTSIDE.iterdir()):
        shutil.copyfile(outside, web / outside.name)
    (dist / "blob.bin").write_bytes(BLOB_BYTES)
    for path in sorted(web.rglob("*")):
        if path.is_file():
            os.utime(path, (FIXED_MTIME, FIXED_MTIME))
    for link, target in SYMLINKS.items():
        (dist / link).symlink_to(target)


def _dev_app(port: int) -> FastAPI:
    config = DaemonConfig(ui={"enabled": True, "mode": "dev", "port": port})
    server = cast(Any, _Server(config, port))
    app = FastAPI()
    _probe_route(app)
    _mount_ws_endpoint(app, server)
    _mount_vite_hmr_proxy(app, server)
    _mount_vite_dev_ui(app, server)
    return app


def _closed_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        port: int = probe.getsockname()[1]
    return port


class _FakeVite:
    """A Vite double on ``127.0.0.1:0`` that echoes what it receives and records each hit."""

    def __init__(self) -> None:
        self.hits: list[dict[str, Any]] = []
        self._server: uvicorn.Server | None = None
        self._task: asyncio.Task[None] | None = None

    async def start(self) -> int:
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind(("127.0.0.1", 0))
        port: int = listener.getsockname()[1]
        config = uvicorn.Config(
            self._app,
            http="h11",
            ws="websockets-sansio",
            interface="asgi3",
            lifespan="off",
            log_config=None,
            log_level="critical",
            access_log=False,
            timeout_graceful_shutdown=1,
        )
        self._server = uvicorn.Server(config)
        self._task = asyncio.create_task(self._server.serve(sockets=[listener]))
        async with asyncio.timeout(_EXCHANGE_SECONDS):
            while not self._server.started:
                if self._task.done():
                    await self._task
                    raise RuntimeError("the fake Vite stopped before it started")
                await asyncio.sleep(0.01)
        return port

    async def stop(self) -> None:
        if self._server is None or self._task is None:
            return
        self._server.should_exit = True
        await asyncio.wait_for(self._task, _EXCHANGE_SECONDS)

    async def _app(self, scope: Scope, receive: Receive, send: Send) -> None:
        target = bytes(scope.get("raw_path") or scope["path"].encode()).decode()
        if scope.get("query_string"):
            target += "?" + bytes(scope["query_string"]).decode()
        if scope["type"] == "websocket":
            await self._websocket(target, scope, receive, send)
        elif scope["type"] == "http":
            await self._http(target, scope, receive, send)

    async def _http(self, target: str, scope: Scope, receive: Receive, send: Send) -> None:
        body = b""
        while True:
            message = await receive()
            body += message.get("body", b"")
            if not message.get("more_body", False):
                break
        hit = {
            "method": scope["method"],
            "path": target,
            "body": body.decode(),
            "headers": sorted(bytes(key).decode().lower() for key, _ in scope["headers"]),
        }
        self.hits.append(hit)
        if target.split("?", 1)[0] == "/gzip":
            content_type, content = "text/plain", gzip.compress(GZIP_PLAIN, 0, mtime=0)
            extra = [(b"content-encoding", b"gzip")]
        else:
            content_type, content, extra = "text/javascript", json.dumps(hit).encode(), []
        headers = [
            (b"content-type", content_type.encode()),
            *extra,
            (b"content-length", str(len(content)).encode()),
            (FAKE_VITE_HEADER.encode(), b"1"),
            (b"connection", b"close"),
        ]
        await send({"type": "http.response.start", "status": 200, "headers": headers})
        await send(
            {"type": "http.response.body", "body": b"" if scope["method"] == "HEAD" else content}
        )

    async def _websocket(self, target: str, scope: Scope, receive: Receive, send: Send) -> None:
        requested = list(scope.get("subprotocols") or [])
        self.hits.append({"path": target, "subprotocols": requested})
        message = await receive()
        if message["type"] != "websocket.connect":
            return
        await send({"type": "websocket.accept", "subprotocol": requested[0] if requested else None})
        while True:
            message = await receive()
            if message["type"] != "websocket.receive":
                return
            if message.get("text") is not None:
                await send({"type": "websocket.send", "text": message["text"]})
            else:
                await send({"type": "websocket.send", "bytes": message.get("bytes", b"")})
