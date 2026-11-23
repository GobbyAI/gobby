"""A loopback OpenAI-compatible fake for the memory and code-index recordings.

The edge serves ``POST /v1/embeddings`` and ``POST /v1/chat/completions`` on 127.0.0.1 over plain
HTTP, which is how the daemon reaches a local ``api_base``. Embeddings are deterministic: each
input text gets ``embedding_for_text(text, dim)``, a unit vector derived from the text's sha256,
answered in input order with ``index`` 0..n-1. Completions are scripted per case: a route names a
``marker`` that the request's system message must contain and an ordered list of ``pages``; each
matching request consumes the next page and answers it as the JSON text of
``choices[0].message.content``. A request no route matches is refused with HTTP 404.

Every request is logged in arrival order as one hit: method, path, the matched ``route`` (None
when unmatched), the consumed ``page`` index (None for embeddings and unmatched requests), the
sha256 of the raw body and, for completions, the request's ``response_format``. Raw bodies and
headers are never logged. ``clear`` ends one generation of the log, so the recorder keeps one per
case, as it does for the provider edge (``recorder_v3_support.ProviderEdgeLog``).
"""

from __future__ import annotations

import threading
from collections.abc import Mapping, Sequence
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import TracebackType
from typing import Any

EMBEDDINGS_PATH = "/v1/embeddings"
COMPLETIONS_PATH = "/v1/chat/completions"
SCRIPTS_DIR = Path(__file__).resolve().parent / "llm_edge"
LOOPBACK_HOST = "127.0.0.1"


class LlmEdgeError(RuntimeError):
    """The edge was used before it started, or a completion script is malformed."""


def embedding_for_text(text: str, dim: int) -> list[float]:
    """The pinned embedding of ``text``: a sha256-derived unit vector of ``dim`` components.

    The value depends only on the text's UTF-8 bytes and ``dim``, so it is the same on every run
    and platform, and distinct texts get distinct vectors.
    """
    return [0.0] * dim


def load_completions(path: Path) -> list[dict[str, Any]]:
    """Read one case's completion routes from a script file (``{"completions": [...]}``)."""
    return []


class _StubHandler(BaseHTTPRequestHandler):
    """Answers every request 501 until the edge is implemented."""

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length") or 0)
        self.rfile.read(length)
        self.send_response(501)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, format: str, *args: Any) -> None:
        return


class LlmEdge:
    """One loopback OpenAI-compatible edge with a configured embedding dimension and routes."""

    def __init__(self, *, dim: int, completions: Sequence[Mapping[str, Any]] = ()) -> None:
        self._dim = dim
        self._completions = [dict(route) for route in completions]
        self._server: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None

    def start(self) -> None:
        server = ThreadingHTTPServer((LOOPBACK_HOST, 0), _StubHandler)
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
        return []

    def clear(self) -> None:
        """End the current generation of the log."""
        return
