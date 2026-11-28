"""Order-preserving text aliases for CLI stdout and stderr.

A CLI response is text, so the field normalizers of ``normalizers_v3`` (which replace whole JSON
values) cannot reach the ids, timestamps, run paths, ports and SHAs a verb prints. This module
rewrites those spans inside the text itself. Three masks are constants: a printed response time
(pass 3), the account uid of a captured stub call's launchctl domain, and the two sizes of the
pack pass. Every other alias keeps equality, and timestamps also keep their order. The Rust port
is ``crates/gdaemon/tests/http_replay/text_alias.rs``; both replay
``tests/contracts/cli_text_alias_vectors.json`` and, for the pack pass,
``tests/contracts/cli_pack_size_vectors.json``.

A unit is one CLI response: its stdout, then its stderr. Every counter and rank belongs to the
unit, so an id printed on stdout and again on stderr gets the same alias.

The passes run in this order, and a later pass never scans the text an earlier pass produced:

1. Run roots. Each declared root (a name and an absolute path) becomes ``@root:<name>@`` wherever
   the path occurs with no path character (``[A-Za-z0-9._-]``) directly before or after it. The
   longest root is tried first, so a nested root wins over the root that holds it.
2. The run database. When the run names its database URL (``with_run_database``), the database
   name that URL's path names becomes ``@run:database@``, and then the user it names (the test
   hub user) becomes ``@run:hub_user@``, wherever each stands as a whole word: no
   ``[A-Za-z0-9_]`` character directly before or after it.
3. Response times. In ``Response time: <digits>ms`` with no ASCII letter or digit after the
   ``ms``, the digits become the constant ``@elapsed@``. A duration differs on every run and
   carries no identity, so it is a mask, not a numbered alias.
4. UUIDs. A lowercase canonical UUID becomes ``@uuid:<n>@``, ``n`` its first-appearance index.
5. SHAs. A run of exactly 40 or exactly 64 lowercase hex digits becomes ``@sha:<n>@``, ``n`` its
   first-appearance index (one counter for both lengths).
6. Timestamps. ``YYYY-MM-DD[T ]HH:MM:SS``, with an optional fraction of 1 to 6 digits and an
   optional ``Z`` or ``+HH:MM`` / ``-HH:MM`` offset, becomes ``@ts:<r>@``, ``r`` its dense rank by
   instant among the unit's timestamps (equal instants share a rank). A timestamp without an
   offset is read as UTC. A span of that shape that is not a valid date and time stays literal.
7. Tokens. A maximal run of exactly 43 characters of ``[A-Za-z0-9_-]`` (the shape of
   ``secrets.token_urlsafe(32)``, the hold token ``gobby rollback hold set`` prints) becomes
   ``@token:<n>@``, ``n`` its first-appearance index. A run is maximal when no character of that
   class directly precedes or follows it, so longer and shorter runs stay literal. A JSON string
   escape (``\\b``, ``\\f``, ``\\n``, ``\\r``, ``\\t`` or ``\\uXXXX``, behind an odd number of
   backslashes) also bounds a run on its left, so a token that JSON output prints straight after
   an escape is masked too.
8. Ports. Each declared port (a name and a number) becomes ``@port:<name>@`` where its digits
   stand alone.

Passes 4 to 6 and 8 match only where no ASCII letter or digit directly precedes or follows the span.
Uppercase UUIDs and SHAs, short SHAs and every undeclared number stay literal.

Each pass scans left to right and never backtracks: at each position it reads the longest span
of its shape, and a span whose boundary check or validation fails stays literal while the scan
moves on by one character. The Rust port scans the same way, so both alias the same spans.

Every boundary is judged on the text as printed, not on the literal fragment an earlier pass left
over: a span an earlier pass aliased still shows its own characters to its neighbours. So a token
run that starts right after, or ends right before, an aliased span is bounded by that span's
characters, and a run that would reach into an aliased span stays literal.

A case's captured stub calls (``alias_external_argv``) are a unit of their own: every argv string
of every call, in call order, apart from the case's stdout and stderr. Before the passes run, an
argument that starts with launchctl's per-user domain ``gui/<uid>`` or ``user/<uid>``, whose
maximal run of digits is the account uid in decimal and is followed by the argument's end or a
``/``, has those digits aliased as ``@account:uid@``; the rest of that argument still goes through
the passes. The uid anywhere else stays literal. Tool names and every other key of a call are
kept. An account uid that is not a non-negative integer is refused.

The pack pass runs on stdout after the passes, and only when the run declares a ``home`` root
and stdout starts with ``Pack contents (dry run):``. The first ``  gobby/bootstrap.yaml (<size>)``
line, the sealed run's bootstrap whose bytes name the run's aliased roots, ports and database,
gets the constant size ``@bytes:bootstrap@``. The first ``Estimated size: <size> (before
compression)`` line after it gets ``@bytes:pack_total@``. A size is ``<digits>B`` or
``<digits>.<digit>`` followed by ``KB``, ``MB``, ``GB`` or ``TB``. Every other size, a total
before the bootstrap row and a second bootstrap row stay literal.

A run's declarations are refused when a name is not a token name (``[a-z][a-z0-9_]*``), a root
is not absolute, is ``/`` or ends with ``/``, two names share a root or a port, or a port is not
an integer from 1 to 65535. A run database URL is refused when it is not a PostgreSQL URL, names
no database or no user, names one that is not a word of ``[A-Za-z0-9_]``, or names one word for
both; the error never echoes the URL.
"""

