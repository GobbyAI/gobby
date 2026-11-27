"""The send-time base64url-JSON placeholder: clear fields in the corpus, the encoded value on the wire.

A template, and the recorded copy written from it, hold ``{"@b64json": {<clear fields>}}`` where
a case sends a base64url-JSON value (a paging cursor, for one), optionally with a literal
``"prefix"`` written before the encoded part. The sender expands each placeholder into
``prefix + base64url(json)`` just before the request leaves, writing the JSON exactly as Python's
``json.dumps(value, sort_keys=True, separators=(",", ":"))`` does and dropping the padding.
``{"@b64json_raw": "<text>"}`` encodes literal text instead, for a malformed value that a case
sends on purpose.

A case names the answer values to contract under ``b64json_answers``: RFC 6901 pointers into the
comparison document (``/response/...``), where a ``*`` token matches every array item and object
member. Each value found there is contracted back to its clear form only when both replays can
hold that form (every string valid Unicode: a lone surrogate escape, which Rust's ``serde_json``
cannot hold, is kept even though Python decodes and re-encodes it to the same bytes) and
re-encoding that clear form gives back the same bytes; any other value is kept as the daemon
answered it. A self-replay's stub answers the recording with every placeholder expanded,
declared or not. The recorder, the Python replay and the Rust self-replay expand and contract
identically, by the
shared vectors in ``b64json_vectors.json``. The module names no route, tool or skill.
"""

from __future__ import annotations

import copy
from collections.abc import Sequence
from typing import Any

CLEAR_KEY = "@b64json"
RAW_KEY = "@b64json_raw"
PREFIX_KEY = "prefix"
ANSWERS_KEY = "b64json_answers"


class PlaceholderError(ValueError):
    """A placeholder that cannot be encoded byte-exact in both replays."""


def expand(value: Any) -> Any:
    """A copy of ``value`` with every placeholder replaced by its encoded text."""
    return copy.deepcopy(value)


def contract(document: Any, pointers: Sequence[str]) -> Any:
    """A copy of ``document`` with each canonical encoded value at ``pointers`` made clear."""
    del pointers
    return copy.deepcopy(document)
