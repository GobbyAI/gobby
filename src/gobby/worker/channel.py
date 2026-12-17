"""The worker channel: the one inherited socket a Rust-mode gdaemon gives its Python worker.

A marked start carries four variables that only the Rust supervisor sets: the marker, the
channel descriptor (one end of a connected socket pair), the credential descriptor (a pipe
the supervisor fills and closes before spawn) and the fencing epoch of the lease gdaemon held
when it spawned the worker. ``take_worker_boot`` consumes them. The worker
then serves the facade over the socket with length-prefixed frames: a 4-byte big-endian length
and the payload. A frame whose length is over the limit is refused before its body is read.
"""

from __future__ import annotations

import asyncio
import contextlib
import logging
import os
import socket
import stat
import struct
from collections.abc import Awaitable, Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any

from gobby.start_refusal import StartRefusal
from gobby.storage.hub.write_fence import parse_epoch, take_launch_epoch

if TYPE_CHECKING:
    from gobby.runtime_grants.lease_view import RuntimeLeaseView

logger = logging.getLogger(__name__)

WORKER_MARKER_ENV = "GOBBY_WORKER_MARKER"
WORKER_CHANNEL_FD_ENV = "GOBBY_WORKER_CHANNEL_FD"
WORKER_CREDENTIAL_FD_ENV = "GOBBY_WORKER_CREDENTIAL_FD"

FRAME_PREFIX = struct.Struct(">I")
MAX_FRAME_BYTES = 16 * 1024 * 1024

# Descriptors 0 to 2 are the standard streams, so a channel never uses one of them.
_LOWEST_INHERITED_FD = 3
# A descriptor is a C int. os.fstat and os.fdopen raise OverflowError or TypeError, not
# OSError, for a larger value, so the parser refuses it before either call sees it.
_HIGHEST_INHERITED_FD = 2**31 - 1


class FrameError(Exception):
    """A frame the channel refuses. The channel closes after it."""


@dataclass(frozen=True)
class WorkerBoot:
    """The inherited channel descriptor, launch epoch and per-spawn credential of a marked start.

    The credential is left out of the repr, so a logged boot does not carry it.
    """

    channel_fd: int
    fencing_epoch: int
    credential: str = field(repr=False)


def take_worker_boot() -> WorkerBoot | None:
    """Consume the worker variables. Return None for an unmarked start, else the boot.

    All four variables leave the environment, on every start, so no child inherits them.
    The credential descriptor is read to end of stream and closed here. The channel
    descriptor stays open for ``serve_worker``. A marked start without a valid launch epoch
    is refused: it could not fence its own writes.
    """
    marker = os.environ.pop(WORKER_MARKER_ENV, None)
    channel_text = os.environ.pop(WORKER_CHANNEL_FD_ENV, None)
    credential_text = os.environ.pop(WORKER_CREDENTIAL_FD_ENV, None)
    epoch_text = take_launch_epoch()
    if marker is None:
        return None
    if marker != "1":
        raise StartRefusal(f"{WORKER_MARKER_ENV} must be 1 when it is set")
    if os.name == "nt":
        raise StartRefusal("worker channel needs unix descriptors")
    channel_fd = _inherited_descriptor(WORKER_CHANNEL_FD_ENV, channel_text)
    credential_fd = _inherited_descriptor(WORKER_CREDENTIAL_FD_ENV, credential_text)
    credential = _read_credential(credential_fd)
    _require_open_socket(channel_fd)
    try:
        fencing_epoch = parse_epoch(epoch_text)
    except ValueError as exc:
        raise StartRefusal(str(exc)) from exc
    return WorkerBoot(channel_fd=channel_fd, fencing_epoch=fencing_epoch, credential=credential)


def _inherited_descriptor(name: str, text: str | None) -> int:
    """The descriptor a variable names: an inherited descriptor above stderr, in C int range."""
    try:
        fd = int(text or "")
    except ValueError:
        fd = -1
    if not _LOWEST_INHERITED_FD <= fd <= _HIGHEST_INHERITED_FD:
        raise StartRefusal(f"{name} must name an inherited descriptor above stderr")
    return fd


def _require_open_socket(fd: int) -> None:
    """Refuse a channel descriptor that is closed or is not a socket, before anything uses it."""
    try:
        mode = os.fstat(fd).st_mode
    except OSError as exc:
        raise StartRefusal(f"{WORKER_CHANNEL_FD_ENV} names a descriptor that is not open") from exc
    if not stat.S_ISSOCK(mode):
        raise StartRefusal(f"{WORKER_CHANNEL_FD_ENV} names a descriptor that is not a socket")


def _read_credential(fd: int) -> str:
    """Read the credential to end of stream from its own descriptor, then close it."""
    try:
        with os.fdopen(fd, "rb") as pipe:
            payload = pipe.read()
    except OSError as exc:
        raise StartRefusal(
            f"{WORKER_CREDENTIAL_FD_ENV} names a descriptor that cannot be read"
        ) from exc
    try:
        return payload.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise StartRefusal(f"{WORKER_CREDENTIAL_FD_ENV} does not carry UTF-8 text") from exc


async def read_frame(reader: asyncio.StreamReader, limit: int) -> bytes | None:
    """Read one frame. None means the peer closed before a whole prefix or body arrived.

    A length prefix over ``limit`` raises FrameError before any body byte is read.
    """
    try:
        prefix = await reader.readexactly(FRAME_PREFIX.size)
    except asyncio.IncompleteReadError:
        return None
    (size,) = FRAME_PREFIX.unpack(prefix)
    if size > limit:
        raise FrameError(f"frame of {size} bytes is over the {limit}-byte limit")
    try:
        return await reader.readexactly(size)
    except asyncio.IncompleteReadError:
        return None


