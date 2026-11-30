"""Field normalizers for the v3 corpus: a closed set of rules.

A normalization unit is one response document (``normalize_document``), the rows of one db_delta
entry (``normalize_rows``) or the captures of one side-effect entry (``normalize_captures``).
Every unit has its own ``uuid_ordinal`` counter, so ordinals never leak between units.

Addressing. A document rule is an RFC 6901 pointer from the document root. A rule on a row or a
capture is a pointer relative to that item, and a db_delta column name is the one-token pointer
``/<column>``. A rule must match at least one value in its unit, or the unit fails.

JSON form of database values (what every recorder and every Rust reader must reproduce):
text, integers, booleans and null stay as they are; a UUID becomes its lowercase canonical
string; a timestamp becomes its ``isoformat()`` string, which carries a UTC offset; a decimal
becomes its plain string; bytes become ``\\x`` followed by lowercase hex; jsonb is its parsed value.

Normalizers (names are exact):
- ``uuid_ordinal``: a canonical UUID becomes ``@uuid:<n>@``. ``n`` is the first-appearance index
  in unit order (rows in their declared order, then rules by document order within one item).
- ``monotonic``: an integer, or a decimal string, becomes ``@seq@``. The values at the pointer,
  taken across the unit in order, must be strictly increasing. Only sequence units may use it:
  rows declared ``as_recorded`` and captures. A set-ordered table or a document cannot.
- ``timestamp``: an ISO-8601 string with an offset becomes ``@ts@`` when it lies within the run
  window ``[start, end]``. Any other value fails, including one outside the window. The optional
  ``after`` names a sibling column of the same row or capture item; the value must not be earlier
  than that sibling. ``after`` is only legal on db_delta normalizers.
- ``ts_rank``: an in-window ISO-8601 timestamp becomes ``@ts:<r>@``, where ``r`` is its dense rank
  among every ``ts_rank`` value of the unit (equal instants share a rank). It takes ``after`` like
  ``timestamp``, and any unit may use it.
- ``seq_rank``: an integer, a decimal or a decimal string becomes ``@seq:<r>@``, its dense rank
  among every ``seq_rank`` value of the unit. Any other value fails as "is not a number".
- ``alias``: a string that is not a UUID becomes ``@alias:<n>@``, ``n`` its first-appearance index
  in unit order (one counter per unit, separate from ``uuid_ordinal``). A UUID fails.
- ``run_home``: each isolated replay home prefix in a string becomes ``@run@``. The path suffix
  and surrounding text stay as written. Values other than strings fail.
- ``seconds_text``: inside a string, every decimal seconds figure (digits, a point, digits and
  ``s``, standing alone as a word) becomes ``@secs@``, so a message that reports a remaining time
  keeps its words. A string with no figure fails, unless it already holds ``@secs@``: the rule
  is idempotent on its own token, so a replay reads a recorded value back through it.
- ``pattern``, declared ``{"name": "pattern", "pattern": "<regex>", "sample": "<text>"}``: every
  match of the regex inside a string value becomes ``@pattern@``, and the rest of the string is
  kept as it is. A value that is not a string fails, and so does a string the regex does not
  match. The regex is written in the syntax both Python ``re`` and the Rust replay read, it must
  match its sample in full, and it must not match the empty string anywhere. Both loaders admit
  it only as a case-level normalizer whose pointer is ``/response`` or starts with
  ``/response/``, on an http or mcp case; the Rust self-replay writes the sample where such a
  response holds ``@pattern@``.
- ``skill_reference_pointer``: every skill reference path token inside a string value
  (``<skill-name>:references/<path>.md``, matched by ``SKILL_REFERENCE_REGEX``) becomes
  ``@skill_reference@`` and the rest of the string is kept, so a replay must emit the same
  sentence with some reference path. A string without a token is unchanged (the placeholder
  itself included), and a value that is not a string fails.
- ``bytes`` and ``none``: identity. ``bytes`` marks terminal, envelope and grant fields.
- ``set`` is not a field normalizer. A db_delta table with ``order: "set"`` is sorted by its key
  (by the JSON text of each key value, in key order) before its unit is normalized.
- ``unordered`` is a collection rule of a document, declared ``{"name": "unordered", "key":
  "<field>"}`` on the pointer of a list. A list read from an unordered query is sorted by the JSON
  text of each item's ``key`` field before the document's field rules and the case's masks apply,
  so positional pointers address the sorted list and row order is not compared.

Both sorts compare JSON text with non-ASCII characters left unescaped, as the Rust comparison
writes it, so a key such as ``"éclair"`` sorts after ``"zeta"`` on both sides.
"""

