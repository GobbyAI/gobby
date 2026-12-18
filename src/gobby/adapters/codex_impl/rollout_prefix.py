"""Verify the bytes behind incremental Codex hook evidence on the open descriptor."""

from __future__ import annotations

import hashlib
from dataclasses import dataclass
from typing import TYPE_CHECKING, BinaryIO

if TYPE_CHECKING:
    from _hashlib import HASH


TRANSCRIPT_READ_CHUNK_BYTES = 64 * 1024

# Rollouts whose verified prefix each hook reader keeps. Every Codex session has its own
# rollout, and an evicted one is parsed again from its first byte (seconds for a few hundred
# MB). On 2026-12-17 one host had 35 rollouts active within ten minutes and 49 within a day.
# The bound must cover that. Memory scales with tool calls, not file size: a 432 MB rollout
# kept about 2 MB of failure receipts and 0.1 MB of shell-proof state, so 64 rollouts that
# size would hold about 135 MB.
ROLLOUT_READER_MAX_ENTRIES = 64


@dataclass
class RolloutPrefix:
    size: int = 0
    digest: bytes = b""

    def verified_hash(self, stream: BinaryIO) -> HASH | None:
        """Leave the stream after the verified prefix or at the start on a mismatch."""
        digest = hashlib.sha256()
        remaining = self.size
        while remaining and (chunk := stream.read(min(remaining, TRANSCRIPT_READ_CHUNK_BYTES))):
            digest.update(chunk)
            remaining -= len(chunk)
        if self.size and (remaining or digest.digest() != self.digest):
            stream.seek(0)
            return None
        return digest
