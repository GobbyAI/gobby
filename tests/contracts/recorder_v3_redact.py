"""Run-local secret registry and redaction for the pilot recorder.

The registry holds every secret a run mints or reads from its run home and every secret a
response returns, captured by the declared response fields before normalization. Each value is
replaced wherever it appears, in its raw, URL-encoded and base64 forms and, for a compound token,
by each dot-separated component. A value that the code forces below the minimum length is never
registered: it is confined to its listed fields and refused anywhere else.

A compound token's leading scheme label (``<name>-v<n>``) is public and the same for every token
of its kind, so it is not a component form.

A declared field selects one value by a JSON pointer, or every value under one key name at any
depth (``key``). A ``#password`` suffix on a pointer or a grant file leaf selects the decoded
password component of a URL, so only the password is registered and a redacted URL keeps its
shape. A field's route is one ``METHOD /path``, a route template whose ``{name}`` segments stand
for any one segment, or ``*`` for every route.
"""

from __future__ import annotations

import base64
import copy
import json
import re
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, quote, quote_plus, unquote, urlsplit

import psycopg
import yaml
from psycopg.conninfo import conninfo_to_dict

from tests.contracts import secret_dispositions
from tests.contracts.pilot_policy import route_matches

MIN_SECRET_CHARS = 24
MIN_COMPONENT_CHARS = 8
DENIED = "@denied@"
RUN_PLACEHOLDER = "@run@"
_SCHEME_LABEL = re.compile(r"[a-z][a-z0-9]*(-[a-z0-9]+)*-v[0-9]+")
BOOTSTRAP_NAME = "bootstrap.yaml"
CAPABILITY_KEY_NAME = "capability_signing_key"
KEK_NAME = ".secret_kek"
GRANT_FILE_NAME = "grant.json"
ANY_ROUTE = "*"
PASSWORD_COMPONENT = "password"
# A DSN is read in URI form when, after leading ASCII whitespace, it starts with any RFC 3986
# scheme and `://`, in any case and whether libpq would accept it or not, so a recorded case that
# writes an invalid DSN still has its password captured and every echo redacted. A keyword
# conninfo string starts with `key=`, so `://` inside a keyword value never reads as a URI.
DSN_LEADING_SPACE = " \t\n\r\x0b\x0c"
_DSN_URI_SCHEME = re.compile(r"[A-Za-z][A-Za-z0-9+.\-]*://")
_KIND_SEPARATORS = re.compile(r"[^a-z0-9]+")


class SecretTooShortError(ValueError):
    """A value offered to the registry is shorter than the minimum secret length."""


class ConfinedFieldMismatchError(ValueError):
    """A listed confined place holds a value other than the confined value the run holds."""


@dataclass(frozen=True)
class RegisteredSecret:
    """One registry entry: the kind its placeholder names, and the raw value."""

    kind: str
    value: str
    extra_forms: tuple[str, ...] = field(default=(), compare=False, repr=False)


def placeholder(kind: str) -> str:
    """The text that replaces every form of a registered value of this kind."""
    return f"@redacted:{kind}@"


def _base64_forms(raw: bytes) -> list[str]:
    standard = base64.b64encode(raw).decode()
    urlsafe = base64.urlsafe_b64encode(raw).decode()
    return [standard, standard.rstrip("="), urlsafe, urlsafe.rstrip("=")]


def _components(value: str) -> list[str]:
    if "." not in value or "://" in value or any(char.isspace() for char in value):
        return []
    parts = value.split(".")
    return [
        part
        for part in parts
        if len(part) >= MIN_COMPONENT_CHARS and not _SCHEME_LABEL.fullmatch(part)
    ]


def secret_forms(value: str) -> tuple[str, ...]:
    """Every form of one value that redaction replaces: raw, URL-encoded, base64, components."""
    forms = [
        value,
        quote(value, safe=""),
        quote(value),
        quote_plus(value),
        *_base64_forms(value.encode()),
        *_components(value),
    ]
    return tuple(dict.fromkeys(form for form in forms if form))


def _bytes_forms(raw: bytes) -> tuple[str, ...]:
    return tuple(dict.fromkeys([raw.hex(), *_base64_forms(raw)]))