from __future__ import annotations

import copy
import json
import re
from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass
from datetime import date, datetime
from decimal import Decimal
from typing import Any
from uuid import UUID

SKILL_REFERENCE = "skill_reference_pointer"
FIELD_NORMALIZERS = frozenset(
    {
        "uuid_ordinal",
        "monotonic",
        "timestamp",
        "bytes",
        "none",
        "ts_rank",
        "seq_rank",
        "alias",
        "run_home",
        SKILL_REFERENCE,
        "seconds_text",
    }
)
AFTER_NORMALIZERS = frozenset({"timestamp", "ts_rank"})
RANKED = frozenset({"ts_rank", "seq_rank"})
SECONDS_TOKEN = "@secs@"
_SECONDS_FIGURE = re.compile(r"(?<![0-9A-Za-z_.])[0-9]+\.[0-9]+s(?![0-9A-Za-z_])")
ORDER_MODES = frozenset({"set", "as_recorded"})
UNORDERED = "unordered"
PATTERN = "pattern"
PATTERN_TOKEN = "@pattern@"
_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
_INTEGER_TEXT = re.compile(r"-?[0-9]+")
# Both replay harnesses give their isolated homes a distinct path component.
_RUN_HOME_PATH = re.compile(
    r"""(?<![^\s="'`<>()\[\]{},;:|])/(?:[^/\s="'`<>()\[\]{},;:|]+/)*?"""
    r"(?:\.gobby-home|gobby-full-daemon-[A-Za-z0-9]+/home)"
    r"""(?=$|[/\s="'`<>()\[\]{},;:|])"""
)
SKILL_REFERENCE_TOKEN = "@skill_reference@"
# One skill reference path token (Rust ``SKILL_REFERENCE_REGEX``, the same text): a lowercase
# skill name not glued to a word character or hyphen on its left, ``:references/``, one or more
# non-empty segments without dots joined by single slashes, and ``.md`` not followed by a word
# character. Every class is spelled in ASCII so Python ``re`` and the Rust replay read it alike.
SKILL_REFERENCE_REGEX = (
    r"(?<![A-Za-z0-9_-])[a-z0-9-]+:references/"
    r"(?:[A-Za-z0-9_-]+/)*[A-Za-z0-9_-]+\.md(?![A-Za-z0-9_])"
)
_SKILL_REFERENCE = re.compile(SKILL_REFERENCE_REGEX)


class NormalizationError(ValueError):
    """A value or a rule breaks its normalizer. The message names the pointer or column."""


@dataclass(frozen=True)
class Window:
    """The run window in UTC: from before the request to the end of the capture window."""

    start: datetime
    end: datetime


def json_form(value: Any) -> Any:
    """Return the JSON form of a value read from the database or built in Python."""
    if value is None or isinstance(value, bool | int | float | str):
        return value
    if isinstance(value, UUID):
        return str(value)
    if isinstance(value, datetime | date):
        return value.isoformat()
    if isinstance(value, Decimal):
        return str(value)
    if isinstance(value, bytes | bytearray | memoryview):
        return "\\x" + bytes(value).hex()
    if isinstance(value, Mapping):
        return {str(key): json_form(item) for key, item in value.items()}
    if isinstance(value, list | tuple):
        return [json_form(item) for item in value]
    raise NormalizationError(f"no JSON form for a {type(value).__name__} value")


def _escape(token: str) -> str:
    return token.replace("~", "~0").replace("/", "~1")


def leaf_pointers(node: Any, prefix: str = "") -> Iterator[str]:
    """Yield the pointer of every scalar leaf, in document order."""
    if isinstance(node, Mapping):
        for key, value in node.items():
            child = f"{prefix}/{_escape(str(key))}"
            if isinstance(value, Mapping | list):
                yield from leaf_pointers(value, child)
            else:
                yield child
    elif isinstance(node, list):
        for index, value in enumerate(node):
            child = f"{prefix}/{index}"
            if isinstance(value, Mapping | list):
                yield from leaf_pointers(value, child)
            else:
                yield child


