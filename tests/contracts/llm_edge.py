"""A loopback OpenAI-compatible fake for the memory and code-index recordings.

The edge serves ``POST /v1/embeddings`` and ``POST /v1/chat/completions`` on 127.0.0.1 over plain
HTTP, which is how the daemon reaches a local ``api_base``. Embeddings are deterministic: each
input text gets ``embedding_for_text(text, dim)``, a unit vector derived from the text's sha256,
answered in input order with ``index`` 0..n-1. Completions are scripted per case: a route names a
``marker`` that the request's system message must contain and an ordered list of ``pages``; each
matching request consumes the next page and answers it as the JSON text of
``choices[0].message.content``; the rest of that reply message, its role included, is the wire
data in ``llm_edge_reply.json`` beside this module. The first route whose marker matches serves
the request. A request no route matches and a route whose pages are used up are refused with
HTTP 404, and a body that is not a JSON request with HTTP 400, so an unscripted model call fails
visibly instead of being answered with invented output.

Every request is logged in arrival order as one hit: method, path, the matched ``route`` (None
when unmatched), the consumed ``page`` index (None for embeddings and refused requests), the HTTP
``status`` answered, the sha256 of the raw body and, for completions, the request's
``response_format``. Raw bodies and headers are never logged. ``clear`` ends one generation of the
log, so the recorder keeps one per case, as it does for the provider edge
(``recorder_v3_support.ProviderEdgeLog``); it leaves the page cursors alone. ``script`` replaces
the routes and restarts every cursor, for the next case's script.
"""

from __future__ import annotations

import hashlib
import json
import math
import threading
from collections.abc import Mapping, Sequence
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import TracebackType
from typing import Any

EMBEDDINGS_PATH = "/v1/embeddings"
COMPLETIONS_PATH = "/v1/chat/completions"
SCRIPTS_DIR = Path(__file__).resolve().parent / "llm_edge"
REPLY_MESSAGE_PATH = Path(__file__).resolve().parent / "llm_edge_reply.json"
LOOPBACK_HOST = "127.0.0.1"
EMBEDDINGS_ROUTE = "embeddings"
_ROUTE_KEYS = frozenset({"route", "marker", "pages"})
_WORD_BYTES = 4
_WORD_SCALE = float(2**32 - 1)

Answer = tuple[int, dict[str, Any]]


class LlmEdgeError(RuntimeError):
    """The edge was used before it started, or a completion script or reply message is malformed."""


def embedding_for_text(text: str, dim: int) -> list[float]:
    """The pinned embedding of ``text``: a sha256-derived unit vector of ``dim`` components.

    The value depends only on the text's UTF-8 bytes and ``dim``, so it is the same on every run
    and platform, and distinct texts get distinct vectors. Component ``i`` comes from 4 bytes of
    the digest chain sha256(text || block counter), mapped onto [-1, 1]; the vector is then
    divided by its exactly rounded norm.
    """
    if dim < 1:
        raise LlmEdgeError("an embedding needs at least one component")
    data = text.encode("utf-8")
    stream = bytearray()
    block = 0
    while len(stream) < dim * _WORD_BYTES:
        stream.extend(hashlib.sha256(data + block.to_bytes(4, "big")).digest())
        block += 1
    words = (
        int.from_bytes(stream[index * _WORD_BYTES : (index + 1) * _WORD_BYTES], "big")
        for index in range(dim)
    )
    raw = [word / _WORD_SCALE * 2.0 - 1.0 for word in words]
    norm = math.sqrt(math.fsum(value * value for value in raw))
    if norm == 0.0:
        raise LlmEdgeError("the digest produced a zero vector")
    return [value / norm for value in raw]


def _checked_routes(document: Any, label: str) -> list[dict[str, Any]]:
    if not isinstance(document, Mapping) or set(document) != {"completions"}:
        raise LlmEdgeError(f"{label}: a script is an object with one key, completions")
    routes = document["completions"]
    if not isinstance(routes, list):
        raise LlmEdgeError(f"{label}: completions must be a list of routes")
    names: set[str] = set()
    for route in routes:
        if not isinstance(route, Mapping) or set(route) != _ROUTE_KEYS:
            raise LlmEdgeError(f"{label}: a route has exactly the keys route, marker and pages")
        name, marker, pages = route["route"], route["marker"], route["pages"]
        if not isinstance(name, str) or not name or name == EMBEDDINGS_ROUTE or name in names:
            raise LlmEdgeError(f"{label}: route name {name!r} is empty, reserved or repeated")
        if not isinstance(marker, str) or not marker:
            raise LlmEdgeError(f"{label}: route {name!r} needs a non-empty marker")
        if not isinstance(pages, list) or not all(isinstance(page, Mapping) for page in pages):
            raise LlmEdgeError(f"{label}: route {name!r} pages must be a list of JSON objects")
        names.add(name)
    return [dict(route) for route in routes]


def load_completions(path: Path) -> list[dict[str, Any]]:
    """Read one case's completion routes from a script file (``{"completions": [...]}``)."""
    try:
        document = json.loads(path.read_text())
    except json.JSONDecodeError as error:
        raise LlmEdgeError(f"{path.name}: the script is not JSON") from error
    return _checked_routes(document, path.name)


def _load_reply_message(path: Path) -> dict[str, Any]:
    """Read the wire data every completion reply message carries; it must be a JSON object."""
    try:
        document = json.loads(path.read_text())
    except json.JSONDecodeError as error:
        raise LlmEdgeError(f"{path.name}: the reply message is not JSON") from error
    if not isinstance(document, dict):
        raise LlmEdgeError(f"{path.name}: the reply message is not a JSON object")
    return document


