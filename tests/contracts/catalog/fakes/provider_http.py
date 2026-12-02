"""A loopback HTTP provider fake whose request log is a case side effect.

One ``LoopbackProvider`` is an HTTP server bound to ``127.0.0.1`` only. It answers each
scripted ``(method, path)`` with that route's replies in order, the last reply repeating, and
answers any other request 404 with ``UNSCRIPTED_BODY``. Every request it receives, scripted or
not, is logged in arrival order: method, path, query, content type and body (JSON when the body
is JSON, text otherwise, ``None`` when empty). The ``arrival`` number is shared by every fake in
the process, so a capture over several fakes keeps their true order. A fixed port is bound only
when it is free; a busy one raises ``PortBusyError`` and nothing is bound. Another process on
the machine can call a fixed port (the live daemon probes 1234), so a fixed-port fake answers a
client outside this process's tree with the 404, logs nothing and consumes no reply.

A request is logged before its reply is written, so a client that has its answer finds the
request in the log. A query key given once logs as a string and a repeated key as a list of
strings. A body that is not UTF-8 logs as ``{"content_base64": <text>}``.

A ``hold`` reply is kept back: its request is logged and parked on a ``Hold`` (the holdable
proxy's pin and release) until ``release_held`` runs. The capture of a case's
``provider_loopback`` effect runs it when it closes, the case scope when the case ends, and
``stop`` before it stops serving. ``reply_events`` say ``held`` and ``released`` for a held
request and ``replied`` once a reply is written; a reply whose client is gone is not written.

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
from collections.abc import Callable, Mapping, Sequence
from contextlib import suppress
from dataclasses import dataclass, field
from functools import partial
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import TYPE_CHECKING, Any, Protocol
from urllib.parse import parse_qs, urlsplit

import psutil

if TYPE_CHECKING:
    from tests.contracts.catalog.fakes.qdrant import Hold
    from tests.contracts.catalog.fakes.stubs import StubTrigger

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
    A ``before_case`` reply is served only before the first ``clear()``: the restarted
    sequence after the case boundary skips it.
    A ``delay_ms`` reply is paced: it is written no sooner than that many milliseconds after its
    request arrived (a held one, once its hold is released and that time has passed). The
    request is logged when it arrives, as for any reply.
    """

    method: str
    path: str
    status: int = 200
    body: Any = None
    headers: Mapping[str, str] = field(default_factory=dict)
    hold: bool = False
    before_case: bool = False
    delay_ms: int = 0


class _Server(ThreadingHTTPServer):
    # No SO_REUSEADDR: a port another socket holds must refuse the bind.
    allow_reuse_address = False
    daemon_threads = True


def _in_own_tree(client: tuple[str, int], server: tuple[str, int]) -> bool:
    """Whether this process or a descendant holds the ``client`` end of the connection."""
    own = psutil.Process()
    for process in (own, *own.children(recursive=True)):
        with suppress(psutil.Error):
            for held in process.net_connections("tcp4"):
                if (held.laddr, held.raddr) == (client, server):
                    return True
    return False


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


def _new_hold(method: str, path: str) -> Hold:
    """A hold that pins this one request, from the holdable proxy's pin and release."""
    # Imported here: the module that defines it imports this one.
    from tests.contracts.catalog.fakes.qdrant import Hold

    return Hold(method, path, 1)