def _parent_and_token(document: Any, pointer: str) -> tuple[Any, str | int] | None:
    """Return the container and the final token of a pointer, or None when it matches nothing."""
    if not pointer.startswith("/"):
        raise NormalizationError(f"pointer {pointer!r} must start with '/'")
    tokens = [raw.replace("~1", "/").replace("~0", "~") for raw in pointer[1:].split("/")]
    node: Any = document
    for position, token in enumerate(tokens, start=1):
        if isinstance(node, Mapping) and token in node:
            key: str | int = token
        elif isinstance(node, list) and token.isdecimal():
            try:
                key = int(token)
            except ValueError:
                return None
            if key >= len(node):
                return None
        else:
            return None
        if position == len(tokens):
            return node, key
        node = node[key]
    return None


def pattern_of(spec: Any) -> re.Pattern[str] | None:
    """The compiled regex of a ``pattern`` rule, or None when ``spec`` is not one.

    A spec named ``pattern`` must be exactly ``{"name": "pattern", "pattern": "<regex>",
    "sample": "<text>"}``. Its regex must compile, must match its sample in full, and must not
    match the empty string at any offset of the zero-width probes (Rust ``parse_pattern``).
    """
    if not (isinstance(spec, Mapping) and spec.get("name") == PATTERN):
        return None
    text = spec.get("pattern")
    if set(spec) - {"sample"} != {"name", "pattern"} or not isinstance(text, str) or not text:
        raise NormalizationError(
            f"normalizer {dict(spec)!r} needs exactly a name, a pattern and a sample"
        )
    sample = spec.get("sample")
    if not isinstance(sample, str):
        raise NormalizationError(
            f"normalizer pattern {text!r} needs a sample string that it matches in full"
        )
    try:
        compiled = re.compile(text)
    except re.error as error:
        raise NormalizationError(f"normalizer pattern {text!r} does not compile") from error
    if _matches_empty(compiled, sample):
        raise NormalizationError(f"normalizer pattern {text!r} matches the empty string")
    if compiled.fullmatch(sample) is None:
        raise NormalizationError(
            f"normalizer pattern {text!r} does not match its sample {sample!r} in full"
        )
    return compiled


# The texts a pattern is searched in, from every offset, for an empty match. The sample is
# searched alone and inside surrounding text as well (Rust ``ZERO_WIDTH_PROBES``).
ZERO_WIDTH_PROBES = ("", " ", "a", "0", "_", "-", "a b-c_0.1:/\n")


def _matches_empty(compiled: re.Pattern[str], sample: str) -> bool:
    """Whether ``compiled`` finds an empty match from any offset of a probe or of its sample."""
    probes = (*ZERO_WIDTH_PROBES, sample, f" {sample} ", f"a{sample}a")
    for probe in probes:
        for start in range(len(probe) + 1):
            found = compiled.search(probe, start)
            if found is not None and found.start() == found.end():
                return True
    return False


def _in_string(value: Any, compiled: re.Pattern[str], where: str) -> str:
    """Replace every match of ``compiled`` inside the string ``value`` with the fixed token."""
    if not isinstance(value, str):
        raise NormalizationError(f"pattern needs a string at {where}")
    replaced, count = compiled.subn(PATTERN_TOKEN, value)
    if count == 0:
        raise NormalizationError(f"pattern matches nothing in the string at {where}")
    return replaced


def _spec(spec: Any) -> tuple[str, str | None]:
    if pattern_of(spec) is not None:
        return PATTERN, None
    if isinstance(spec, str):
        name, after = spec, None
    elif isinstance(spec, Mapping) and "name" in spec and set(spec) <= {"name", "after"}:
        name, after = spec["name"], spec.get("after")
    else:
        raise NormalizationError(f"normalizer {spec!r} is not a field normalizer")
    if name not in FIELD_NORMALIZERS:
        raise NormalizationError(f"normalizer {name!r} is not a field normalizer")
    if after is not None and name not in AFTER_NORMALIZERS:
        raise NormalizationError("only the timestamp and ts_rank normalizers take 'after'")
    return name, after


