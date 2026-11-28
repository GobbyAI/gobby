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
answered it. The encoded part of an answer is its longest trailing run of base64url characters
and the prefix is the text before it, so a prefix must be empty or end outside that alphabet.
A self-replay's stub answers the recording with every placeholder expanded, declared or not. The
recorder, the Python replay and the Rust self-replay expand and contract identically, by the
shared vectors in ``b64json_vectors.json``. The module names no route, tool or skill.
"""

from __future__ import annotations

import base64
import binascii
import copy
import json
import re
from collections.abc import Mapping, Sequence
from typing import Any

CLEAR_KEY = "@b64json"
RAW_KEY = "@b64json_raw"
PREFIX_KEY = "prefix"
ANSWERS_KEY = "b64json_answers"
ANSWER_ROOT = "/response"

_ENCODED_TAIL = re.compile(r"[A-Za-z0-9_-]*\Z")
_ALPHABET = frozenset("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_")
_PLACEHOLDER_KEYS = (
    frozenset({CLEAR_KEY}),
    frozenset({CLEAR_KEY, PREFIX_KEY}),
    frozenset({RAW_KEY}),
    frozenset({RAW_KEY, PREFIX_KEY}),
)
# The integers both replays hold exactly: serde_json's i64 and u64.
_INT_MIN = -(2**63)
_INT_MAX = 2**64 - 1


class PlaceholderError(ValueError):
    """A placeholder that cannot be encoded byte-exact in both replays."""


def _has_surrogate(text: str) -> bool:
    return any(0xD800 <= ord(char) <= 0xDFFF for char in text)


def _holdable(value: Any) -> str | None:
    """Why both replays cannot hold ``value`` byte-exact, or None when they can."""
    if value is None or isinstance(value, bool):
        return None
    if isinstance(value, int):
        return None if _INT_MIN <= value <= _INT_MAX else f"the integer {value} is out of range"
    if isinstance(value, float):
        return f"the float {value!r} has no byte-exact form"
    if isinstance(value, str):
        return "a string holds a lone surrogate" if _has_surrogate(value) else None
    if isinstance(value, list):
        return next((found for item in value if (found := _holdable(item)) is not None), None)
    if isinstance(value, dict):
        for key, item in value.items():
            if not isinstance(key, str) or _has_surrogate(key):
                return "a key is not valid text"
            if (found := _holdable(item)) is not None:
                return found
        return None
    return f"a {type(value).__name__} is not JSON"


def _canonical(clear: Mapping[str, Any]) -> bytes:
    return json.dumps(clear, sort_keys=True, separators=(",", ":")).encode("ascii")


def _b64(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode("ascii").rstrip("=")


def _prefix(placeholder: Mapping[str, Any]) -> str:
    prefix = placeholder.get(PREFIX_KEY, "")
    if not isinstance(prefix, str) or _has_surrogate(prefix):
        raise PlaceholderError("a placeholder prefix must be text")
    if prefix and prefix[-1] in _ALPHABET:
        raise PlaceholderError(f"the prefix {prefix!r} must end outside the base64url alphabet")
    return prefix


def _encoded(placeholder: Mapping[str, Any]) -> str:
    prefix = _prefix(placeholder)
    if RAW_KEY in placeholder:
        raw = placeholder[RAW_KEY]
        if not isinstance(raw, str) or _has_surrogate(raw):
            raise PlaceholderError("a raw placeholder must be text")
        return prefix + _b64(raw.encode("utf-8"))
    clear = placeholder[CLEAR_KEY]
    if not isinstance(clear, dict):
        raise PlaceholderError("the clear form must be an object")
    problem = _holdable(clear)
    if problem is not None:
        raise PlaceholderError(problem)
    return prefix + _b64(_canonical(clear))


def expand(value: Any) -> Any:
    """A copy of ``value`` with every placeholder replaced by its encoded text."""
    if isinstance(value, Mapping):
        if frozenset(value) in _PLACEHOLDER_KEYS:
            return _encoded(value)
        return {key: expand(item) for key, item in value.items()}
    if isinstance(value, list | tuple):
        return [expand(item) for item in value]
    return value


def _clear_form(text: str) -> dict[str, Any] | None:
    """The placeholder ``text`` is the canonical encoding of, or None when it is no such value."""
    tail = _ENCODED_TAIL.search(text)
    if tail is None:
        return None
    prefix, encoded = text[: tail.start()], tail.group()
    if not encoded or len(encoded) % 4 == 1:
        return None
    try:
        decoded = base64.urlsafe_b64decode(encoded + "=" * (-len(encoded) % 4)).decode("utf-8")
        clear = json.loads(decoded)
    except (binascii.Error, UnicodeDecodeError, ValueError):
        return None
    if not isinstance(clear, dict) or _holdable(clear) is not None:
        return None
    if prefix + _b64(_canonical(clear)) != text:
        return None
    return {CLEAR_KEY: clear, PREFIX_KEY: prefix} if prefix else {CLEAR_KEY: clear}


def _contract_at(node: Any, tokens: Sequence[str]) -> Any:
    if not tokens:
        found = _clear_form(node) if isinstance(node, str) else None
        return node if found is None else found
    token, rest = tokens[0], tokens[1:]
    if isinstance(node, dict):
        if token == "*":
            return {key: _contract_at(item, rest) for key, item in node.items()}
        return {**node, token: _contract_at(node[token], rest)} if token in node else node
    if isinstance(node, list):
        if token == "*":
            return [_contract_at(item, rest) for item in node]
        if token.isascii() and token.isdigit() and (token == "0" or token[0] != "0"):
            index = int(token)
            if index < len(node):
                return [*node[:index], _contract_at(node[index], rest), *node[index + 1 :]]
    return node


def _tokens(pointer: str) -> list[str]:
    return [token.replace("~1", "/").replace("~0", "~") for token in pointer.split("/")[1:]]


def contract(document: Any, pointers: Sequence[str]) -> Any:
    """A copy of ``document`` with each canonical encoded value at ``pointers`` made clear."""
    found = copy.deepcopy(document)
    for pointer in pointers:
        found = _contract_at(found, _tokens(pointer))
    return found


def answers_problem(declared: Any) -> str | None:
    """Why a case's ``b64json_answers`` declaration is malformed, or None when it is sound."""
    if not isinstance(declared, list) or not declared:
        return f"{ANSWERS_KEY} must be a non-empty list of JSON pointers"
    for pointer in declared:
        if not isinstance(pointer, str):
            return f"{ANSWERS_KEY} must be a non-empty list of JSON pointers"
        if pointer != ANSWER_ROOT and not pointer.startswith(ANSWER_ROOT + "/"):
            return f"{ANSWERS_KEY} pointer {pointer!r} must point into {ANSWER_ROOT}"
    return None


def contract_answer(case: Mapping[str, Any], raw: Any) -> Any:
    """``raw``, a collected answer, with the answers the case declares contracted to clear form."""
    pointers = case.get(ANSWERS_KEY)
    if not pointers:
        return raw
    return contract({"response": raw}, pointers)["response"]
