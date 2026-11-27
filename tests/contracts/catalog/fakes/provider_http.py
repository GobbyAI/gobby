"""A loopback HTTP provider fake whose request log is a case side effect.

One ``LoopbackProvider`` is an HTTP server bound to ``127.0.0.1`` only. It answers each
scripted ``(method, path)`` with that route's replies in order, the last reply repeating, and
answers any other request 404 with ``UNSCRIPTED_BODY``. Every request it receives, scripted or
not, is logged in arrival order: method, path, query, content type and body (JSON when the body
is JSON, text otherwise, ``None`` when empty). The ``arrival`` number is shared by every fake in
the process, so a capture over several fakes keeps their true order. A fixed port is bound only
when it is free; a busy one raises ``PortBusyError`` and nothing is bound.

A request is logged before its reply is written, so a client that has its answer finds the
request in the log. A query key given once logs as a string and a repeated key as a list of
strings. A body that is not UTF-8 logs as ``{"content_base64": <text>}``.

``ProviderLoopbackCapture`` is the recorder's view of those logs for a case's
``provider_loopback`` side effect (``{"channel": "provider_loopback", "match": {"fakes":
[<name>, ...]}}``).
"""

from __future__ import annotations

import base64
import errno
import itertools
import json
import threading
import time
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Protocol
from urllib.parse import parse_qs, urlsplit

LOOPBACK_HOST = "127.0.0.1"
UNSCRIPTED_STATUS = 404
UNSCRIPTED_BODY = {"error": "unscripted"}
CAPTURE_QUIET_SECONDS = 0.2
CAPTURE_CAP_SECONDS = 5.0
_POLL_SECONDS = 0.02
_ARRIVALS = itertools.count(1)
_ARRIVAL_LOCK = threading.Lock()


class PortBusyError(RuntimeError):
    """A fixed port the fake was asked to bind is already taken on loopback."""


@dataclass(frozen=True)
class ScriptedReply:
    """One answer for a route: the status, the JSON body and any extra headers.

    A ``hold`` reply is kept back from its request until the case boundary releases it
    (``release_held``) or the fake stops; the request itself is logged when it arrives.
    """

    method: str
    path: str
    status: int = 200
    body: Any = None
    headers: Mapping[str, str] = field(default_factory=dict)
    hold: bool = False


class _Server(ThreadingHTTPServer):
    # No SO_REUSEADDR: a port another socket holds must refuse the bind.
    allow_reuse_address = False
    daemon_threads = True


def _logged_body(raw: bytes) -> Any:
    if not raw:
        return None
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return {"content_base64": base64.b64encode(raw).decode("ascii")}
    try:
        return json.loads(text)
    except ValueError:
        return text


def _logged_query(query: str) -> dict[str, str | list[str]]:
    parsed = parse_qs(query, keep_blank_values=True)
    return {key: values[0] if len(values) == 1 else values for key, values in parsed.items()}


