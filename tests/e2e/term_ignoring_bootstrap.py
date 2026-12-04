"""Fixture-only bootstrap: the genuine runner with SIGTERM ignored.

gdaemon's Python-mode drain test needs a worker that only its SIGKILL ends. Every SIGTERM
disposition the runner or its server installs here becomes ``SIG_IGN``, through
``signal.signal`` and the event loop's ``add_signal_handler`` alike, and the readiness
bootstrap then runs the runner as it does for every full-daemon start.
"""

from __future__ import annotations

import asyncio
import runpy
import signal
from collections.abc import Callable
from pathlib import Path
from types import FrameType
from unittest.mock import patch

type Handler = Callable[[int, FrameType | None], object] | int | signal.Handlers | None

_install = signal.signal
_Loop = asyncio.unix_events._UnixSelectorEventLoop
_add_handler = _Loop.add_signal_handler


def _signal(signalnum: int, handler: Handler) -> Handler:
    return _install(signalnum, signal.SIG_IGN if signalnum == signal.SIGTERM else handler)


def _loop_handler(
    loop: asyncio.unix_events._UnixSelectorEventLoop,
    sig: int,
    callback: Callable[..., object],
    *args: object,
) -> None:
    if sig == signal.SIGTERM:
        _install(signal.SIGTERM, signal.SIG_IGN)
        return
    _add_handler(loop, sig, callback, *args)


def main() -> None:
    _install(signal.SIGTERM, signal.SIG_IGN)
    with (
        patch("signal.signal", _signal),
        patch.object(_Loop, "add_signal_handler", _loop_handler),
    ):
        runpy.run_path(str(Path(__file__).with_name("readiness_bootstrap.py")), run_name="__main__")


if __name__ == "__main__":
    main()
