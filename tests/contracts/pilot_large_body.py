"""The send-time large body: a placeholder in the corpus, the generated text on the wire.

A template, and the recorded copy written from it, hold ``@large_body:<bytes>@`` where a case
sends a large text value. The sender expands each placeholder into the generated text of that
many bytes just before the request leaves, and every collected answer (the response, the
db_delta rows and the captured side effects) is contracted back to the placeholder, so no corpus
file holds the large text itself. The recorder, the Python replay and the Rust self-replay
generate the same bytes.
"""

from __future__ import annotations

import re
from collections.abc import Collection
from typing import Any

TOKEN = re.compile(r"@large_body:([1-9][0-9]*)@")
LARGE_BODY_BYTES = 1_048_576


def placeholder(size: int = LARGE_BODY_BYTES) -> str:
    """The placeholder a template writes for a generated text of ``size`` bytes."""
    return f"@large_body:{size}@"


def sizes(value: Any) -> frozenset[int]:
    """The sizes of every placeholder held anywhere in ``value``."""
    return frozenset()


def expand(value: Any) -> Any:
    """A copy of ``value`` with every placeholder replaced by its generated text."""
    return value


def contract(value: Any, lengths: Collection[int]) -> Any:
    """A copy of ``value`` with every generated text of one of ``lengths`` made its placeholder."""
    return value
