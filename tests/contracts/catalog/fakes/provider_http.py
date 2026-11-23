"""A loopback HTTP provider fake whose request log is a case side effect.

One ``LoopbackProvider`` is an HTTP server bound to ``127.0.0.1`` only. It answers each
scripted ``(method, path)`` with that route's replies in order, the last reply repeating, and
answers any other request 404 with ``UNSCRIPTED_BODY``. Every request it receives, scripted or
not, is logged in arrival order: method, path, query, content type and body (JSON when the body
is JSON, text otherwise, ``None`` when empty). The ``arrival`` number is shared by every fake in
the process, so a capture over several fakes keeps their true order. A fixed port is bound only
when it is free; a busy one raises ``PortBusyError`` and nothing is bound.

``ProviderLoopbackCapture`` is the recorder's view of those logs for a case's
``provider_loopback`` side effect (``{"channel": "provider_loopback", "match": {"fakes":
[<name>, ...]}}``).
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any, Protocol

LOOPBACK_HOST = "127.0.0.1"
UNSCRIPTED_STATUS = 404
UNSCRIPTED_BODY = {"error": "unscripted"}


class PortBusyError(RuntimeError):
    """A fixed port the fake was asked to bind is already taken on loopback."""


@dataclass(frozen=True)
class ScriptedReply:
    """One answer for a route: the status, the JSON body and any extra headers."""

    method: str
    path: str
    status: int = 200
    body: Any = None
    headers: Mapping[str, str] = field(default_factory=dict)


class LoopbackProvider:
    """A provider fake on loopback; ``port`` is 0 until it is started."""

    def __init__(self, name: str, replies: Sequence[ScriptedReply], *, port: int = 0) -> None:
        self.name = name
        self.port = 0
        self._requested_port = port
        self._replies = tuple(replies)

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
        return self

    def stop(self) -> None:
        """Stop serving and release the port."""

    def __enter__(self) -> LoopbackProvider:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()

    def requests(self) -> list[dict[str, Any]]:
        """A detached copy of the request log, each entry carrying its ``arrival`` number."""
        return []

    def clear(self) -> None:
        """Drop the request log and restart every route's reply sequence."""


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
        self._fakes = fakes
        self._names = tuple(names)

    def __enter__(self) -> ProviderLoopbackCapture:
        return self

    def __exit__(self, *exc: object) -> None:
        """The logs are left as the case left them, for ``drain`` to read."""

    def drain(self) -> list[dict[str, Any]]:
        """The listed fakes' requests since the capture opened, once they settle."""
        return []
