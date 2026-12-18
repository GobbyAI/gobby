"""The optional ``codesign_identity`` key of bootstrap.yaml, read for macOS promotion signing.

Unset, null or a missing file means ad-hoc signing. Any other refusal fails closed with a fixed
kind, and no message, log line, repr or exception ever carries the identity or the file's bytes.
"""

from __future__ import annotations

import os
from dataclasses import dataclass
from pathlib import Path
from typing import Final, Literal

RefusalKind = Literal[
    "not_string", "empty", "control_character", "leading_dash", "too_long", "unreadable"
]

KEY: Final = "codesign_identity"
MAX_IDENTITY_CHARS: Final = 256
# The 64 KiB promotion-input bound, equal to Rust `installed_set::OUTPUT_LIMIT`; security requires
# it for the bootstrap.yaml read. It lives here because bin_set_coherence imports this reader, so
# the reverse import would cycle. Change both together.
PROMOTION_INPUT_LIMIT: Final = 64 * 1024


class CodesignIdentityError(ValueError):
    """bootstrap.yaml's codesign_identity was refused; ``kind`` is the fixed reason."""

    def __init__(self, kind: RefusalKind) -> None:
        self.kind: RefusalKind = kind
        super().__init__(f"bootstrap.yaml {KEY} refused: {kind}")


@dataclass(frozen=True, slots=True)
class CodesignIdentity:
    """A validated signing identity. Its repr never shows the value."""

    value: str

    def __repr__(self) -> str:
        return "CodesignIdentity(<redacted>)"

    __str__ = __repr__


def read_codesign_identity(path: Path) -> CodesignIdentity | None:
    """Return the configured identity, or None for ad-hoc signing."""
    # RED stub. GREEN reads through this module's `os`, the seam the owner tests patch.
    raise NotImplementedError(f"RED: #26814 ({os.name})")


def resolve_codesign_identity() -> CodesignIdentity | None:
    """Read the identity once from the resolved bootstrap.yaml on macOS; None elsewhere."""
    raise NotImplementedError("RED: #26814")
