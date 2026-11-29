"""A per-child relay in front of the run's provider edge, so edge hits are told apart by sender.

The run's provider edge is shared: the family daemon sends its own provider requests through it
(a model-metadata fetch, say) while a CLI child runs. The edge's log cannot say who sent a
request, so a CLI case is routed through its own relay instead. The child's proxy variables name
the relay; the relay logs the host of every CONNECT it is asked for, then forwards the bytes it
read and pipes the tunnel both ways to the edge unchanged, so TLS, the edge's scripted replies and
its log are exactly what a direct connection gets. A case blames its child only for an edge hit
whose host the child's relay was asked for. The Rust sealed observer runs the same relay
(crates/gdaemon/tests/http_replay/cli_sandbox/edge.rs).
"""

from __future__ import annotations

import socket
import threading
from pathlib import Path
from typing import Any, Protocol

LOOPBACK = "127.0.0.1"
ACCEPT_POLL_SECONDS = 0.05
MAX_HEAD_LINE_BYTES = 65536
_CHUNK_BYTES = 65536
_JOIN_SECONDS = 5.0


class RelayedEdge(Protocol):
    """The run's provider edge as the relay forwards to it."""

    @property
    def address(self) -> tuple[str, int]: ...

    def ca_path(self) -> Path: ...

    def hits(self) -> list[dict[str, Any]]: ...


def connect_host(request_line: bytes) -> str | None:
    """The host a CONNECT request line names, as the edge reads it; ``None`` for any other line."""
    method, _, rest = request_line.decode("latin-1").strip().partition(" ")
    if method != "CONNECT":
        return None
    target = rest.partition(" ")[0]
    return target.rpartition(":")[0].strip("[]") or None


def _pipe(source: socket.socket, sink: socket.socket) -> None:
    """Copy ``source`` to ``sink`` until ``source`` ends, then end ``sink``'s write half."""
    try:
        while chunk := source.recv(_CHUNK_BYTES):
            sink.sendall(chunk)
    except OSError:
        pass
    finally:
        try:
            sink.shutdown(socket.SHUT_WR)
        except OSError:
            pass


class ChildEdgeRelay:
    """A loopback relay for one CLI child, in front of ``edge``; the child's CliProviderEdge."""

    def __init__(self, edge: RelayedEdge) -> None:
        self._edge = edge
        self._listener = socket.create_server((LOOPBACK, 0))
        self._listener.settimeout(ACCEPT_POLL_SECONDS)
        self._lock = threading.Lock()
        self._hosts: list[str] = []
        self._sockets: list[socket.socket] = []
        self._threads: list[threading.Thread] = []
        self._stopping = threading.Event()
        self._accepting = threading.Thread(
            target=self._accept_forever, name="cli-edge-relay", daemon=True
        )

    @property
    def address(self) -> tuple[str, int]:
        """The relay's loopback address, which the child's proxy variables name."""
        host, port = self._listener.getsockname()[:2]
        return str(host), int(port)

    def ca_path(self) -> Path:
        """The edge's test authority: the relay never terminates TLS."""
        return self._edge.ca_path()

    def hits(self) -> list[dict[str, Any]]:
        """The edge's own log, every sender's requests included."""
        return self._edge.hits()

    def hosts(self) -> frozenset[str]:
        """Every host the child asked the relay to CONNECT to."""
        with self._lock:
            return frozenset(self._hosts)

    def __enter__(self) -> ChildEdgeRelay:
        self._accepting.start()
        return self

    def __exit__(self, *exc: object) -> None:
        self._stopping.set()
        self._accepting.join(timeout=_JOIN_SECONDS)
        self._listener.close()
        with self._lock:
            sockets, threads = list(self._sockets), list(self._threads)
        for sock in sockets:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            sock.close()
        for thread in threads:
            thread.join(timeout=_JOIN_SECONDS)

    def _accept_forever(self) -> None:
        while not self._stopping.is_set():
            try:
                conn, _ = self._listener.accept()
            except TimeoutError:
                continue
            except OSError:
                return
            conn.settimeout(None)
            self._spawn(self._relay, conn)

    def _spawn(self, target: Any, *args: Any) -> None:
        thread = threading.Thread(target=target, args=args, daemon=True)
        with self._lock:
            self._threads.append(thread)
        thread.start()

    def _track(self, sock: socket.socket) -> None:
        with self._lock:
            self._sockets.append(sock)

    def _relay(self, conn: socket.socket) -> None:
        """Log the host the connection's first line asks for, then pipe it to the edge."""
        self._track(conn)
        head = b""
        try:
            while b"\n" not in head and len(head) < MAX_HEAD_LINE_BYTES:
                chunk = conn.recv(_CHUNK_BYTES)
                if not chunk:
                    break
                head += chunk
            if not head:
                return
            host = connect_host(head.partition(b"\n")[0])
            if host is not None:
                with self._lock:
                    self._hosts.append(host)
            upstream = socket.create_connection(self._edge.address)
        except OSError:
            return
        self._track(upstream)
        try:
            upstream.sendall(head)
        except OSError:
            return
        self._spawn(_pipe, upstream, conn)
        _pipe(conn, upstream)
