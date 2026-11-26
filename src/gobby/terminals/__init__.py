"""TerminalRuntime registry and public contract surface.

The public names resolve on first access. Importing a light submodule such as
``gobby.terminals.foreground`` therefore does not load the runtime and storage
layers, which the stdio bridge must not import at startup.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from gobby.terminals.runtime import (
        TerminalRuntime,
        TerminalRuntimeRegistry,
        UnregisteredBackendError,
    )

__all__ = [
    "TerminalRuntime",
    "TerminalRuntimeRegistry",
    "UnregisteredBackendError",
]


def __getattr__(name: str) -> object:
    if name in __all__:
        from gobby.terminals import runtime

        return getattr(runtime, name)
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
