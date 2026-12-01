"""A value the daemon minted and sent to a provider edge, resolved into a later send.

An http seed step's ``capture_edge`` names one edge host and maps JSON pointers into the body the
daemon sent that host to placeholders. The recorder declares those pointers to the edge before the
step is sent, waits up to ``MINTED_VALUE_CAP_SECONDS`` for the edge to hold a value at each one,
registers each value as a run value and binds it to its placeholder. A later seed step or the
case's own request then carries the value wherever it names the placeholder, and no case, capture
or log ever holds the value itself.

A declaration replaces the host's earlier one and drops the values kept for it, so a later step
never reads an earlier step's value. The first body that carries a string at a declared pointer
fixes that pointer's value; a later body does not change it.
"""

from __future__ import annotations

import re
from collections.abc import Sequence
from pathlib import Path
from typing import Any, Protocol, runtime_checkable

# The shapes of capture_edge that both loaders admit or refuse.
VECTORS_PATH = Path(__file__).resolve().parent / "edge_capture_vectors.json"
# How long a seed step waits for the edge to hold every declared value before it is refused.
MINTED_VALUE_CAP_SECONDS = 5.0
# How often a waiting seed step reads the edge's kept values again.
MINTED_VALUE_POLL_SECONDS = 0.02
# The keys a capture_edge carries, every one required.
CAPTURE_EDGE_KEYS = frozenset({"host", "fields"})
# The placeholder pattern capture_header uses as well.
_PLACEHOLDER = re.compile(r"@[a-z][a-z0-9_]*@")


@runtime_checkable
class MintedValueEdge(Protocol):
    """An edge that keeps the values at declared pointers of the bodies one host receives.

    The values are kept apart from the arrival log, so no capture and no recording holds them.
    """

    def declare_fields(self, host: str, pointers: Sequence[str]) -> None: ...

    def field_values(self, host: str) -> dict[str, str]: ...


def capture_edge_admitted(capture: Any) -> bool:
    """Whether ``capture`` is a capture_edge shape: one host and pointers to placeholders.

    The host is a non-empty string, and ``fields`` is a non-empty mapping from JSON pointers (each
    starting with ``/``) to distinct ``@placeholder@`` names. No other key is allowed.
    """
    if not isinstance(capture, dict) or set(capture) != CAPTURE_EDGE_KEYS:
        return False
    host, fields = capture["host"], capture["fields"]
    if not isinstance(host, str) or not host or not isinstance(fields, dict) or not fields:
        return False
    placeholders = list(fields.values())
    return (
        all(isinstance(pointer, str) and pointer.startswith("/") for pointer in fields)
        and all(isinstance(name, str) and _PLACEHOLDER.fullmatch(name) for name in placeholders)
        and len(set(placeholders)) == len(placeholders)
    )