def _timestamp(value: Any, where: str, window: Window) -> datetime:
    if not isinstance(value, str):
        raise NormalizationError(f"{where} {value!r} is not an ISO-8601 timestamp")
    try:
        parsed = datetime.fromisoformat(value)
    except ValueError as error:
        raise NormalizationError(f"{where} {value!r} is not an ISO-8601 timestamp") from error
    if parsed.tzinfo is None:
        raise NormalizationError(f"{where} {value!r} must carry a UTC offset")
    if not window.start <= parsed <= window.end:
        raise NormalizationError(f"{where} {value!r} is outside the run window")
    return parsed


def _sequence_value(value: Any, where: str) -> int:
    if isinstance(value, bool):
        raise NormalizationError(f"monotonic needs an integer at {where}")
    if isinstance(value, int):
        return value
    if isinstance(value, str) and _INTEGER_TEXT.fullmatch(value):
        return int(value)
    raise NormalizationError(f"monotonic needs an integer at {where}")


def _number(value: Any, where: str) -> Decimal:
    if isinstance(value, bool):
        raise NormalizationError(f"seq_rank at {where}: {value!r} is not a number")
    if isinstance(value, int | float | Decimal):
        return Decimal(str(value))
    if isinstance(value, str):
        try:
            parsed = Decimal(value)
        except ArithmeticError:
            parsed = None
        if parsed is not None and parsed.is_finite():
            return parsed
    raise NormalizationError(f"seq_rank at {where}: {value!r} is not a number")


class _Ordinals:
    """First-appearance numbering of UUIDs and aliases, and the rank sets, of one unit."""

    def __init__(self) -> None:
        self._seen: dict[str, int] = {}
        self._aliases: dict[str, int] = {}
        self.ranked: dict[str, list[tuple[Any, str | int, Any]]] = {name: [] for name in RANKED}

    def token(self, value: str) -> str:
        number = self._seen.setdefault(value, len(self._seen) + 1)
        return f"@uuid:{number}@"

    def alias(self, value: str) -> str:
        number = self._aliases.setdefault(value, len(self._aliases) + 1)
        return f"@alias:{number}@"

    def write_ranks(self) -> None:
        """Replace every ranked value of the unit by its dense rank."""
        prefixes = {"ts_rank": "ts", "seq_rank": "seq"}
        for name, entries in self.ranked.items():
            order = sorted({key for _container, _token, key in entries})
            ranks = {key: index + 1 for index, key in enumerate(order)}
            for container, token, key in entries:
                container[token] = f"@{prefixes[name]}:{ranks[key]}@"
            entries.clear()


def _replacement(
    value: Any,
    name: str,
    after: str | None,
    *,
    where: str,
    window: Window,
    siblings: Mapping[str, Any] | None,
) -> Any:
    """Validate one value against its normalizer and return its replacement.

    Every replacement of a unit is computed from the original values before any is written, so
    an ``after`` check always reads the recorded sibling, never a token.
    """
    if name == "uuid_ordinal":
        if not (isinstance(value, str) and _UUID.fullmatch(value)):
            raise NormalizationError(f"uuid_ordinal needs a canonical UUID at {where}")
        return value
    if name in AFTER_NORMALIZERS:
        parsed = _timestamp(value, f"{name} at {where}", window)
        if after is not None:
            if siblings is None or after not in siblings:
                raise NormalizationError(f"after names no column {after!r} for {where}")
            earlier = _timestamp(siblings[after], f"after column {after!r}", window)
            if parsed < earlier:
                raise NormalizationError(f"{where} is earlier than its after column {after!r}")
        return "@ts@" if name == "timestamp" else parsed
    if name == "seq_rank":
        return _number(value, where)
    if name == "alias":
        if not isinstance(value, str):
            raise NormalizationError(f"alias needs a string at {where}")
        if _UUID.fullmatch(value.lower()):
            raise NormalizationError(f"alias refuses a UUID at {where}")
        return value
    if name == "run_home":
        if not isinstance(value, str):
            raise NormalizationError(f"run_home needs a string at {where}")
        return _RUN_HOME_PATH.sub("@run@", value)
    if name == SKILL_REFERENCE:
        if not isinstance(value, str):
            raise NormalizationError(f"{SKILL_REFERENCE} needs a string at {where}")
        return _SKILL_REFERENCE.sub(SKILL_REFERENCE_TOKEN, value)
    if name == "seconds_text":
        if not isinstance(value, str):
            raise NormalizationError(f"seconds_text needs a string at {where}")
        replaced, count = _SECONDS_FIGURE.subn(SECONDS_TOKEN, value)
        if count == 0 and SECONDS_TOKEN not in value:
            raise NormalizationError(f"seconds_text finds no seconds figure at {where}")
        return replaced
    return value