from __future__ import annotations

import re
import string
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, replace
from typing import Any
from urllib.parse import urlsplit


class TextAliasError(ValueError):
    """A run's roots or ports break the declaration rules. The message names the entry."""


@dataclass(frozen=True)
class RunText:
    """What one run's text may name that differs per run: its roots and its ports, by name, and
    its database's name and hub user once ``with_run_database`` has read them."""

    roots: tuple[tuple[str, str], ...] = ()
    ports: tuple[tuple[str, int], ...] = ()
    database: str | None = None
    hub_user: str | None = None


@dataclass(frozen=True)
class _Literal:
    """A span of the printed text, ``text[start:end]``, that later passes still scan."""

    start: int
    end: int


@dataclass(frozen=True)
class _Alias:
    """A finished alias token; no later pass scans it."""

    text: str


@dataclass(frozen=True)
class _Stamp:
    """A timestamp's instant in microseconds since the epoch, ranked once the unit is scanned."""

    instant: int


type _Piece = _Literal | _Alias | _Stamp
# A pass's matcher reads the printed text at an index and finds a span that ends at or before the
# limit, the end of the literal piece being scanned.
type _Matcher = Callable[[str, int, int], tuple[int, _Alias | _Stamp] | None]

_TOKEN_NAME = re.compile(r"[a-z][a-z0-9_]*")
_HEX = frozenset("0123456789abcdef")
_DIGITS = frozenset(string.digits)
_PATH_CHARS = frozenset(string.ascii_letters + string.digits + "._-")
_UUID_LENGTH = 36
_UUID_DASHES = frozenset({8, 13, 18, 23})
_SHA_LENGTHS = frozenset({40, 64})
_TOKEN_CHARS = frozenset(string.ascii_letters + string.digits + "_-")
_TOKEN_LENGTH = 43
# The letters of the one-letter JSON string escapes, each also a token character.
_JSON_ESCAPE_LETTERS = frozenset("bfnrt")
_JSON_HEX = frozenset(string.hexdigits)
_MAX_FRACTION_DIGITS = 6
_MICROS = 1_000_000
_POSTGRES_SCHEMES = frozenset({"postgresql", "postgres"})
_WORD = re.compile(r"[A-Za-z0-9_]+")
_WORD_CHARS = frozenset(string.ascii_letters + string.digits + "_")
_RESPONSE_TIME = "Response time: "
_ELAPSED = _Alias("@elapsed@")
# launchctl's per-user domains, whose uid an argv string's leading domain names.
_ACCOUNT_DOMAINS = ("gui/", "user/")
_ACCOUNT_UID = _Alias("@account:uid@")


def _check_name(kind: str, name: object) -> None:
    if not isinstance(name, str) or _TOKEN_NAME.fullmatch(name) is None:
        raise TextAliasError(f"run {kind} name {name!r} is not a token name")


