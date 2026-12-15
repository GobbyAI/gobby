"""Verify the bytes behind incremental Codex hook evidence on the open descriptor."""

from __future__ import annotations

import hashlib
from dataclasses import dataclass
from typing import TYPE_CHECKING, BinaryIO

if TYPE_CHECKING:
    from _hashlib import HASH


TRANSCRIPT_READ_CHUNK_BYTES = 64 * 1024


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
