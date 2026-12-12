"""Daemon→browser frame relay, queues, and host-frame pump (plan 4.3)."""

from __future__ import annotations

import asyncio
import base64
import logging
import time
from collections import deque
from collections.abc import Awaitable, Callable
from dataclasses import dataclass, field
from typing import Any

from websockets.exceptions import ConnectionClosed

from gobby.config.terminals import ATTACH_HISTORY_LINES
from gobby.storage.terminals import AttachLocator
from gobby.terminals.frame_client import FrameLagError, FrameProtocolError
from gobby.terminals.ws_protocol import (
    TERMINAL_WS_FRAME_QUEUE_BYTES,
    TERMINAL_WS_FRAME_QUEUE_ENTRIES,
    TERMINAL_WS_FRAME_SEND_TIMEOUT_S,
    TERMINAL_WS_LIFECYCLE_RESERVE_MAX_BYTES,
    TERMINAL_WS_LIFECYCLE_RESERVE_MAX_ENTRIES,
    TERMINAL_WS_LIFECYCLE_SEND_TIMEOUT_S,
    canonical_json,
    emit_proxied_event,
)

logger = logging.getLogger(__name__)

LIFECYCLE_TYPES = frozenset(
    {"terminal_attachment_finalized", "terminal_lease_lost", "terminal_control_result"}
)


@dataclass
class _Queued:
    payload: dict[str, Any]
    raw: str
    size: int
    completion: asyncio.Future[None] | None = None


@dataclass
class SocketRelay:
    """Per-WebSocket outbound frame queue plus reserved lifecycle capacity."""

    websocket: Any
    close: Any
    frame_q: deque[_Queued] = field(default_factory=deque)
    frame_bytes: int = 0
    life_q: deque[_Queued] = field(default_factory=deque)
    life_bytes: int = 0
    closed: bool = False
    _work: asyncio.Event = field(default_factory=asyncio.Event)
    _sender: asyncio.Task[None] | None = None
    _current: _Queued | None = None

    def start(self) -> None:
        if self._sender is None:
            self._sender = asyncio.create_task(self._run())

    def _pack(
        self,
        payload: dict[str, Any],
        completion: asyncio.Future[None] | None = None,
        *,
        raw_bytes: bytes | None = None,
    ) -> _Queued:
        if raw_bytes is None:
            raw_bytes = canonical_json(payload)
        return _Queued(
            payload=payload,
            raw=raw_bytes.decode("utf-8"),
            size=len(raw_bytes),
            completion=completion,
        )

    def enqueue_frame(self, payload: dict[str, Any], raw_bytes: bytes) -> str | None:
        if self.closed:
            return "relay_overflow"
        item = self._pack(payload, raw_bytes=raw_bytes)
        if (
            len(self.frame_q) >= TERMINAL_WS_FRAME_QUEUE_ENTRIES
            or self.frame_bytes + item.size > TERMINAL_WS_FRAME_QUEUE_BYTES
        ):
            return "relay_overflow"
        self.frame_q.append(item)
        self.frame_bytes += item.size
        self._work.set()
        return None

    def enqueue_lifecycle(
        self,
        payload: dict[str, Any],
        completion: asyncio.Future[None] | None = None,
    ) -> str | None:
        if self.closed:
            return "reserve_overflow"
        item = self._pack(payload, completion)
        if (
            len(self.life_q) >= TERMINAL_WS_LIFECYCLE_RESERVE_MAX_ENTRIES
            or self.life_bytes + item.size > TERMINAL_WS_LIFECYCLE_RESERVE_MAX_BYTES
        ):
            return "reserve_overflow"
        self.life_q.append(item)
        self.life_bytes += item.size
        self._work.set()
        return None

    async def _run(self) -> None:
        try:
            while not self.closed:
                if not self.life_q and not self.frame_q:
                    self._work.clear()
                    await self._work.wait()
                    continue
                if self.life_q:
                    item = self.life_q.popleft()
                    self.life_bytes -= item.size
                    timeout = TERMINAL_WS_LIFECYCLE_SEND_TIMEOUT_S
                    fail = "reserve_overflow"
                else:
                    item = self.frame_q.popleft()
                    self.frame_bytes -= item.size
                    timeout = TERMINAL_WS_FRAME_SEND_TIMEOUT_S
                    fail = "proxy_lag"
                self._current = item
                try:
                    await asyncio.wait_for(self.websocket.send(item.raw), timeout=timeout)
                except ConnectionClosed:
                    await self.shutdown("ws_close")
                    return
                except (TimeoutError, OSError, ConnectionError):
                    await self.shutdown(fail)
                    return
                except Exception:
                    logger.exception("terminal proxy relay send failed")
                    await self.shutdown(fail)
                    return
                else:
                    _settle_lifecycle(item)
                finally:
                    if self._current is item:
                        self._current = None
        except asyncio.CancelledError:
            raise

    async def shutdown(self, reason: str) -> None:
        if self.closed:
            return
        self.closed = True
        self._work.set()
        sender = self._sender
        self._sender = None
        pending_lifecycle = [item for item in [self._current, *self.life_q] if item is not None]
        if sender is not None and sender is not asyncio.current_task():
            sender.cancel()
            try:
                await sender
            except asyncio.CancelledError:
                pass
        self._current = None
        self.life_q.clear()
        self.life_bytes = 0
        self.frame_q.clear()
        self.frame_bytes = 0
        closer = getattr(self.websocket, "close", None)
        if callable(closer):
            result = closer()
            if asyncio.iscoroutine(result):
                try:
                    await result
                except Exception:
                    logger.debug("websocket close failed", exc_info=True)
        try:
            if callable(self.close):
                await self.close(reason)
        except Exception:
            logger.exception("terminal proxy relay cleanup failed")
        finally:
            error = ConnectionError(f"terminal proxy relay closed: {reason}")
            for item in pending_lifecycle:
                _settle_lifecycle(item, error)