def _system_text(messages: Any) -> str:
    """The text of every system message, parts joined; other roles are ignored."""
    if not isinstance(messages, list):
        return ""
    texts: list[str] = []
    for message in messages:
        if not isinstance(message, Mapping) or message.get("role") != "system":
            continue
        content = message.get("content")
        if isinstance(content, str):
            texts.append(content)
        elif isinstance(content, list):
            texts.extend(
                str(part.get("text", ""))
                for part in content
                if isinstance(part, Mapping) and part.get("type") == "text"
            )
    return "\n".join(texts)


def _refusal(status: int, message: str) -> Answer:
    return status, {"error": {"message": message}}


class _Handler(BaseHTTPRequestHandler):
    server: _EdgeServer

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length)
        status, answer = self.server.edge.answer(self.command, self.path, body)
        payload = json.dumps(answer).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format: str, *args: Any) -> None:
        return


class _EdgeServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, edge: LlmEdge) -> None:
        super().__init__((LOOPBACK_HOST, 0), _Handler)
        self.edge = edge


class LlmEdge:
    """One loopback OpenAI-compatible edge with a configured embedding dimension and routes."""

    def __init__(self, *, dim: int, completions: Sequence[Mapping[str, Any]] = ()) -> None:
        self._dim = dim
        self._reply_message = _load_reply_message(REPLY_MESSAGE_PATH)
        self._lock = threading.Lock()
        self._completions = _checked_routes({"completions": list(completions)}, "edge routes")
        self._cursors = [0] * len(self._completions)
        self._hits: list[dict[str, Any]] = []
        self._server: _EdgeServer | None = None
        self._thread: threading.Thread | None = None

    def start(self) -> None:
        if self._server is not None:
            raise LlmEdgeError("the edge has already started")
        server = _EdgeServer(self)
        self._server = server
        self._thread = threading.Thread(target=server.serve_forever, daemon=True)
        self._thread.start()

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5.0)
            self._thread = None

    def __enter__(self) -> LlmEdge:
        self.start()
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        self.stop()

    @property
    def base_url(self) -> str:
        """The ``api_base`` the daemon is configured with: ``http://127.0.0.1:<port>/v1``."""
        if self._server is None:
            raise LlmEdgeError("the edge has not started")
        return f"http://{LOOPBACK_HOST}:{self._server.server_address[1]}/v1"

    def hits(self) -> list[dict[str, Any]]:
        """Every request since the last ``clear``, in arrival order."""
        with self._lock:
            return [dict(hit) for hit in self._hits]

    def clear(self) -> None:
        """End the current generation of the log; the page cursors are kept."""
        with self._lock:
            self._hits = []

    def script(self, completions: Sequence[Mapping[str, Any]]) -> None:
        """Replace the completion routes and restart every page cursor."""
        routes = _checked_routes({"completions": list(completions)}, "edge routes")
        with self._lock:
            self._completions = routes
            self._cursors = [0] * len(routes)

    def answer(self, method: str, path: str, body: bytes) -> Answer:
        """The status and JSON answer for one request, logged as one hit."""
        hit: dict[str, Any] = {
            "method": method,
            "path": path,
            "route": None,
            "page": None,
            "status": 0,
            "body_sha256": hashlib.sha256(body).hexdigest(),
        }
        try:
            request: Any = json.loads(body)
        except (json.JSONDecodeError, UnicodeDecodeError):
            request = None
        with self._lock:
            status, answer = self._route(path, request, hit)
            hit["status"] = status
            self._hits.append(hit)
        return status, answer

    def _route(self, path: str, request: Any, hit: dict[str, Any]) -> Answer:
        if path == COMPLETIONS_PATH:
            hit["response_format"] = (
                request.get("response_format") if isinstance(request, Mapping) else None
            )
        if path not in (EMBEDDINGS_PATH, COMPLETIONS_PATH):
            return _refusal(404, "no such path")
        if not isinstance(request, Mapping):
            return _refusal(400, "the body is not a JSON object")
        if path == EMBEDDINGS_PATH:
            return self._embeddings(request, hit)
        return self._completion(request, hit)

    def _embeddings(self, request: Mapping[str, Any], hit: dict[str, Any]) -> Answer:
        texts = request.get("input")
        if isinstance(texts, str):
            texts = [texts]
        if not isinstance(texts, list) or not texts or not all(isinstance(t, str) for t in texts):
            return _refusal(400, "input must be a string or a non-empty list of strings")
        hit["route"] = EMBEDDINGS_ROUTE
        rows = [
            {
                "object": "embedding",
                "index": index,
                "embedding": embedding_for_text(text, self._dim),
            }
            for index, text in enumerate(texts)
        ]
        return 200, {
            "object": "list",
            "model": str(request.get("model", "")),
            "data": rows,
            "usage": {"prompt_tokens": 0, "total_tokens": 0},
        }

    def _completion(self, request: Mapping[str, Any], hit: dict[str, Any]) -> Answer:
        system = _system_text(request.get("messages"))
        for position, route in enumerate(self._completions):
            if route["marker"] not in system:
                continue
            hit["route"] = route["route"]
            page = self._cursors[position]
            if page >= len(route["pages"]):
                return _refusal(404, f"route {route['route']} has no page left")
            self._cursors[position] = page + 1
            hit["page"] = page
            message = {**self._reply_message, "content": json.dumps(route["pages"][page])}
            return 200, {
                "id": f"corpus-{route['route']}-{page}",
                "object": "chat.completion",
                "created": 0,
                "model": str(request.get("model", "")),
                "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0},
            }
        return _refusal(404, "no scripted route matches the system prompt")
