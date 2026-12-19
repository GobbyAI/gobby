"""The optional ``codesign_identity`` key of bootstrap.yaml, read for macOS promotion signing.

Unset, null or a missing file means ad-hoc signing. Any other refusal fails closed with a fixed
kind, and no message, log line, repr or exception ever carries the identity or the file's bytes.
"""

from __future__ import annotations

import enum
import os
import stat
import sys
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Final, Literal, cast

import yaml

from gobby.config.bootstrap_io import bootstrap_path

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
    """Return the configured identity, or None for ad-hoc signing.

    The file is opened without following a link and without blocking, and must be a regular
    file owned by the effective user, with no group or other bits, of at most
    PROMOTION_INPUT_LIMIT bytes. It is decoded as strict UTF-8 and read as a YAML event stream:
    the key's scalar style and tag decide its type, as PyYAML 1.1's implicit resolvers would,
    and nothing is constructed. Rust's twin is `installed_set::promotion::signing`.
    """
    content = _read_owner_only(path)
    if content is None:
        return None
    events = _parse(content)
    if events is None:
        raise CodesignIdentityError("unreadable")
    value = _document_value(events)
    if isinstance(value, _Refusal):
        raise CodesignIdentityError(value.kind)
    return None if value is None else CodesignIdentity(_validated(value))


def resolve_codesign_identity() -> CodesignIdentity | None:
    """Read the identity once from the resolved bootstrap.yaml on macOS; None elsewhere."""
    if sys.platform != "darwin":
        return None
    return read_codesign_identity(bootstrap_path())


class Unresolved(enum.Enum):
    """An identity not read yet: whoever signs reads it then, once."""

    TOKEN = "unresolved"


UNRESOLVED: Final = Unresolved.TOKEN
type IdentityChoice = CodesignIdentity | None | Unresolved


def chosen_identity(choice: IdentityChoice) -> CodesignIdentity | None:
    """The identity a caller handed over, or the one read now when it handed none."""
    if isinstance(choice, Unresolved):
        return resolve_codesign_identity()
    return choice


# --- The file -------------------------------------------------------------------------------


def _read_owner_only(path: Path) -> bytes | None:
    """The file's bytes, or None when it does not exist. Anything else unusual is unreadable."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    except FileNotFoundError:
        return None
    except OSError:
        fd = -1
    if fd < 0:
        raise CodesignIdentityError("unreadable")
    try:
        content = _read_checked(fd)
    finally:
        os.close(fd)
    if content is None:
        raise CodesignIdentityError("unreadable")
    return content


def _read_checked(fd: int) -> bytes | None:
    """A regular, owner-only file's bytes within the bound, or None."""
    try:
        status = os.fstat(fd)
        if (
            not stat.S_ISREG(status.st_mode)
            or status.st_uid != os.geteuid()
            or status.st_mode & 0o077
            or status.st_size > PROMOTION_INPUT_LIMIT
        ):
            return None
        chunks: list[bytes] = []
        total = 0
        while total <= PROMOTION_INPUT_LIMIT:
            chunk = os.read(fd, PROMOTION_INPUT_LIMIT + 1 - total)
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
    except OSError:
        return None
    return b"".join(chunks) if total <= PROMOTION_INPUT_LIMIT else None


# --- The event stream -----------------------------------------------------------------------

_STR_TAG: Final = "tag:yaml.org,2002:str"
_NULL_TAG: Final = "tag:yaml.org,2002:null"
_MAP_TAG: Final = "tag:yaml.org,2002:map"
_MERGE_TAG: Final = "tag:yaml.org,2002:merge"
# PyYAML ships no annotations for Resolver.resolve; this typed seam is its one call surface.
_ResolveScalar = Callable[[type[yaml.ScalarNode], str, tuple[bool, bool]], str]
_RESOLVE: Final = cast(_ResolveScalar, yaml.resolver.Resolver().resolve)


@dataclass(frozen=True, slots=True)
class _Refusal:
    """A refused value, raised only once the whole stream's shape is accepted."""

    kind: RefusalKind