@dataclass
class ProxyAttachment:
    """One daemon host-frame attachment bound to a browser attachment_id."""

    terminal_id: str
    attachment_id: str
    websocket: Any
    frame: Any
    encoding: str
    backend: str
    terminal: Any = None
    task: asyncio.Task[None] | None = None
    # The newest valid theme this attachment declared; it reaches the host
    # while the attachment holds the writer lease (or nobody does).
    theme: Any = None
    # Reopens the host frame after an in-place host upgrade closed it; None
    # when it cannot. The relay reconnects only to the same host epoch at a
    # later upgrade generation than the one it attached at.
    reopen: Callable[[], Awaitable[Any]] | None = None
    host_epoch: str | None = None
    host_generation: int | None = None


async def bind_proxy_frame(
    frame: Any, locator: AttachLocator, encoding: str, *, handshake_timeout: float | None
) -> None:
    """Handshake an opened host frame and attach it to the located terminal."""
    handshake = getattr(frame, "handshake", None)
    if callable(handshake):
        async with asyncio.timeout(handshake_timeout):
            await handshake(locator, encoding=encoding)
    attach = getattr(frame, "attach_terminal", None)
    if callable(attach):
        await attach(locator, reservation_id=None)


async def close_frame_quietly(frame: Any) -> None:
    closer = getattr(frame, "close", None)
    if not callable(closer):
        return
    try:
        result = closer()
        if asyncio.iscoroutine(result):
            await result
    except Exception:
        logger.debug("frame close failed", exc_info=True)