class LoopbackProvider:
    """A loopback fake with an optional stub call that starts its listener."""

    def __init__(
        self,
        name: str,
        replies: Sequence[ScriptedReply],
        *,
        port: int = 0,
        trigger: StubTrigger | None = None,
    ) -> None:
        self.name = name
        self.port = 0
        self._requested_port = port
        self._trigger = trigger
        self._replies = tuple(replies)
        self._lock = threading.Lock()
        self._log: list[dict[str, Any]] = []
        self._served: dict[tuple[str, str], int] = {}
        # Set by the first clear(): the case boundary, after which before_case replies are skipped.
        self._cleared = False
        self._held: dict[int, Hold] = {}
        self._events: list[dict[str, Any]] = []
        self._stopping = False
        self._stop_requested = threading.Event()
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

    @property
    def holds(self) -> bool:
        """Whether any of the fake's scripted replies is held."""
        return any(reply.hold for reply in self._replies)

    @property
    def waits_for_stub(self) -> bool:
        """Whether a stub call controls this fake's listener."""
        return self._trigger is not None

    def start(self) -> LoopbackProvider:
        """Bind and serve; a busy fixed port raises ``PortBusyError``."""
        if self._thread is None:
            self._start(self._requested_port)
        return self

    def _start(self, port: int) -> None:
        trigger = self._trigger
        server = self._open_server(port, listen=trigger is None)
        self.port = server.server_address[1]
        target: Callable[[], None]
        if trigger is not None:
            # A bound socket that has not called listen() can drop SYNs on macOS.
            # Release the port so a connection to the stopped fake gets a refusal.
            server.server_close()
            trigger.requested.unlink(missing_ok=True)
            trigger.listening.unlink(missing_ok=True)
            target = partial(self._serve_when_triggered, trigger)
        else:
            self._server = server
            target = server.serve_forever
        with self._lock:
            self._stopping = False
            self._stop_requested.clear()
        self._thread = threading.Thread(target=target, name=f"loopback-{self.name}", daemon=True)
        self._thread.start()

    def _open_server(self, port: int, *, listen: bool) -> _Server:
        server = _Server((LOOPBACK_HOST, port), self._handler(), bind_and_activate=False)
        # Only a gated listener rebinds the same port after serving a case's connections.
        server.allow_reuse_address = self._trigger is not None
        try:
            server.server_bind()
            if listen:
                server.server_activate()
        except OSError as error:
            server.server_close()
            if error.errno == errno.EADDRINUSE:
                raise PortBusyError(
                    f"the {self.name} fake cannot bind {LOOPBACK_HOST}:{port}: the port is busy"
                ) from error
            raise
        return server

    def _serve_when_triggered(self, trigger: StubTrigger) -> None:
        while not trigger.requested.is_file():
            if self._stop_requested.wait(_POLL_SECONDS):
                return
        with self._lock:
            if self._stopping:
                return
            server = self._open_server(self.port, listen=True)
            try:
                trigger.listening.touch()
            except OSError:
                server.server_close()
                raise
            self._server = server
        server.serve_forever(poll_interval=_POLL_SECONDS)

    def stop(self) -> None:
        """Release every held reply, then stop serving and release the port.

        A request that arrives while the fake stops is answered at once, never held.
        """
        with self._lock:
            self._stopping = True
            self._stop_requested.set()
            server, thread = self._server, self._thread
            self._server = self._thread = None
        self.release_held()
        if server is not None:
            server.shutdown()
            server.server_close()
        if thread is not None:
            thread.join(timeout=CAPTURE_CAP_SECONDS)
        self.port = 0

    def reset_stub_trigger(self) -> None:
        """Take the activated fake down again, keeping its configured origin."""
        trigger = self._trigger
        if self._thread is None or trigger is None or not trigger.requested.is_file():
            return
        port = self.port
        self.stop()
        self._start(port)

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
        """Drop the request log and restart every route's reply sequence without its
        ``before_case`` replies.

        A held request stays held and the reply events are kept, so a hold taken before the
        case boundary is still released, and seen released, when the case ends.
        """
        with self._lock:
            self._log.clear()
            self._served.clear()
            self._cleared = True

    def pending(self) -> list[int]:
        """The arrival numbers of the held requests whose replies are not yet released.

        It counts every unreleased hold since the fake started, with no arrival baseline, so a
        caller that needs only later holds compares against its own earlier reading.
        """
        with self._lock:
            return sorted(self._held)

    def reply_events(self) -> list[dict[str, Any]]:
        """``{arrival, event}`` items in order: ``held`` and ``released`` for a held request,
        and ``replied`` once any request's reply is written."""
        with self._lock:
            return [dict(item) for item in self._events]

    def release_held(self) -> None:
        """Release every held reply, so each held request is answered now."""
        with self._lock:
            released = sorted(self._held.items())
            self._held.clear()
            self._events.extend(
                {"arrival": arrival, "event": "released"} for arrival, _ in released
            )
        for _, hold in released:
            hold.release()

    def drop_holds(self) -> None:
        """Close each held request without writing a response."""
        with self._lock:
            for arrival, hold in sorted(self._held.items()):
                self._events.append({"arrival": arrival, "event": "dropped"})
                hold.drop()
            self._held.clear()

    def _replied(self, arrival: int) -> None:
        with self._lock:
            self._events.append({"arrival": arrival, "event": "replied"})

    def _answer(
        self, method: str, target: str, content_type: str | None, raw: bytes
    ) -> tuple[int, ScriptedReply | None, bool]:
        """Log one request and return its arrival, optional reply and drop flag.

        A held reply returns once its hold is released. One kept past the hold limit leaves
        ``pending`` and is answered then.
        """
        parts = urlsplit(target)
        key = (method, parts.path)
        hold: Hold | None = None
        with self._lock:
            route = [
                reply
                for reply in self._replies
                if (reply.method, reply.path) == key and not (self._cleared and reply.before_case)
            ]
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
                return arrival, None, False
            served = self._served.get(key, 0)
            self._served[key] = served + 1
            reply = route[min(served, len(route) - 1)]
            if reply.hold and not self._stopping:
                hold = _new_hold(method, parts.path)
                self._held[arrival] = hold
                self._events.append({"arrival": arrival, "event": "held"})
        if hold is not None and not hold.pin():
            with self._lock:
                self._held.pop(arrival, None)
                if hold.dropped:
                    return arrival, reply, True
        return arrival, reply, False

    def _handler(self) -> type[BaseHTTPRequestHandler]:
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def _serve(self) -> None:
                arrived = time.monotonic()
                arrival: int | None = None
                reply: ScriptedReply | None = None
                if not fake._requested_port or _in_own_tree(
                    self.client_address, self.connection.getsockname()
                ):
                    length = int(self.headers.get("content-length") or 0)
                    raw = self.rfile.read(length) if length else b""
                    arrival, reply, dropped = fake._answer(
                        self.command, self.path, self.headers.get("content-type"), raw
                    )
                    if dropped:
                        self.close_connection = True
                        return
                else:
                    # An outside caller's body is never read, so its connection ends with the 404.
                    self.close_connection = True
                if reply is None:
                    status, body, headers = UNSCRIPTED_STATUS, UNSCRIPTED_BODY, {}
                else:
                    status, body, headers = reply.status, reply.body, dict(reply.headers)
                    paced = arrived + reply.delay_ms / 1000 - time.monotonic()
                    if paced > 0:
                        time.sleep(paced)
                payload = b"" if body is None else json.dumps(body).encode()
                try:
                    self.send_response(status)
                    if body is not None and "content-type" not in {k.lower() for k in headers}:
                        self.send_header("content-type", "application/json")
                    for name, value in headers.items():
                        self.send_header(name, value)
                    self.send_header("content-length", str(len(payload)))
                    self.end_headers()
                    if self.command != "HEAD":
                        self.wfile.write(payload)
                    self.wfile.flush()
                except OSError:
                    # The client is gone (a held reply's caller gave up): nothing is written.
                    self.close_connection = True
                    return
                if arrival is not None:
                    fake._replied(arrival)

            do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_HEAD = do_OPTIONS = _serve

            def log_message(self, *args: Any) -> None:
                """The fake's own request log replaces the server's stderr lines."""

        return Handler


class RequestLog(Protocol):
    """A loopback fake's request log: entries in arrival order, each with its ``arrival``, and
    the release of its held replies."""

    def requests(self) -> list[dict[str, Any]]: ...

    def release_held(self) -> None: ...


class ProviderLoopbackCapture:
    """The ``provider_loopback`` side effect: the listed fakes' requests during one case.

    Entering the capture marks each listed fake's log; leaving it, however the case ends,
    releases every listed fake's held replies, so the case answers before them and none
    outlives the case. ``drain`` returns the entries logged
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
        """Release the listed fakes' held replies; the logs stay as the case left them."""
        for name in self._names:
            self._fakes[name].release_held()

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