def _parse(content: bytes) -> list[yaml.Event] | None:
    """Every event of the stream, or None when it is not UTF-8 or not well-formed YAML.

    Nothing is re-raised from here, because a parser error's mark quotes the file's text.
    """
    try:
        return list(yaml.parse(content.decode("utf-8"), Loader=yaml.SafeLoader))
    except (UnicodeDecodeError, yaml.YAMLError):
        return None


def _document_value(events: list[yaml.Event]) -> str | _Refusal | None:
    """The key's value from a stream of at most one document whose root is a mapping or null."""
    # StreamStart is always first, and an empty stream ends right after it.
    if isinstance(events[1], yaml.StreamEndEvent):
        return None
    root = events[2]
    value: str | _Refusal | None = None
    if isinstance(root, yaml.ScalarEvent) and _scalar_tag(root) == _NULL_TAG:
        end = 3
    elif isinstance(root, yaml.MappingStartEvent) and root.tag in (None, _MAP_TAG):
        value, end = _mapping_value(events, 3)
    else:
        raise CodesignIdentityError("unreadable")
    # DocumentEnd is at `end`; anything but StreamEnd after it starts a second document.
    if not isinstance(events[end + 1], yaml.StreamEndEvent):
        raise CodesignIdentityError("unreadable")
    return value


def _mapping_value(events: list[yaml.Event], index: int) -> tuple[str | _Refusal | None, int]:
    """Walk the root mapping's pairs from `index`; return the key's value and the next index.

    Every key must be a scalar that is not a merge, and a key spelled like ours must be a
    string and appear once. Values under other keys are skipped unread.
    """
    value: str | _Refusal | None = None
    seen = False
    while not isinstance(events[index], yaml.MappingEndEvent):
        key = events[index]
        if not isinstance(key, yaml.ScalarEvent):
            raise CodesignIdentityError("unreadable")
        tag = _scalar_tag(key)
        if tag == _MERGE_TAG:
            raise CodesignIdentityError("unreadable")
        if key.value == KEY:
            if tag != _STR_TAG or seen:
                raise CodesignIdentityError("unreadable")
            seen = True
            value = _value(events[index + 1])
        index = _skip_node(events, index + 1)
    return value, index + 1


def _value(event: yaml.Event) -> str | _Refusal | None:
    if isinstance(event, yaml.AliasEvent):
        raise CodesignIdentityError("unreadable")
    if not isinstance(event, yaml.ScalarEvent):
        return _Refusal("not_string")
    tag = _scalar_tag(event)
    if tag == _NULL_TAG:
        return None
    if tag != _STR_TAG:
        return _Refusal("not_string")
    return str(event.value)


def _scalar_tag(event: yaml.ScalarEvent) -> str:
    """The scalar's tag: explicit, or as PyYAML 1.1 resolves an untagged scalar."""
    if event.tag is not None:
        return str(event.tag)
    if event.implicit[0]:
        # Plain and untagged, so the implicit resolvers decide.
        return _RESOLVE(yaml.ScalarNode, event.value, (True, False))
    return _STR_TAG


def _skip_node(events: list[yaml.Event], index: int) -> int:
    """The index just past the node that starts at `index`."""
    depth = 0
    while True:
        event = events[index]
        index += 1
        if isinstance(event, (yaml.MappingStartEvent, yaml.SequenceStartEvent)):
            depth += 1
        elif isinstance(event, (yaml.MappingEndEvent, yaml.SequenceEndEvent)):
            depth -= 1
        if depth == 0:
            return index


# --- The value ------------------------------------------------------------------------------


def _validated(value: str) -> str:
    if any(char < " " or char == "\x7f" for char in value):
        raise CodesignIdentityError("control_character")
    if not value.strip():
        raise CodesignIdentityError("empty")
    if value.startswith("-"):
        raise CodesignIdentityError("leading_dash")
    if len(value) > MAX_IDENTITY_CHARS:
        raise CodesignIdentityError("too_long")
    return value