class ProxyHub:
    """Owns per-socket relays and host-frame pumps."""

    def __init__(self, owner: Any) -> None:
        self._owner = owner
        self.relays: dict[Any, SocketRelay] = {}
        self.attachments: dict[str, ProxyAttachment] = {}
        self.by_socket: dict[Any, set[str]] = {}

    def relay_for(self, websocket: Any) -> SocketRelay:
        relay = self.relays.get(websocket)
        if relay is None:
            relay = SocketRelay(
                websocket=websocket, close=lambda reason: self._on_socket_fail(websocket, reason)
            )
            self.relays[websocket] = relay
            relay.start()
        return relay

    async def start_proxy(
        self,
        websocket: Any,
        *,
        terminal_id: str,
        attachment_id: str,
        locator: AttachLocator,
        frame: Any,
        encoding: str,
        handshake_timeout: float | None = None,
        terminal: Any = None,
        reopen: Callable[[], Awaitable[Any]] | None = None,
        host_generation: int | None = None,
    ) -> None:
        await bind_proxy_frame(frame, locator, encoding, handshake_timeout=handshake_timeout)
        record = ProxyAttachment(
            terminal_id=terminal_id,
            attachment_id=attachment_id,
            websocket=websocket,
            frame=frame,
            encoding=encoding,
            backend=locator.backend,
            terminal=terminal,
            reopen=reopen,
            host_epoch=locator.frame_host_epoch,
            host_generation=host_generation,
        )
        self.attachments[attachment_id] = record
        self.by_socket.setdefault(websocket, set()).add(attachment_id)

    def start_pump(self, attachment_id: str) -> None:
        """Begin relaying host frames once the client holds its attach result.

        Frames are keyed by attachment id, and the client learns that id from
        ``terminal_attach_result``, so nothing may reach the socket before the
        result does. Unknown or already pumping attachments are left alone.
        """
        record = self.attachments.get(attachment_id)
        if record is None or record.task is not None:
            return
        record.task = asyncio.create_task(self._pump(record))

    async def _emit_native_history(self, record: ProxyAttachment) -> str | None:
        """Send the history frame a native ANSI attachment never gets from the host.

        Every viewer that renders raw bytes treats ``terminal_attach_history`` as the start of
        an attachment: the web terminal resets its buffer and leaves the attaching
        state on it, so a native row without one never renders. Native scrollback
        lives behind the host's ``snapshot`` verb instead, so the daemon reads it
        in ANSI form and sends it as the history; a host that cannot answer still
        gets a frame, marked unavailable, so the viewer attaches. It goes out
        before the first host frame so it precedes the first ``terminal_output``.
        """
        history: dict[str, Any] = {
            "type": "terminal_attach_history",
            "terminal_id": record.terminal_id,
            "attachment_id": record.attachment_id,
            "text": "",
            "truncated": False,
            "dropped_bytes": 0,
            "total_bytes": 0,
        }
        runtime = None if record.terminal is None else self._owner._runtime_for("native")
        if runtime is not None:
            host = getattr(self._owner, "terminal_host_manager", None)
            config = self._owner.daemon_config
            lines = (
                config.terminals.attach_history_lines
                if config is not None
                else getattr(host, "attach_history_lines", ATTACH_HISTORY_LINES)
            )
            try:
                snapshot = await runtime.snapshot(record.terminal, lines=lines, mode="ansi")
            except Exception:
                logger.debug("native attach history unavailable", exc_info=True)
                history["unavailable"] = True
            else:
                history.update(
                    text=snapshot.text,
                    truncated=snapshot.truncated,
                    dropped_bytes=snapshot.dropped_bytes,
                    total_bytes=snapshot.total_bytes,
                )
        try:
            seq = self._owner._leases().next_message_seq(record.attachment_id)
        except Exception:
            await self.finalize_attachment(record.attachment_id, "message_seq_overflow")
            return "message_seq_overflow"
        return await self.emit_event(record.websocket, history, message_seq=seq)

    def frame_for(self, attachment_id: str) -> Any | None:
        record = self.attachments.get(attachment_id)
        return None if record is None else record.frame

    async def emit_event(
        self, websocket: Any, event: dict[str, Any], *, message_seq: int
    ) -> str | None:
        try:
            messages = emit_proxied_event(event, message_seq=message_seq)
        except (ValueError, TypeError):
            logger.debug("proxy emit refused", exc_info=True)
            return None
        relay = self.relay_for(websocket)
        for message, raw_bytes in messages:
            overflow = relay.enqueue_frame(message, raw_bytes)
            if overflow is not None:
                await relay.shutdown(overflow)
                return overflow
            await asyncio.sleep(0)
        return None

    async def emit_lifecycle(self, websocket: Any, event: dict[str, Any]) -> None:
        async def publish(stamped: dict[str, Any]) -> None:
            relay = self.relay_for(websocket)
            completion = asyncio.get_running_loop().create_future()
            overflow = relay.enqueue_lifecycle(stamped, completion)
            if overflow is not None:
                await relay.shutdown(overflow)
                completion.cancel()
                return
            try:
                await asyncio.shield(completion)
            except ConnectionError:
                # shutdown settles this future after retiring the failed recipient.
                # Its lost delivery must not fence the daemon-wide publisher.
                return

        await self._owner._leases().publish_lifecycle(event, publish)

    def _take_attachment(self, attachment_id: str) -> ProxyAttachment | None:
        record = self.attachments.pop(attachment_id, None)
        if record is None:
            return None
        self._owner._leases().begin_finalization(attachment_id)
        owned = self.by_socket.get(record.websocket)
        if owned is not None:
            owned.discard(attachment_id)
        task = record.task
        record.task = None
        if task is not None and task is not asyncio.current_task():
            task.cancel()
        return record

    async def finalize_attachment(self, attachment_id: str, reason: str) -> None:
        record = self._take_attachment(attachment_id)
        if record is None:
            return
        try:
            await close_frame_quietly(record.frame)
        finally:
            event = await self._owner._leases().finalize(attachment_id, reason)
        if event is None:
            return
        await self._owner._apply_terminal_sizing(event.terminal_id, event.sizing)
        payload = {
            "type": "terminal_attachment_finalized",
            "terminal_id": event.terminal_id,
            "attachment_id": event.attachment_id,
            "reason": event.reason,
            "lease_generation": event.lease_generation,
        }
        if reason in {"relay_overflow", "reserve_overflow", "ws_close", "attach_reply_failed"}:
            return
        await self.emit_lifecycle(record.websocket, payload)

    async def _drop_socket_attachments(self, websocket: Any, reason: str) -> None:
        ids = self.by_socket.pop(websocket, set())
        records = [record for aid in ids if (record := self._take_attachment(aid)) is not None]
        try:
            await asyncio.gather(*(close_frame_quietly(record.frame) for record in records))
        finally:
            events = [
                await self._owner._leases().finalize(record.attachment_id, reason)
                for record in records
            ]
            for event in events:
                if event is not None:
                    await self._owner._apply_terminal_sizing(event.terminal_id, event.sizing)

    async def drop_socket(self, websocket: Any, reason: str) -> None:
        relay = self.relays.pop(websocket, None)
        try:
            await self._drop_socket_attachments(websocket, reason)
        finally:
            if relay is not None and not relay.closed:
                await relay.shutdown(reason)

    async def _on_socket_fail(self, websocket: Any, reason: str) -> None:
        relay = self.relays.pop(websocket, None)
        if relay is not None:
            relay.closed = True
        await self._drop_socket_attachments(websocket, reason)

    async def _pump(self, record: ProxyAttachment) -> None:
        reconnected = False
        try:
            while True:
                try:
                    if reconnected:
                        await self._restore_frame_state(record)
                    if record.backend == "native" and record.encoding == "terminal_ansi":
                        if await self._emit_native_history(record) is not None:
                            return
                    await self._relay_frames(record)
                    return
                except FrameProtocolError:
                    if not await self._reconnect(record):
                        await self.finalize_attachment(record.attachment_id, "proxy_frame_eof")
                        return
                    reconnected = True
        except FrameLagError:
            await self.finalize_attachment(record.attachment_id, "proxy_lag")
        except asyncio.CancelledError:
            return
        except Exception:
            logger.debug("proxy pump failed", exc_info=True)
            await self.finalize_attachment(record.attachment_id, "host_loss")

    async def _relay_frames(self, record: ProxyAttachment) -> None:
        while True:
            message = await record.frame.read_relay_message()
            mapped = _map_host_frame(
                message,
                record.terminal_id,
                record.attachment_id,
                record.encoding,
            )
            if mapped is None:
                kind = message.get("type") if isinstance(message, dict) else None
                if kind in {"error", "terminal_exited"}:
                    await self.finalize_attachment(record.attachment_id, "host_loss")
                    return
                continue
            if mapped.get("type") == "terminal_output":
                observer = getattr(self._owner, "terminal_turn_observer", None)
                output = mapped.get("data")
                if observer is not None and isinstance(output, str):
                    await observer.observe_output_async(record.terminal_id, output)
            try:
                seq = self._owner._leases().next_message_seq(record.attachment_id)
            except Exception:
                await self.finalize_attachment(record.attachment_id, "message_seq_overflow")
                return
            overflow = await self.emit_event(record.websocket, mapped, message_seq=seq)
            if overflow is not None or record.attachment_id not in self.attachments:
                return

    async def _reconnect(self, record: ProxyAttachment) -> bool:
        """Swap in a reopened host frame after an in-place host upgrade.

        An upgrade closes every host frame. While its window is open, or once
        the host reports a later generation, the relay waits for the window to
        close (bounded by its deadline) and reopens under the same attachment
        only when the host kept its epoch and moved to a later generation,
        which both a successful exec and a verified fallback do. False means
        the EOF stands and the caller finalizes as before.
        """
        host: Any = getattr(self._owner, "terminal_host_manager", None)
        upgrade = getattr(host, "upgrade", None)
        if record.reopen is None or upgrade is None:
            return False
        if not upgrade.is_open and not _generation_advanced(host, record):
            return False
        window = upgrade.window
        if window is not None:
            try:
                await asyncio.wait_for(
                    upgrade.wait_closed(), max(0.0, window.deadline - time.monotonic())
                )
            except TimeoutError:
                return False
        if host.host_epoch != record.host_epoch or not _generation_advanced(host, record):
            return False
        frame = await record.reopen()
        if frame is None:
            return False
        if self.attachments.get(record.attachment_id) is not record:
            # Finalized while the reopen was in flight; nothing owns the frame.
            await asyncio.shield(close_frame_quietly(frame))
            return False
        old, record.frame = record.frame, frame
        record.host_generation = host.host_generation
        await asyncio.shield(close_frame_quietly(old))
        return True

    async def _restore_frame_state(self, record: ProxyAttachment) -> None:
        """Give a reopened host frame what the attachment set on the old one.

        The viewport and scroll offset follow the same rules as their handlers;
        the theme is declared only where ``terminal_set_theme`` would declare it.
        """
        leases = self._owner._leases()
        lease = leases.get(record.attachment_id)
        if lease is None:
            return
        set_viewport = getattr(record.frame, "set_viewport", None)
        if lease.viewport is not None and callable(set_viewport):
            await set_viewport(*lease.viewport)
        set_scroll = getattr(record.frame, "set_scroll_offset", None)
        if lease.scroll_offset and record.backend == "native" and callable(set_scroll):
            await set_scroll(lease.scroll_offset)
        # A gclient pane is always writable and always declares; a web viewer
        # declares only while it holds the lease or nobody does.
        gclient = lease.viewer != "web"
        if gclient or leases.holder(record.terminal_id) in (None, record.attachment_id):
            await self._owner._declare_holder_theme(record.attachment_id)


