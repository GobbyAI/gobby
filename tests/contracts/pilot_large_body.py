"""The send-time large body: a placeholder in the corpus, the generated text on the wire.

A template, and the recorded copy written from it, hold ``@large_body:<bytes>@`` where a case
sends a large text value. The sender expands each placeholder into the generated text of that
many bytes just before the request leaves, and every collected answer (the response, the
db_delta rows and the captured side effects) is contracted back to the placeholder, so no corpus
file holds the large text itself. The recorder, the Python replay and the Rust self-replay
generate the same bytes.

The generated text repeats one ASCII unit and is cut to the size, so its byte length and its
character length agree. Contraction replaces exact copies only, inside any text (a JSON-encoded
frame included); an altered or truncated echo is kept as the daemon answered it.
"""

from __future__ import annotations

import re
from collections.abc import Callable, Collection, Iterator, Mapping
from functools import lru_cache
from typing import Any

TOKEN = re.compile(r"@large_body:([1-9][0-9]*)@")
LARGE_BODY_BYTES = 1_048_576
UNIT_TEXT = "synthetic large body text. "


def placeholder(size: int = LARGE_BODY_BYTES) -> str:
    """The placeholder a template writes for a generated text of ``size`` bytes."""
    return f"@large_body:{size}@"


@lru_cache(maxsize=8)
def generated(size: int) -> str:
    """The generated text of ``size`` bytes: the unit repeated and cut to the size."""
    return (UNIT_TEXT * (size // len(UNIT_TEXT) + 1))[:size]


def _texts(value: Any) -> Iterator[str]:
    if isinstance(value, str):
        yield value
    elif isinstance(value, Mapping):
        for item in value.values():
            yield from _texts(item)
    elif isinstance(value, list | tuple):
        for item in value:
            yield from _texts(item)


def _map_texts(value: Any, change: Callable[[str], str]) -> Any:
    if isinstance(value, str):
        return change(value)
    if isinstance(value, Mapping):
        return {key: _map_texts(item, change) for key, item in value.items()}
    if isinstance(value, list | tuple):
        return [_map_texts(item, change) for item in value]
    return value


def sizes(value: Any) -> frozenset[int]:
    """The sizes of every placeholder held anywhere in ``value``."""
    return frozenset(int(found) for text in _texts(value) for found in TOKEN.findall(text))


def expand(value: Any) -> Any:
    """A copy of ``value`` with every placeholder replaced by its generated text."""
    return _map_texts(value, lambda text: TOKEN.sub(lambda hit: generated(int(hit[1])), text))


def contract(value: Any, lengths: Collection[int]) -> Any:
    """A copy of ``value`` with every generated text of one of ``lengths`` made its placeholder.

    The longest text is replaced first, so a shorter generated text, which is a prefix of a
    longer one, never splits it.
    """
    if not lengths:
        return value
    ordered = sorted(set(lengths), reverse=True)

    def change(text: str) -> str:
        for size in ordered:
            if len(text) >= size:
                text = text.replace(generated(size), placeholder(size))
        return text

    return _map_texts(value, change)