def run_text(roots: Mapping[str, Any], ports: Mapping[str, Any]) -> RunText:
    """Validate a run's declared roots and ports and return them as a ``RunText``."""
    root_owner: dict[str, str] = {}
    for name, path in roots.items():
        _check_name("root", name)
        if not isinstance(path, str) or not path.startswith("/"):
            raise TextAliasError(f"run root {name} ({path!r}) must be an absolute path")
        if path == "/":
            raise TextAliasError(f"run root {name} names the filesystem root")
        if path.endswith("/"):
            raise TextAliasError(f"run root {name} ({path!r}) ends with a slash")
        if path in root_owner:
            raise TextAliasError(f"run roots {root_owner[path]} and {name} share the root {path!r}")
        root_owner[path] = name
    port_owner: dict[int, str] = {}
    for name, port in ports.items():
        _check_name("port", name)
        if isinstance(port, bool) or not isinstance(port, int) or not 1 <= port <= 65535:
            raise TextAliasError(f"run port {name} ({port!r}) is not a port from 1 to 65535")
        if port in port_owner:
            raise TextAliasError(f"run ports {port_owner[port]} and {name} share the port {port}")
        port_owner[port] = name
    return RunText(
        roots=tuple((name, path) for path, name in root_owner.items()),
        ports=tuple((name, port) for port, name in port_owner.items()),
    )


def with_run_database(run: RunText, database_url: str) -> RunText:
    """``run`` with its database's name and its hub user, both read from ``database_url``.

    A URL that is not a PostgreSQL URL, names no database or no user, names one that is not a word
    of ``[A-Za-z0-9_]``, or names one word for both is refused, and the error never echoes the
    URL, which may carry a password.
    """
    try:
        parts = urlsplit(database_url)
    except ValueError:
        raise TextAliasError("run database URL is not a PostgreSQL URL") from None
    if parts.scheme not in _POSTGRES_SCHEMES:
        raise TextAliasError("run database URL is not a PostgreSQL URL")
    database = parts.path[1:] if parts.path.startswith("/") else ""
    if not database:
        raise TextAliasError("run database URL names no database")
    user = parts.username
    if not user:
        raise TextAliasError("run database URL names no user")
    if _WORD.fullmatch(database) is None:
        raise TextAliasError("run database name is not a word of [A-Za-z0-9_]")
    if _WORD.fullmatch(user) is None:
        raise TextAliasError("run database URL's user is not a word of [A-Za-z0-9_]")
    if database == user:
        raise TextAliasError("run database and hub user share one name")
    return replace(run, database=database, hub_user=user)


def _char(text: str, index: int) -> str:
    return text[index] if 0 <= index < len(text) else ""


def _alnum(char: str) -> bool:
    return char.isascii() and char.isalnum()


def _scan(text: str, pieces: list[_Piece], match: _Matcher) -> list[_Piece]:
    """Replace each span ``match`` finds in the literal pieces; finished pieces pass through.

    ``match`` reads the printed ``text``, so an aliased neighbour still bounds a span, and a span
    must end inside its literal piece.
    """
    scanned: list[_Piece] = []
    for piece in pieces:
        if not isinstance(piece, _Literal):
            scanned.append(piece)
            continue
        start = index = piece.start
        while index < piece.end:
            found = match(text, index, piece.end)
            if found is None:
                index += 1
                continue
            end, alias = found
            if index > start:
                scanned.append(_Literal(start, index))
            scanned.append(alias)
            start = index = end
        if start < piece.end:
            scanned.append(_Literal(start, piece.end))
    return scanned


def _root_matcher(name: str, path: str) -> _Matcher:
    alias = _Alias(f"@root:{name}@")

    def match(text: str, index: int, limit: int) -> tuple[int, _Alias] | None:
        end = index + len(path)
        if end > limit or not text.startswith(path, index):
            return None
        if _char(text, index - 1) in _PATH_CHARS or _char(text, end) in _PATH_CHARS:
            return None
        return end, alias

    return match


def _word_matcher(word: str, alias: _Alias) -> _Matcher:
    def match(text: str, index: int, limit: int) -> tuple[int, _Alias] | None:
        end = index + len(word)
        if end > limit or not text.startswith(word, index):
            return None
        if _char(text, index - 1) in _WORD_CHARS or _char(text, end) in _WORD_CHARS:
            return None
        return end, alias

    return match