def _apply_rules(
    document: Any,
    rules: Mapping[str, Any],
    *,
    window: Window,
    ordinals: _Ordinals,
    sequence: bool,
    allow_after: bool,
    where_prefix: str,
) -> list[str]:
    """Apply every rule to one document in place; return the monotonic pointers for the caller.

    Replacements are computed in document order (so uuid ordinals number by first appearance)
    and written only after every rule has validated.
    """
    order = {pointer: index for index, pointer in enumerate(leaf_pointers(document))}
    monotonic: list[str] = []
    writes: list[tuple[Any, str | int, Any]] = []
    for pointer, spec in sorted(rules.items(), key=lambda item: order.get(item[0], -1)):
        name, after = _spec(spec)
        found = _parent_and_token(document, pointer)
        if found is None or pointer not in order:
            raise NormalizationError(f"normalizer pointer {where_prefix}{pointer} matches nothing")
        if after is not None and not allow_after:
            raise NormalizationError("'after' is declared only on db_delta normalizers")
        if name == "monotonic":
            if not sequence:
                raise NormalizationError(f"monotonic needs a sequence at {where_prefix}{pointer}")
            monotonic.append(pointer)
            continue
        container, token = found
        compiled = pattern_of(spec)
        if compiled is not None:
            where = f"{where_prefix}{pointer}"
            writes.append((container, token, _in_string(container[token], compiled, where)))
            continue
        value = _replacement(
            container[token],
            name,
            after,
            where=f"{where_prefix}{pointer}",
            window=window,
            siblings=document if after is not None else None,
        )
        if name == "uuid_ordinal":
            value = ordinals.token(value)
        elif name == "alias":
            value = ordinals.alias(value)
        elif name in RANKED:
            ordinals.ranked[name].append((container, token, value))
            continue
        writes.append((container, token, value))
    for container, token, value in writes:
        container[token] = value
    return monotonic


def _check_monotonic(items: Sequence[Any], pointers: Sequence[str], where: str) -> None:
    """Assert strictly increasing values across the unit, then mask them."""
    for pointer in pointers:
        previous: int | None = None
        for index, item in enumerate(items):
            found = _parent_and_token(item, pointer)
            if found is None:
                raise NormalizationError(f"normalizer pointer {where}{pointer} matches nothing")
            container, token = found
            current = _sequence_value(container[token], f"{where}{pointer}[{index}]")
            if previous is not None and current <= previous:
                raise NormalizationError(
                    f"{where}{pointer} values must be strictly increasing (item {index})"
                )
            previous = current
            container[token] = "@seq@"


def unordered_key(spec: Any) -> str | None:
    """The key field of an ``unordered`` collection rule, or None when ``spec`` is not one.

    A spec named ``unordered`` must be exactly ``{"name": "unordered", "key": "<field>"}``.
    """
    if not (isinstance(spec, Mapping) and spec.get("name") == UNORDERED):
        return None
    key = spec.get("key")
    if set(spec) != {"name", "key"} or not isinstance(key, str) or not key:
        raise NormalizationError(f"normalizer {dict(spec)!r} needs exactly a name and a key field")
    return key


def _sort_collection(document: Any, pointer: str, key: str) -> None:
    """Sort the list at ``pointer`` in place by the JSON text of each item's ``key`` field."""
    found = _parent_and_token(document, pointer) if pointer else None
    if found is None:
        raise NormalizationError(f"normalizer pointer {pointer} matches nothing")
    container, token = found
    items = container[token]
    if not isinstance(items, list):
        raise NormalizationError(f"unordered needs a list at {pointer}")
    for index, item in enumerate(items):
        if not (isinstance(item, Mapping) and key in item):
            raise NormalizationError(f"unordered key {key!r} is missing at {pointer}/{index}")
    items.sort(key=lambda item: json.dumps(item[key], ensure_ascii=False))


