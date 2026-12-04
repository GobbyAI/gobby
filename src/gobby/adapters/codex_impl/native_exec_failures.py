"""Read authoritative terminal wrapper failures without deriving shell outcomes."""

import hashlib
import json
import os
import re
from dataclasses import dataclass, field
from functools import lru_cache
from pathlib import Path
from threading import Lock

from gobby.adapters.codex_impl.cell_shell_reach import static_code
from gobby.adapters.codex_impl.rollout_prefix import RolloutPrefix
from gobby.sessions.transcript_index_sidecar import INDEX_CACHE_MAX_ENTRIES

_FAILED_HEADER = re.compile(r"Script failed\nWall time \d+(?:\.\d+)? seconds\nOutput:\n")
_SIMPLE_CELL = re.compile(
    r"\s*text\(\s*await\s+tools\.exec_command\(\s*\{[^{}()]*\}\s*\)\s*\)\s*;?\s*"
)


def is_simple_native_exec_cell(arguments: object) -> bool:
    """Forbid JavaScript that can throw after a successful background launch.

    Literal argument validation belongs to the caller. This additional shape proof
    permits only a direct awaited result print.
    """
    if not isinstance(arguments, str) or (code := static_code(arguments)) is None:
        return False
    return _SIMPLE_CELL.fullmatch(code) is not None


def _startup_failure(output: object) -> bool:
    if not isinstance(output, list) or len(output) != 2:
        return False
    header, error = output
    if not isinstance(header, dict) or not isinstance(error, dict):
        return False
    text, detail = header.get("text"), error.get("text")
    return (
        header.get("type") == error.get("type") == "input_text"
        and isinstance(text, str)
        and _FAILED_HEADER.fullmatch(text) is not None
        and isinstance(detail, str)
        and detail.startswith("Script error:\nexec_command failed: CreateProcess")
    )


@dataclass
class _FailurePrefix(RolloutPrefix):
    receipts: dict[str, bool] = field(default_factory=dict)

    def observe(self, row: object) -> None:
        if not isinstance(row, dict) or row.get("type") != "response_item":
            return
        payload = row.get("payload")
        if not isinstance(payload, dict) or payload.get("type") != "custom_tool_call_output":
            return
        call_id = payload.get("call_id")
        if isinstance(call_id, str):
            # Any second output permanently invalidates this candidate, even a second failure.
            self.receipts[call_id] = call_id not in self.receipts and _startup_failure(
                payload.get("output")
            )


@dataclass
class _FailureReader:
    lock: Lock = field(default_factory=Lock)
    prefix: _FailurePrefix | None = None


@lru_cache(maxsize=INDEX_CACHE_MAX_ENTRIES)
def _failure_reader(transcript_path: str) -> _FailureReader:
    return _FailureReader()


def failed_native_outer_calls(transcript_path: str, candidates: set[str]) -> frozenset[str]:
    """Require a unique terminal failure over the complete, verified provider history."""
    if not candidates:
        return frozenset()
    reader = _failure_reader(transcript_path)
    try:
        with reader.lock, Path(transcript_path).open("rb") as transcript:
            before = os.fstat(transcript.fileno())
            prefix = reader.prefix or _FailurePrefix()
            reader.prefix = None
            digest = prefix.verified_hash(transcript)
            if digest is None:
                prefix = _FailurePrefix()
                digest = hashlib.sha256()
            while prefix.size < before.st_size:
                line = transcript.readline(before.st_size - prefix.size)
                if not line.endswith(b"\n"):
                    # Retain only complete records. The unfinished tail cannot prove a failure.
                    prefix.digest = digest.digest()
                    reader.prefix = prefix
                    return frozenset()
                prefix.observe(json.loads(line.decode("utf-8")))
                digest.update(line)
                prefix.size += len(line)
            prefix.digest = digest.digest()
            reader.prefix = prefix
            after = os.stat(transcript_path)
            if (
                not os.path.samestat(before, after)
                or before.st_ctime_ns != after.st_ctime_ns
                or before.st_size != after.st_size
            ):
                return frozenset()
            return frozenset(call_id for call_id in candidates if prefix.receipts.get(call_id))
    except (OSError, UnicodeError, ValueError, RecursionError):
        return frozenset()