def _elapsed(text: str, index: int, limit: int) -> tuple[int, _Alias] | None:
    """The digits of a printed ``Response time: <digits>ms`` that start at ``index``."""
    if not text.endswith(_RESPONSE_TIME, 0, index):
        return None
    end = index
    while _char(text, end) in _DIGITS:
        end += 1
    if end == index or end > limit or not text.startswith("ms", end):
        return None
    if _alnum(_char(text, end + 2)):
        return None
    return end, _ELAPSED


def _numbered(kind: str, seen: dict[str, int], value: str) -> _Alias:
    number = seen.setdefault(value, len(seen) + 1)
    return _Alias(f"@{kind}:{number}@")


def _uuid_matcher(seen: dict[str, int]) -> _Matcher:
    def match(text: str, index: int, limit: int) -> tuple[int, _Alias] | None:
        end = index + _UUID_LENGTH
        span = text[index:end]
        if end > limit or len(span) != _UUID_LENGTH:
            return None
        for offset, char in enumerate(span):
            dash = offset in _UUID_DASHES
            if (dash and char != "-") or (not dash and char not in _HEX):
                return None
        if _alnum(_char(text, index - 1)) or _alnum(_char(text, end)):
            return None
        return end, _numbered("uuid", seen, span)

    return match


def _sha_matcher(seen: dict[str, int]) -> _Matcher:
    def match(text: str, index: int, limit: int) -> tuple[int, _Alias] | None:
        if _alnum(_char(text, index - 1)):
            return None
        end = index
        while _char(text, end) in _HEX:
            end += 1
        if end > limit or end - index not in _SHA_LENGTHS or _alnum(_char(text, end)):
            return None
        return end, _numbered("sha", seen, text[index:end])

    return match


def _escaped(text: str, index: int) -> bool:
    """Whether an odd number of backslashes ends just before ``index``."""
    slashes = 0
    while _char(text, index - 1 - slashes) == "\\":
        slashes += 1
    return slashes % 2 == 1


def _json_escape_ends_at(text: str, index: int) -> bool:
    """Whether a JSON string escape (``\\b \\f \\n \\r \\t`` or ``\\uXXXX``) ends at ``index``."""
    letter = index - 1
    if _char(text, letter) in _JSON_ESCAPE_LETTERS and _escaped(text, letter):
        return True
    unicode = index - 5
    return (
        _char(text, unicode) == "u"
        and all(_char(text, at) in _JSON_HEX for at in range(unicode + 1, index))
        and _escaped(text, unicode)
    )


def _token_matcher(seen: dict[str, int]) -> _Matcher:
    def match(text: str, index: int, limit: int) -> tuple[int, _Alias] | None:
        if _char(text, index - 1) in _TOKEN_CHARS and not _json_escape_ends_at(text, index):
            return None
        end = index
        while _char(text, end) in _TOKEN_CHARS:
            end += 1
        if end > limit or end - index != _TOKEN_LENGTH:
            return None
        return end, _numbered("token", seen, text[index:end])

    return match


def _digits(text: str, index: int, count: int) -> int | None:
    span = text[index : index + count]
    if len(span) != count or any(char not in _DIGITS for char in span):
        return None
    return int(span)


def _days_from_civil(year: int, month: int, day: int) -> int:
    """Days from 1970-01-01 to a proleptic Gregorian date."""
    shifted = year - 1 if month <= 2 else year
    era = shifted // 400
    year_of_era = shifted - era * 400
    day_of_year = (153 * ((month + 9) % 12) + 2) // 5 + day - 1
    day_of_era = year_of_era * 365 + year_of_era // 4 - year_of_era // 100 + day_of_year
    return era * 146097 + day_of_era - 719468


def _days_in_month(year: int, month: int) -> int:
    if month == 2:
        leap = year % 4 == 0 and (year % 100 != 0 or year % 400 == 0)
        return 29 if leap else 28
    return 30 if month in (4, 6, 9, 11) else 31


# Each field of YYYY-MM-DD?HH:MM:SS: its offset, its width, and the separator that follows it.
_TIMESTAMP_FIELDS = (
    (0, 4, "-"),
    (5, 2, "-"),
    (8, 2, "T "),
    (11, 2, ":"),
    (14, 2, ":"),
    (17, 2, ""),
)