def normalize_document(document: Any, normalizers: Mapping[str, Any], *, window: Window) -> Any:
    """Normalize one document; every key is an RFC 6901 pointer from its root.

    The ``unordered`` collection rules sort their lists first, outermost pointer first; the field
    rules then apply to the sorted document.
    """
    out = copy.deepcopy(json_form(document))
    collections = {pointer: unordered_key(spec) for pointer, spec in normalizers.items()}
    for pointer, key in sorted(collections.items(), key=lambda item: item[0].count("/")):
        if key is not None:
            _sort_collection(out, pointer, key)
    ordinals = _Ordinals()
    _apply_rules(
        out,
        {pointer: spec for pointer, spec in normalizers.items() if collections[pointer] is None},
        window=window,
        ordinals=ordinals,
        sequence=False,
        allow_after=False,
        where_prefix="",
    )
    ordinals.write_ranks()
    return out


def _normalize_items(
    items: Sequence[Any],
    rules: Mapping[str, Any],
    *,
    window: Window,
    sequence: bool,
    allow_after: bool,
    where: str,
) -> list[Any]:
    """Normalize a sequence unit: rules are pointers relative to each item, in unit order."""
    out = [copy.deepcopy(json_form(item)) for item in items]
    ordinals = _Ordinals()
    monotonic: list[str] = []
    for index, item in enumerate(out):
        if not isinstance(item, Mapping | list):
            raise NormalizationError(f"{where}[{index}] must be an object")
        monotonic = _apply_rules(
            item,
            rules,
            window=window,
            ordinals=ordinals,
            sequence=sequence,
            allow_after=allow_after,
            where_prefix=f"{where}[{index}]",
        )
    if monotonic:
        _check_monotonic(out, monotonic, where)
    ordinals.write_ranks()
    return out


def normalize_captures(
    captures: Sequence[Mapping[str, Any]], normalizers: Mapping[str, Any], *, window: Window
) -> list[Any]:
    """Normalize one side-effect entry's captures, in capture order (always a sequence)."""
    return _normalize_items(
        captures,
        normalizers,
        window=window,
        sequence=True,
        allow_after=False,
        where="captures",
    )


def normalize_rows(
    rows: Sequence[Mapping[str, Any]],
    *,
    key: Sequence[str],
    order: str,
    normalizers: Mapping[str, str | Mapping[str, Any]],
    window: Window,
) -> list[dict[str, Any]]:
    """Normalize one db_delta table's rows.

    ``order`` must be declared: ``set`` sorts the rows by key first, and ``as_recorded`` keeps the
    given order, which is then a sequence for monotonic.
    """
    if order not in ORDER_MODES:
        raise NormalizationError(f"order {order!r} must be 'set' or 'as_recorded'")
    if not key:
        raise NormalizationError("a table needs a non-empty key")
    json_rows = [json_form(row) for row in rows]
    for row in json_rows:
        missing = [column for column in key if column not in row]
        if missing:
            raise NormalizationError(f"row lacks key column {missing[0]!r}")
    if order == "set":
        json_rows.sort(
            key=lambda row: [json.dumps(row[column], ensure_ascii=False) for column in key]
        )
    return normalize_images(json_rows, order=order, normalizers=normalizers, window=window)


def normalize_images(
    images: Sequence[Mapping[str, Any]],
    *,
    order: str,
    normalizers: Mapping[str, str | Mapping[str, Any]],
    window: Window,
) -> list[dict[str, Any]]:
    """Normalize one db_delta entry's row images as one unit, in the order given.

    The recorder passes an entry's images in one fixed order (added, removed, changed before,
    changed after), so every uuid_ordinal shares one counter across the entry. Only
    ``as_recorded`` allows monotonic, and its values run across the images in that order.
    """
    if order not in ORDER_MODES:
        raise NormalizationError(f"order {order!r} must be 'set' or 'as_recorded'")
    if order == "set" and any(_spec(spec)[0] == "monotonic" for spec in normalizers.values()):
        raise NormalizationError("monotonic needs as_recorded order")
    rules = {f"/{column}": spec for column, spec in normalizers.items()}
    return _normalize_items(
        list(images),
        rules,
        window=window,
        sequence=order == "as_recorded",
        allow_after=True,
        where="rows",
    )
