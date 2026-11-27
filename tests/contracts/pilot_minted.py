"""A value the daemon minted and sent to a provider edge, resolved into a later send.

An http seed step's ``capture_edge`` names one edge host and maps JSON pointers into the body the
daemon sent that host to placeholders. The recorder declares those pointers to the edge before the
step is sent, waits up to ``MINTED_VALUE_CAP_SECONDS`` for the edge to hold a value at each one,
registers each value as a run value and binds it to its placeholder. A later seed step or the
case's own request then carries the value wherever it names the placeholder, and no case, capture
or log ever holds the value itself.
"""

from __future__ import annotations

from collections.abc import Sequence
from pathlib import Path
from typing import Protocol

# The shapes of capture_edge that both loaders admit or refuse.
VECTORS_PATH = Path(__file__).resolve().parent / "edge_capture_vectors.json"
# How long a seed step waits for the edge to hold every declared value before it is refused.
MINTED_VALUE_CAP_SECONDS = 5.0


class MintedValueEdge(Protocol):
    """An edge that keeps the values at declared pointers of the bodies one host receives.

    The values are kept apart from the arrival log, so no capture and no recording holds them.
    """

    def declare_fields(self, host: str, pointers: Sequence[str]) -> None: ...

    def field_values(self, host: str) -> dict[str, str]: ...