def _timestamp(text: str, index: int, limit: int) -> tuple[int, _Stamp] | None:
    """The timestamp that starts at ``index`` and ends by ``limit``: its end and instant, or None."""
    if _alnum(_char(text, index - 1)):
        return None
    fields: list[int] = []
    for offset, width, separators in _TIMESTAMP_FIELDS:
        value = _digits(text, index + offset, width)
        if value is None:
            return None
        if separators and _char(text, index + offset + width) not in tuple(separators):
            return None
        fields.append(value)
    year, month, day, hour, minute, second = fields
    end = index + 19
    micros = 0
    if _char(text, end) == "." and _char(text, end + 1) in _DIGITS:
        count = 0
        while count < _MAX_FRACTION_DIGITS and _char(text, end + 1 + count) in _DIGITS:
            count += 1
        micros = int(text[end + 1 : end + 1 + count].ljust(_MAX_FRACTION_DIGITS, "0"))
        end += 1 + count
    offset_seconds = 0
    sign = _char(text, end)
    if sign == "Z":
        end += 1
    elif sign in ("+", "-") and _char(text, end + 3) == ":":
        offset_hours = _digits(text, end + 1, 2)
        offset_minutes = _digits(text, end + 4, 2)
        if offset_hours is not None and offset_minutes is not None:
            if offset_hours >= 24 or offset_minutes >= 60:
                return None
            direction = 1 if sign == "+" else -1
            offset_seconds = direction * (offset_hours * 3600 + offset_minutes * 60)
            end += 6
    if end > limit or _alnum(_char(text, end)):
        return None
    if not 1 <= month <= 12 or not 1 <= day <= _days_in_month(year, month):
        return None
    if hour >= 24 or minute >= 60 or second >= 60:
        return None
    seconds = _days_from_civil(year, month, day) * 86400 + hour * 3600 + minute * 60 + second
    return end, _Stamp((seconds - offset_seconds) * _MICROS + micros)


def _port_matcher(names: Mapping[str, str]) -> _Matcher:
    def match(text: str, index: int, limit: int) -> tuple[int, _Alias] | None:
        if _alnum(_char(text, index - 1)):
            return None
        end = index
        while _char(text, end) in _DIGITS:
            end += 1
        name = names.get(text[index:end])
        if name is None or end > limit or _alnum(_char(text, end)):
            return None
        return end, _Alias(f"@port:{name}@")

    return match


def _scan_all(
    texts: Sequence[str], units: list[list[_Piece]], match: _Matcher
) -> list[list[_Piece]]:
    return [_scan(text, pieces, match) for text, pieces in zip(texts, units, strict=True)]


def _ranked(units: list[list[_Piece]]) -> list[list[_Piece]]:
    """Each timestamp replaced by its dense rank among the unit's instants."""
    instants = sorted(
        {piece.instant for pieces in units for piece in pieces if isinstance(piece, _Stamp)}
    )
    ranks = {instant: rank for rank, instant in enumerate(instants, start=1)}
    return [
        [
            _Alias(f"@ts:{ranks[piece.instant]}@") if isinstance(piece, _Stamp) else piece
            for piece in pieces
        ]
        for pieces in units
    ]


def _joined(text: str, pieces: list[_Piece]) -> str:
    parts: list[str] = []
    for piece in pieces:
        if isinstance(piece, _Stamp):
            raise TextAliasError(f"the timestamp at {piece.instant} was left unranked")
        parts.append(text[piece.start : piece.end] if isinstance(piece, _Literal) else piece.text)
    return "".join(parts)


def alias_texts(texts: Sequence[str], run: RunText) -> list[str]:
    """Alias one unit's texts, in order, with one set of counters and ranks."""
    return _alias_units(texts, [[_Literal(0, len(text))] if text else [] for text in texts], run)