def _generation_advanced(host: Any, record: ProxyAttachment) -> bool:
    current = getattr(host, "host_generation", None)
    return (
        isinstance(current, int)
        and isinstance(record.host_generation, int)
        and current > record.host_generation
    )


def _map_host_frame(
    message: dict[str, Any], terminal_id: str, attachment_id: str, encoding: str
) -> dict[str, Any] | None:
    kind = message.get("type")
    if kind == "attach_history":
        text = message.get("text")
        return {
            "type": "terminal_attach_history",
            "terminal_id": terminal_id,
            "attachment_id": attachment_id,
            "text": "" if not isinstance(text, str) else text,
            "truncated": bool(message.get("truncated")),
            "dropped_bytes": int(message.get("dropped_bytes") or 0),
            "total_bytes": int(message.get("total_bytes") or 0),
        }
    if kind in {"terminal", "frame"}:
        if encoding == "semantic_frame":
            raw = message.get("raw")
            if not isinstance(raw, bytes):
                return None
            return {
                "type": "terminal_frame",
                "terminal_id": terminal_id,
                "attachment_id": attachment_id,
                "encoding": "bincode-b64",
                "payload": base64.b64encode(raw).decode("ascii"),
            }
        raw = message.get("bytes")
        if isinstance(raw, bytes):
            data = raw.decode("utf-8", errors="replace")
        elif isinstance(raw, str):
            data = raw
        else:
            data = ""
        return {
            "type": "terminal_output",
            "terminal_id": terminal_id,
            "attachment_id": attachment_id,
            "data": data,
        }
    if kind == "scroll_offset_applied":
        return {
            "type": "terminal_scroll_offset_applied",
            "terminal_id": terminal_id,
            "attachment_id": attachment_id,
            "applied_rows": int(message.get("applied_rows") or 0),
            "max_rows": int(message.get("max_rows") or 0),
        }
    return None


def _settle_lifecycle(item: _Queued, error: Exception | None = None) -> None:
    completion = item.completion
    if completion is not None and not completion.done():
        if error is None:
            completion.set_result(None)
        else:
            completion.set_exception(error)
