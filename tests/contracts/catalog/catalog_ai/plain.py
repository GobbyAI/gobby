"""Shared helpers for the catalog_ai replay targets: plain JSON answers and named failures."""

from __future__ import annotations

import json
from collections.abc import Mapping
from datetime import datetime
from typing import Any

from tests.contracts.catalog.corpus import jsonable

# Exception types a case may name for a scripted source failure.
FAILURES: dict[str, type[Exception]] = {
    "FileNotFoundError": FileNotFoundError,
    "OSError": OSError,
    "RuntimeError": RuntimeError,
    "TimeoutError": TimeoutError,
    "ValueError": ValueError,
}


def plain(value: Any) -> Any:
    """``value`` as the JSON a committed case holds (tuples as lists, enums as text)."""
    return json.loads(json.dumps(jsonable(value)))


def instant(text: str) -> datetime:
    """The aware instant an ISO 8601 text names."""
    parsed = datetime.fromisoformat(text)
    if parsed.tzinfo is None:
        raise ValueError(f"instant {text!r} names no zone")
    return parsed


def failure(spec: Mapping[str, str]) -> Exception:
    """The exception a ``{"type", "message"}`` case entry names."""
    return FAILURES[spec["type"]](spec["message"])


def raised(error: BaseException) -> dict[str, Any]:
    """A raised error as plain JSON: its type, message and any source key or code it carries."""
    answer: dict[str, Any] = {"type": type(error).__name__, "message": str(error)}
    for attribute in ("source_key", "code"):
        value = getattr(error, attribute, None)
        if isinstance(value, str):
            answer[attribute] = value
    return answer