def _alias_units(texts: Sequence[str], units: list[list[_Piece]], run: RunText) -> list[str]:
    """Run every pass over ``units``, the pieces each text starts with, and join the results."""
    for name, path in sorted(run.roots, key=lambda root: (-len(root[1].encode()), root[0])):
        units = _scan_all(texts, units, _root_matcher(name, path))
    if run.database is not None:
        units = _scan_all(texts, units, _word_matcher(run.database, _Alias("@run:database@")))
    if run.hub_user is not None:
        units = _scan_all(texts, units, _word_matcher(run.hub_user, _Alias("@run:hub_user@")))
    units = _scan_all(texts, units, _elapsed)
    units = _scan_all(texts, units, _uuid_matcher({}))
    units = _scan_all(texts, units, _sha_matcher({}))
    units = _ranked(_scan_all(texts, units, _timestamp))
    units = _scan_all(texts, units, _token_matcher({}))
    ports = {str(port): name for name, port in run.ports}
    units = _scan_all(texts, units, _port_matcher(ports))
    return [_joined(text, pieces) for text, pieces in zip(texts, units, strict=True)]


_PACK_SIZE = r"(?:[0-9]+B|[0-9]+\.[0-9][KMGT]B)"
_PACK_BOOTSTRAP = re.compile(rf"(?m)^(  gobby/bootstrap\.yaml \(){_PACK_SIZE}(\))$")
_PACK_TOTAL = re.compile(rf"(?m)^(Estimated size: ){_PACK_SIZE}( \(before compression\))$")


def _alias_pack_sizes(stdout: str, run: RunText) -> str:
    # Pack lists archive-relative paths. This member is the sealed run's bootstrap,
    # whose generated contents name the run's aliased roots, ports or database.
    if not stdout.startswith("Pack contents (dry run):\n") or not any(
        name == "home" for name, _ in run.roots
    ):
        return stdout
    bootstrap = _PACK_BOOTSTRAP.search(stdout)
    if bootstrap is None:
        return stdout
    return (
        stdout[: bootstrap.start()]
        + bootstrap.expand(r"\g<1>@bytes:bootstrap@\g<2>")
        + _PACK_TOTAL.sub(r"\g<1>@bytes:pack_total@\g<2>", stdout[bootstrap.end() :], count=1)
    )


def alias_cli_response(response: Mapping[str, Any], run: RunText) -> dict[str, Any]:
    """Alias a CLI response's stdout then stderr as one unit; its exit code is kept."""
    keys = [key for key in ("stdout", "stderr") if isinstance(response.get(key), str)]
    aliased = alias_texts([response[key] for key in keys], run)
    result = {**response, **dict(zip(keys, aliased, strict=True))}
    if "stdout" in keys:
        result["stdout"] = _alias_pack_sizes(result["stdout"], run)
    return result


def alias_external_argv(
    calls: Sequence[Mapping[str, Any]], run: RunText, *, account_uid: int
) -> list[dict[str, Any]]:
    """Alias one case's captured stub calls (``{"tool", "argv"}``) for ``run``, as one unit.

    Every string of every call's argv is aliased with one set of counters and ranks; the account
    uid in a leading launchctl per-user domain becomes ``@account:uid@``. Other keys, and argv
    items that are not strings, are kept as they are.
    """
    if isinstance(account_uid, bool) or not isinstance(account_uid, int) or account_uid < 0:
        raise TextAliasError("account uid must be a non-negative integer")
    uid = str(account_uid)
    out = [dict(call) for call in calls]
    slots: list[tuple[list[Any], int]] = []
    for call in out:
        argv = call.get("argv")
        if isinstance(argv, list):
            call["argv"] = argv = list(argv)
            slots.extend((argv, index) for index, item in enumerate(argv) if isinstance(item, str))
    texts = [argv[index] for argv, index in slots]
    aliased = _alias_units(texts, [_argv_pieces(text, uid) for text in texts], run)
    for (argv, index), text in zip(slots, aliased, strict=True):
        argv[index] = text
    return out


def _argv_pieces(text: str, uid: str) -> list[_Piece]:
    """The pieces an argv string starts with: the uid of a leading account domain aliased."""
    for prefix in _ACCOUNT_DOMAINS:
        if not text.startswith(prefix):
            continue
        start = end = len(prefix)
        while _char(text, end) in _DIGITS:
            end += 1
        if text[start:end] == uid and _char(text, end) in ("", "/"):
            rest: list[_Piece] = [_Literal(end, len(text))] if end < len(text) else []
            return [_Literal(0, start), _ACCOUNT_UID, *rest]
    return [_Literal(0, len(text))] if text else []