class SecretRegistry:
    """The secrets of one run. It is held in memory only and never written to a file."""

    def __init__(self) -> None:
        self._entries: list[RegisteredSecret] = []
        self._confined: list[RegisteredSecret] = []
        self._ordered: list[tuple[str, str]] | None = None

    def register(self, value: str | bytes, kind: str) -> None:
        """Add one secret; raise SecretTooShortError for a value under the minimum length."""
        if isinstance(value, bytes | bytearray):
            raw = bytes(value)
            if len(raw.hex()) < MIN_SECRET_CHARS:
                raise SecretTooShortError(f"a {kind} value is shorter than the minimum")
            entry = RegisteredSecret(kind, raw.hex(), _bytes_forms(raw))
        else:
            if len(value) < MIN_SECRET_CHARS:
                raise SecretTooShortError(f"a {kind} value is shorter than the minimum")
            entry = RegisteredSecret(kind, value, secret_forms(value))
        if any(existing.value == entry.value for existing in self._entries):
            return
        self._entries.append(entry)
        self._ordered = None

    def confine(self, value: str, kind: str) -> None:
        """Hold a short value the code forces: replaced by field, refused everywhere else."""
        if not value:
            return
        forms = (value, *_base64_forms(value.encode()))
        self._confined.append(RegisteredSecret(kind, value, tuple(dict.fromkeys(forms))))

    def entries(self) -> tuple[RegisteredSecret, ...]:
        """Every registered value, in registration order."""
        return tuple(self._entries)

    def confined(self) -> tuple[RegisteredSecret, ...]:
        """Every confined value, in confinement order."""
        return tuple(self._confined)

    def _forms(self) -> list[tuple[str, str]]:
        if self._ordered is None:
            pairs = [(form, entry.kind) for entry in self._entries for form in entry.extra_forms]
            self._ordered = sorted(pairs, key=lambda pair: -len(pair[0]))
        return self._ordered

    def _redact_text(self, text: str) -> str:
        for form, kind in self._forms():
            if form in text:
                text = text.replace(form, placeholder(kind))
        return text

    def redact(self, value: Any) -> Any:
        """Return a copy of ``value`` with every form of every registered value replaced."""
        if isinstance(value, str):
            return self._redact_text(value)
        if isinstance(value, Mapping):
            return {key: self.redact(item) for key, item in value.items()}
        if isinstance(value, list | tuple):
            return [self.redact(item) for item in value]
        return value

    def redact_confined(self, answer: Any, fields: Sequence[Mapping[str, Any]]) -> Any:
        """Return a copy of ``answer`` with each listed confined place written as its placeholder.

        ``fields`` are the declared confined entries (``kind`` and ``places``); a place is a JSON
        pointer into the collected answer. An absent, null or empty place is left as it is, and a
        place holding any other value raises ConfinedFieldMismatchError. The value anywhere else
        is left for ``remaining_hits`` to refuse.
        """
        written = answer
        for spec in fields:
            kind = str(spec["kind"])
            held = {entry.value for entry in self._confined if entry.kind == kind}
            for place in spec.get("places", []):
                value = _pointer(written, str(place))
                if value is None or value == "":
                    continue
                if not isinstance(value, str) or value not in held:
                    raise ConfinedFieldMismatchError(
                        f"the confined {kind} place {place} holds another value"
                    )
                if written is answer:
                    written = copy.deepcopy(answer)
                _set_pointer(written, str(place), placeholder(kind))
        return written

    def remaining_hits(self, text: str) -> list[str]:
        """The kind of each registered or confined value still present in ``text``."""
        hits: list[str] = []
        for entry in (*self._entries, *self._confined):
            if any(form in text for form in entry.extra_forms):
                hits.append(entry.kind)
        return hits


def _pointer(document: Any, pointer: str) -> Any:
    node = document
    for raw in pointer.lstrip("/").split("/") if pointer else []:
        token = raw.replace("~1", "/").replace("~0", "~")
        if isinstance(node, Mapping) and token in node:
            node = node[token]
        elif isinstance(node, list) and token.isdigit() and int(token) < len(node):
            node = node[int(token)]
        else:
            return None
    return node


def _set_pointer(document: Any, pointer: str, value: Any) -> None:
    """Write ``value`` at a pointer that ``_pointer`` already resolved to a present value."""
    *parents, last = [
        raw.replace("~1", "/").replace("~0", "~") for raw in pointer.lstrip("/").split("/")
    ]
    node = document
    for token in parents:
        node = node[int(token)] if isinstance(node, list) else node[token]
    if isinstance(node, list):
        node[int(last)] = value
    else:
        node[last] = value


def _register_field(registry: SecretRegistry, value: Any, kind: str) -> None:
    """Register a present value; an absent, null or empty field carries no secret."""
    if value is None or value == "":
        return
    if not isinstance(value, str):
        value = json.dumps(value)
    registry.register(value, kind)


