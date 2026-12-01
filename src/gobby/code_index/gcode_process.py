"""Bounded teardown and output capture for owned gcode subprocesses."""

from __future__ import annotations

import asyncio
import os
import signal
import sys
from contextlib import suppress

from gobby.utils import spawn

_TIMEOUT_OUTPUT_LIMIT_BYTES = 4096
_PROCESS_CLEANUP_TIMEOUT_SECONDS = 1.0


class GcodeGatewayError(RuntimeError):
    """Base error for gcode graph gateway failures."""


def bounded_timeout_output(data: bytes, *, suffix: bytes = b"") -> bytes:
    """Keep the newest subprocess evidence within the timeout diagnostic budget."""
    combined = data.rstrip() + suffix
    if len(combined) <= _TIMEOUT_OUTPUT_LIMIT_BYTES:
        return combined

    omitted = len(combined) - _TIMEOUT_OUTPUT_LIMIT_BYTES
    marker = f"[... {omitted} earlier bytes omitted ...]\n".encode()
    tail_size = _TIMEOUT_OUTPUT_LIMIT_BYTES - len(marker)
    return marker + combined[-tail_size:]


async def kill_collect_and_reap(
    proc: spawn.SessionProcess,
    communication: asyncio.Task[tuple[bytes, bytes]],
    *,
    collect_output: bool,
) -> tuple[bytes, bytes]:
    """Kill an owned process group and settle its pipes and leader under bounds."""

    async def cleanup() -> tuple[bytes, bytes]:
        pid = getattr(proc, "pid", None)
        if sys.platform != "win32" and isinstance(pid, int):
            try:
                os.killpg(pid, signal.SIGKILL)
            except ProcessLookupError:
                if proc.returncode is None:
                    with suppress(ProcessLookupError):
                        proc.kill()
        else:
            with suppress(ProcessLookupError):
                proc.kill()

        stdout, stderr = b"", b""
        try:
            if collect_output:
                done, _ = await asyncio.wait(
                    {communication},
                    timeout=_PROCESS_CLEANUP_TIMEOUT_SECONDS,
                )
                if not done:
                    communication.cancel()
            else:
                communication.cancel()

            if not communication.done():
                done, _ = await asyncio.wait(
                    {communication},
                    timeout=_PROCESS_CLEANUP_TIMEOUT_SECONDS,
                )
                if not done:
                    raise GcodeGatewayError("gcode output collection did not stop after kill")
            try:
                collected = communication.result()
            except asyncio.CancelledError:
                pass
            else:
                if collect_output:
                    stdout, stderr = collected
        finally:
            try:
                await asyncio.wait_for(
                    proc.wait(),
                    timeout=_PROCESS_CLEANUP_TIMEOUT_SECONDS,
                )
            except TimeoutError as exc:
                raise GcodeGatewayError("gcode subprocess did not reap after kill") from exc
        return stdout, stderr

    cleanup_task = asyncio.create_task(cleanup())
    cancellation: asyncio.CancelledError | None = None
    while not cleanup_task.done():
        try:
            await asyncio.shield(cleanup_task)
        except asyncio.CancelledError as exc:
            cancellation = cancellation or exc

    result: tuple[bytes, bytes] | None = None
    cleanup_error: BaseException | None = None
    try:
        result = cleanup_task.result()
    except BaseException as exc:
        cleanup_error = exc
    if cancellation is not None:
        raise cancellation
    if cleanup_error is not None:
        raise cleanup_error
    assert result is not None
    return result