def encode_frame(payload: bytes) -> bytes:
    """Prefix a payload with its big-endian length."""
    if len(payload) > MAX_FRAME_BYTES:
        raise FrameError(f"reply of {len(payload)} bytes is over the {MAX_FRAME_BYTES}-byte limit")
    return FRAME_PREFIX.pack(len(payload)) + payload


async def serve_worker(
    boot: WorkerBoot,
    *,
    config_path: Path | None = None,
    verbose: bool = False,
    lease: RuntimeLeaseView | None = None,
) -> None:
    """Serve the worker facade over the channel until the peer closes it or breaks framing.

    The facade's phases run the real GobbyRunner.create with ``config_path`` and ``verbose``.
    Each request frame gets exactly one reply frame, except the frame a stop abandons. At READY
    ``lease`` becomes the runner's daemon lease and its runtime grants and front-door secret are
    bound, as Python mode binds them after create; then the stop is armed
    (``gobby.worker.stop``). Once it is stopping, a frame gets
    ``worker_unusable``, and the stop closes the channel when Python's shutdown has run. Once
    armed, a channel that ends with no stop requested runs that same stop. The channel is
    closed on return.
    """
    # Imported here so that a start which takes no worker boot never loads the facade chain.
    from gobby.worker import stop
    from gobby.worker.facade import WorkerFacade
    from gobby.worker.gate import clear_in_worker, mark_in_worker

    # Set before the facade runs any create phase, so create-time starters read it.
    mark_in_worker()
    try:
        reader, writer = await asyncio.open_connection(sock=socket.socket(fileno=boot.channel_fd))
        serving = _Serving(writer, lease)

        def on_ready(runner: object) -> None:
            serving.arm(runner)
            http_server = getattr(runner, "http_server", None)
            if http_server is not None:
                http_server.app.state.worker_mcp_policy = facade.mcp_policy

        facade = WorkerFacade(
            credential=boot.credential,
            config_path=config_path,
            verbose=verbose,
            on_ready=on_ready,
        )
        # Whether serving ended on its own rather than by a cancel; see stop.settle_stop.
        channel_ended = False
        try:
            while (request := await read_frame(reader, MAX_FRAME_BYTES)) is not None:
                await serving.serve_frame(facade.handle, request)
            channel_ended = True
        except (FrameError, ConnectionError) as exc:
            logger.warning("worker channel closed: %s", exc)
            channel_ended = True
        except asyncio.CancelledError:
            # The stop cancels an abandoned frame when it closes the channel; that cancel ends
            # serving. Any other cancel stays a cancel.
            current = asyncio.current_task()
            if not serving.closing or current is None:
                raise
            current.uncancel()
        finally:
            if serving.runner is not None:
                await stop.settle_stop(serving.runner, channel_ended=channel_ended)
            writer.close()
            with contextlib.suppress(OSError):
                await writer.wait_closed()
    finally:
        clear_in_worker()


class _Serving:
    """The serve loop's side of the stop: the frame lock, the armed runner and the close."""

    def __init__(self, writer: asyncio.StreamWriter, lease: RuntimeLeaseView | None) -> None:
        self._writer = writer
        self._lease = lease
        self._task = asyncio.current_task()
        self.frame_lock = asyncio.Lock()
        self.runner: object | None = None
        self.closing = False
        self._in_frame = False

    def arm(self, runner: object) -> None:
        """The facade's READY callback: bind the lease's runtime grants, then arm the stop."""
        from gobby.worker import stop

        if self._lease is not None:
            from gobby.runner_init.servers import _bind_runtime_grants

            target: Any = runner
            target.daemon_lease = self._lease
            _bind_runtime_grants(target.http_server, target)
        stop.arm_stop(runner, self.frame_lock, self.close)
        self.runner = runner

    def close(self) -> None:
        """Close the channel for the stop, cancelling the frame in flight if there is one."""
        self.closing = True
        self._writer.close()
        if self._in_frame and self._task is not None:
            self._task.cancel()

    async def serve_frame(
        self, handle: Callable[[bytes], Awaitable[bytes]], request: bytes
    ) -> None:
        """Answer one frame under the frame lock, or refuse it once the stop has begun."""
        if self._stopping():
            await self._write(_unusable_reply(request))
            return
        async with self.frame_lock:
            if self._stopping():
                await self._write(_unusable_reply(request))
                return
            self._in_frame = True
            try:
                reply = await handle(request)
            finally:
                self._in_frame = False
            if self._abandoned():
                return
            await self._write(reply)

    def _stopping(self) -> bool:
        from gobby.worker import stop

        return self.runner is not None and stop.is_stopping(self.runner)

    def _abandoned(self) -> bool:
        from gobby.worker import stop

        return self.runner is not None and stop.frame_abandoned(self.runner)

    async def _write(self, reply: bytes) -> None:
        if self.closing:
            return
        self._writer.write(encode_frame(reply))
        await self._writer.drain()


def _unusable_reply(raw: bytes) -> bytes:
    """The ``worker_unusable`` reply for a frame that arrives once the stop has begun."""
    from gobby.worker.encode import UnencodableValue
    from gobby.worker.protocol import ErrorCode, ProtocolError, decode_request, encode_response

    try:
        request = decode_request(raw)
    except ProtocolError as exc:
        generation, operation_id = exc.generation, exc.operation_id
    else:
        generation, operation_id = request.generation, request.operation_id
    refusal = ProtocolError(
        ErrorCode.WORKER_UNUSABLE, generation=generation, operation_id=operation_id
    )
    try:
        return encode_response(refusal.to_response())
    except UnencodableValue:
        # An echoed operation id that UTF-8 cannot write is dropped, as the facade drops it.
        refusal.operation_id = None
        return encode_response(refusal.to_response())