def _cookie_values(headers: Any) -> list[str]:
    if hasattr(headers, "get_list"):
        raw = headers.get_list("set-cookie")
    else:
        raw = [value for name, value in dict(headers or {}).items() if name.lower() == "set-cookie"]
    values: list[str] = []
    for header in raw:
        first = str(header).split(";", 1)[0]
        values.append(first.split("=", 1)[1] if "=" in first else "")
    return values


def capture_response_secrets(
    registry: SecretRegistry,
    response: Any,
    *,
    route: str,
    fields: Sequence[Mapping[str, Any]],
) -> None:
    """Register the secrets a raw response carries at its declared fields, before normalization.

    For an ``httpx.Response`` a pointer addresses its JSON body; for a collected answer
    (``{status, headers, body}``) it addresses the answer.
    """
    selected = [spec for spec in fields if _selects_route(str(spec.get("route", "")), route)]
    if not selected:
        return
    if hasattr(response, "headers") and hasattr(response, "content"):
        headers: Any = response.headers
        try:
            document: Any = response.json()
        except (ValueError, UnicodeDecodeError):
            document = None
    else:
        headers = response.get("headers", {}) if isinstance(response, Mapping) else {}
        document = response
    for spec in selected:
        kind = str(spec["kind"])
        if spec.get("cookies") is True or str(spec.get("header", "")).lower() == "set-cookie":
            for cookie in _cookie_values(headers):
                _register_field(registry, cookie, kind)
            continue
        if "key" in spec:
            for found_value in _keyed_values(document, str(spec["key"])):
                _register_field(registry, found_value, kind)
            continue
        pointer, _, part = str(spec["pointer"]).partition("#")
        value: Any = _url_component(_pointer(document, pointer), part)
        if "query" in spec and isinstance(value, str):
            found = parse_qs(urlsplit(value).query).get(str(spec["query"]), [])
            value = found[0] if found else None
        _register_field(registry, value, kind)


def registry_places(
    answer: Any,
    *,
    route: str,
    fields: Sequence[Mapping[str, Any]],
    confined: Sequence[Mapping[str, Any]],
) -> frozenset[str]:
    """The pointers of a redacted answer at which the registry wrote a declared placeholder.

    A pointer field of ``route`` counts when its place is exactly the kind's placeholder, or, for
    a component selector, holds it; a confined place counts when it is exactly the placeholder.
    A declared place that is present and empty carries no secret, so it counts too and stays
    empty; an absent or null one is still name redacted.
    """
    places: set[str] = set()
    for spec in fields:
        if "pointer" not in spec or not _selects_route(str(spec.get("route", "")), route):
            continue
        pointer, _, part = str(spec["pointer"]).partition("#")
        value, written = _pointer(answer, pointer), placeholder(str(spec["kind"]))
        if value == "" or (
            isinstance(value, str) and (value == written or (part != "" and written in value))
        ):
            places.add(pointer)
    for spec in confined:
        written = placeholder(str(spec["kind"]))
        places.update(
            str(place)
            for place in spec.get("places", [])
            if _pointer(answer, str(place)) == written
        )
    return frozenset(places)


def _selects_route(declared: str, route: str) -> bool:
    """Whether a field declared for ``declared`` applies to a response of ``route``."""
    if declared in (ANY_ROUTE, route):
        return True
    method, _, template = declared.partition(" ")
    sent_method, _, path = route.partition(" ")
    path = path.split("?", 1)[0]
    return "{" in template and method == sent_method and route_matches(template, path)


def _keyed_values(node: Any, key: str) -> list[Any]:
    """Every value stored under ``key`` at any depth of a JSON document."""
    found: list[Any] = []
    if isinstance(node, Mapping):
        for name, item in node.items():
            if name == key:
                found.append(item)
            else:
                found.extend(_keyed_values(item, key))
    elif isinstance(node, list | tuple):
        for item in node:
            found.extend(_keyed_values(item, key))
    return found


def _url_component(value: Any, part: str) -> Any:
    """The selected component of a value: the whole value, or a URL's decoded password."""
    if not part:
        return value
    if part != PASSWORD_COMPONENT:
        raise ValueError(f"unknown component selector #{part}")
    return dsn_password(value)


def _dsn_uri_rest(value: str) -> str | None:
    """What follows the ``scheme://`` a DSN starts with after leading space, or None."""
    stripped = value.lstrip(DSN_LEADING_SPACE)
    scheme = _DSN_URI_SCHEME.match(stripped)
    return stripped[scheme.end() :] if scheme else None