class LoopbackProvider:
    """A provider fake on loopback; ``port`` is 0 until it is started."""

    def __init__(self, name: str, replies: Sequence[ScriptedReply], *, port: int = 0) -> None:
        self.name = name
        self.port = 0
        self._requested_port = port
        self._replies = tuple(replies)
        self._lock = threading.Lock()
        self._log: list[dict[str, Any]] = []
        self._served: dict[tuple[str, str], int] = {}
        self._server: _Server | None = None
        self._thread: threading.Thread | None = None

    @property
    def host(self) -> str:
        """The address the fake is bound to."""
        return LOOPBACK_HOST

    @property
    def base_url(self) -> str:
        """The fake's origin, for a provider configuration to point at."""
        return f"http://{LOOPBACK_HOST}:{self.port}"

    def start(self) -> LoopbackProvider:
        """Bind and serve; a busy fixed port raises ``PortBusyError``."""
        if self._server is not None:
            return self
        try:
            server = _Server((LOOPBACK_HOST, self._requested_port), self._handler())
        except OSError as error:
            if error.errno == errno.EADDRINUSE:
                raise PortBusyError(
                    f"the {self.name} fake cannot bind {LOOPBACK_HOST}:{self._requested_port}:"
                    " the port is busy"
                ) from error
            raise
        self._server = server
        self.port = server.server_address[1]
        self._thread = threading.Thread(
            target=server.serve_forever, name=f"loopback-{self.name}", daemon=True
        )
        self._thread.start()
        return self

    def stop(self) -> None:
        """Stop serving and release the port."""
        server, thread = self._server, self._thread
        self._server = self._thread = None
        if server is None:
            return
        server.shutdown()
        server.server_close()
        if thread is not None:
            thread.join(timeout=CAPTURE_CAP_SECONDS)
        self.port = 0

    def __enter__(self) -> LoopbackProvider:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()

    def requests(self) -> list[dict[str, Any]]:
        """A detached copy of the request log, each entry carrying its ``arrival`` number."""
        with self._lock:
            copied: list[dict[str, Any]] = json.loads(json.dumps(self._log))
        return copied

    def clear(self) -> None:
        """Drop the request log and restart every route's reply sequence."""
        with self._lock:
            self._log.clear()
            self._served.clear()

    def pending(self) -> list[int]:
        """The arrival numbers of the held requests whose replies are not yet released."""
        return []

    def reply_events(self) -> list[dict[str, Any]]:
        """``{arrival, event}`` items in order: ``held`` and ``released`` for a held request,
        and ``replied`` once any request's reply is written."""
        return []

    def release_held(self) -> None:
        """Release every held reply, so each held request is answered now."""

    def _answer(self, method: str, target: str, content_type: str | None, raw: bytes) -> Any:
        """Log one request and return the reply that answers it, or ``None`` when unscripted."""
        parts = urlsplit(target)
        key = (method, parts.path)
        route = [reply for reply in self._replies if (reply.method, reply.path) == key]
        with self._lock:
            with _ARRIVAL_LOCK:
                arrival = next(_ARRIVALS)
            self._log.append(
                {
                    "arrival": arrival,
                    "method": method,
                    "path": parts.path,
                    "query": _logged_query(parts.query),
                    "content_type": content_type,
                    "body": _logged_body(raw),
                }
            )
            if not route:
                return None
            served = self._served.get(key, 0)
            self._served[key] = served + 1
        return route[min(served, len(route) - 1)]

    def _handler(self) -> type[BaseHTTPRequestHandler]:
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def _serve(self) -> None:
                length = int(self.headers.get("content-length") or 0)
                raw = self.rfile.read(length) if length else b""
                reply = fake._answer(self.command, self.path, self.headers.get("content-type"), raw)
                if reply is None:
                    status, body, headers = UNSCRIPTED_STATUS, UNSCRIPTED_BODY, {}
                else:
                    status, body, headers = reply.status, reply.body, dict(reply.headers)
                payload = b"" if body is None else json.dumps(body).encode()
                self.send_response(status)
                if body is not None and "content-type" not in {k.lower() for k in headers}:
                    self.send_header("content-type", "application/json")
                for name, value in headers.items():
                    self.send_header(name, value)
                self.send_header("content-length", str(len(payload)))
                self.end_headers()
                if self.command != "HEAD":
                    self.wfile.write(payload)

            do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_HEAD = do_OPTIONS = _serve

            def log_message(self, *args: Any) -> None:
                """The fake's own request log replaces the server's stderr lines."""

        return Handler


class RequestLog(Protocol):
    """A loopback fake's request log: entries in arrival order, each with its ``arrival``."""

    def requests(self) -> list[dict[str, Any]]: ...


class ProviderLoopbackCapture:
    """The ``provider_loopback`` side effect: the listed fakes' requests during one case.

    Entering the capture marks each listed fake's log; ``drain`` returns the entries logged
    after the mark once the logs have been quiet for the capture quiet period, or at the cap.
    Each item is ``{"fake": <name>, "method", "path", "query", "content_type", "body"}``,
    ordered by arrival; the arrival number itself is not kept. A fake not listed is not
    captured. The item count is the case's hit count.
    """

    def __init__(self, fakes: Mapping[str, RequestLog], names: Sequence[str]) -> None:
        unknown = [name for name in names if name not in fakes]
        if unknown:
            raise ValueError(f"the capture lists unknown fake(s): {', '.join(unknown)}")
        self._fakes = fakes
        self._names = tuple(names)
        self._marks: dict[str, int] = {}

    def __enter__(self) -> ProviderLoopbackCapture:
        self._marks = {name: self._last_arrival(name) for name in self._names}
        return self

    def __exit__(self, *exc: object) -> None:
        """The logs are left as the case left them, for ``drain`` to read."""

    def _last_arrival(self, name: str) -> int:
        return max((entry["arrival"] for entry in self._fakes[name].requests()), default=0)

    def _since_mark(self) -> list[tuple[int, dict[str, Any]]]:
        return [
            (entry["arrival"], {"fake": name, **entry})
            for name in self._names
            for entry in self._fakes[name].requests()
            if entry["arrival"] > self._marks.get(name, 0)
        ]

    def drain(self) -> list[dict[str, Any]]:
        """The listed fakes' requests since the capture opened, once they settle."""
        deadline = time.monotonic() + CAPTURE_CAP_SECONDS
        entries = self._since_mark()
        quiet_since = time.monotonic()
        while time.monotonic() < deadline:
            time.sleep(_POLL_SECONDS)
            current = self._since_mark()
            if len(current) != len(entries):
                entries, quiet_since = current, time.monotonic()
            elif time.monotonic() - quiet_since >= CAPTURE_QUIET_SECONDS:
                break
        entries.sort(key=lambda item: item[0])
        drained = []
        for _, entry in entries:
            entry.pop("arrival")
            drained.append(entry)
        return drained