def dsn_password(value: Any) -> str | None:
    """The decoded password of a DSN in URL or libpq keyword form, or None when it has none."""
    if not isinstance(value, str):
        return None
    rest = _dsn_uri_rest(value)
    if rest is not None:
        authority = re.split(r"[/?#]", rest, maxsplit=1)[0]
        userinfo, at, _host = authority.rpartition("@")
        _user, colon, password = userinfo.partition(":")
        return unquote(password) if at and colon and password else None
    try:
        parsed = conninfo_to_dict(value)
    except psycopg.ProgrammingError:
        return None
    found = parsed.get("password")
    return str(found) if found else None


def _leaf(document: Any, leaf: str) -> Any:
    path, _, part = leaf.partition("#")
    node = document
    for token in path.split("."):
        if not isinstance(node, Mapping) or token not in node:
            return None
        node = node[token]
    return _url_component(node, part)


def grant_leaf_kind(leaf: str) -> str:
    """The placeholder kind of one grant file leaf: ``grant_`` and the leaf in snake case."""
    return "grant_" + _KIND_SEPARATORS.sub("_", leaf.lower()).strip("_")


def capture_grant_file(
    registry: SecretRegistry, path: Path, *, leaves: Sequence[str]
) -> dict[str, Any]:
    """Register a grant file's declared secret leaves and return its path-only capture."""
    if not path.is_file():
        return {"path": str(path), "present": False}
    document = json.loads(path.read_text())
    for leaf in leaves:
        _register_field(registry, _leaf(document, leaf), grant_leaf_kind(leaf))
    return {"path": str(path), "present": True}


def capture_grant_files(
    registry: SecretRegistry, run_home: Path, *, leaves: Sequence[str]
) -> list[dict[str, Any]]:
    """Register the declared secret leaves of every grant file under the run home.

    The daemon writes a grant file wherever it materializes an execution, so every file of that
    name under the run home is read; each capture is path-only.
    """
    if not run_home.is_dir():
        return []
    return [
        capture_grant_file(registry, path, leaves=leaves)
        for path in sorted(run_home.rglob(GRANT_FILE_NAME))
        if path.is_file()
    ]


def _read_bytes(path: Path) -> bytes | None:
    try:
        data = path.read_bytes()
    except (FileNotFoundError, NotADirectoryError):
        return None
    return data or None


def seed_from_run_home(registry: SecretRegistry, *, run_home: Path, database_url: str) -> None:
    """Register the run's database URL, every secret its run home holds, and an operator's
    FalkorDB password override, which the engines write into the run's secrets, before the
    start. The public test-stack default password is not a secret and is not registered.

    An override under the minimum length is too short to replace by substring, so it is
    confined with no declared place: a recording that holds it anywhere is refused."""
    from gobby.utils.local_token import derive_managed_signing_key
    from tests.contracts.recorder_v3_stores import (
        FALKOR_TEST_PASSWORD_DEFAULT,
        falkor_test_password,
    )

    registry.register(database_url, "database_url")
    falkor_password = falkor_test_password()
    if falkor_password != FALKOR_TEST_PASSWORD_DEFAULT:
        if len(falkor_password) < MIN_SECRET_CHARS:
            registry.confine(falkor_password, "falkordb_password")
        else:
            registry.register(falkor_password, "falkordb_password")
    bootstrap = run_home / BOOTSTRAP_NAME
    if bootstrap.is_file():
        loaded = yaml.safe_load(bootstrap.read_text()) or {}
        key = loaded.get("api_key") if isinstance(loaded, Mapping) else None
        if isinstance(key, str) and key:
            registry.register(key, "bootstrap_key")
            registry.register(derive_managed_signing_key(key), "managed_signing_key")
    for name, kind in ((CAPABILITY_KEY_NAME, "capability_signing_key"), (KEK_NAME, "secret_kek")):
        data = _read_bytes(run_home / name)
        if data is not None:
            text = _as_text(data)
            registry.register(text if text is not None else data, kind)
            if text is not None:
                registry.register(data, kind)
    from gobby.utils.break_glass import break_glass_path

    value = _read_bytes(break_glass_path(run_home))
    if value is not None and (text := _as_text(value)) is not None:
        registry.register(text.strip(), "break_glass")


def _as_text(data: bytes) -> str | None:
    """The stripped text of a file that is printable text of at least the minimum length."""
    try:
        text = data.decode("ascii").strip()
    except UnicodeDecodeError:
        return None
    if len(text) < MIN_SECRET_CHARS or not text.isprintable():
        return None
    return text


def denylist() -> dict[str, object]:
    """The column denylist the recorder applies, generated from the disposition table."""
    return secret_dispositions.recorder_denylist()
