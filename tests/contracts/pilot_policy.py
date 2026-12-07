"""The pilot send policy: the one check every recorder and replay request passes before a socket.

``check_send`` reads the fully materialized ``httpx.Request`` (placeholders substituted, recipe
and template headers merged, cookies assembled) and refuses it unless its destination is the
fixed loopback origin, its canonical path equals the case's declared path and matches an
inventory route, its effective credential equals the declared credential, and every inventory
rule for that route admits it. The inventory is data in ``pilot_policy.json``.

Run ``python -m tests.contracts.pilot_policy --landed-block`` to print the block generated from
the landed templates.
"""

from __future__ import annotations

import argparse
import json
import re
from collections.abc import Iterable, Iterator, Mapping, Sequence
from pathlib import Path, PurePosixPath
from typing import Any
from urllib.parse import unquote, urlsplit

import httpx
import jwt
import yaml

from gobby.servers import browser_sessions
from tests.contracts import pilot_family, v3_pins
from tests.contracts.comms.fake_edge import at_pointer

POLICY_PATH = Path(__file__).resolve().parent / "pilot_policy.json"
TEMPLATE_DIR = Path(__file__).resolve().parent / "v3" / "templates"
FAMILY_POLICY_DIR = Path(__file__).resolve().parent / "family_policy"
HOME_NAME = ".gobby-home"
AGENT_PREFIX = "gobby-agent-v1."
# The class B browser cookie prefix is the product's wire value; the harness holds no copy of it.
BROWSER_PREFIX = browser_sessions.PREFIX
SESSION_COOKIE = "gobby_session"
GRANT_HEADER = "x-gobby-runtime-grant"
BREAK_GLASS_HEADER = "x-gobby-break-glass"
SIGNED_PREFIX = "x-gobby-signed-"
RUN_HEADER = "x-gobby-agent-run-id"
SELECTOR_HEADERS = (
    "x-gobby-session-id",
    "x-gobby-agent-run-id",
    "x-gobby-managed-execution-id",
    "x-gobby-terminal-context",
)
CLIENT_HEADERS = frozenset(
    {"host", "accept", "accept-encoding", "connection", "user-agent", "content-length"}
)
CREDENTIAL_HEADERS = frozenset({"authorization", "cookie", GRANT_HEADER, BREAK_GLASS_HEADER})
PIPELINE_RUN_ROUTE = ("POST", "/api/pipelines/run")
PIPELINE_BODY_KEYS = frozenset({"name", "project_id", "inputs", "background"})
MCP_PROXY_SERVER = "gobby"
REST_TOOL_ROUTE = "/api/mcp/{server_name}/tools/{tool_name}"
BODY_TOOL_ROUTES = frozenset({"/api/mcp/tools/call", "/api/mcp/tools/schema"})
SERVER_LISTING_ROUTE = "/api/mcp/{server_name}/tools"
# Kinds a recipe builds to be refused; every other kind is an admitting credential.
REFUSING_KINDS = frozenset(
    {
        "none",
        "invalid",
        "session_unbound",
        "agent_run_unbound",
        "agent_run_expired",
        "cookie_revoked",
    }
)
SESSION_KINDS = frozenset({"session"})
# Kinds that carry no grant header. A grant route refuses them, so a refusal-only row sends them.
GRANTLESS_KINDS = frozenset({"session", "agent_run"})
# The effective classes that present a grant header: on a refusal-only row only a refusing form
# may present one.
GRANT_FORMS = frozenset({"grant", "grant_for", "grant_only"})
# The header an invalid form's recipe builds as its credential: only a case declaring that form
# may send it.
FORM_HEADERS = {"invalid:front_door_forged": "x-gobby-front-door"}
# The invalid forms whose recipe presents the operator bearer with a grant the daemon refuses:
# each is sent only as the grant class. Every other invalid form never presents the operator.
INVALID_GRANT_FORMS = frozenset(
    {
        "invalid:grant_tampered",
        "invalid:grant_wrong_deployment",
        "invalid:grant_wrong_schema",
        "invalid:grant_wrong_api_contract",
        "invalid:grant_stale_epoch",
        "invalid:grant_expired",
        "invalid:grant_revoked",
        "invalid:grant_wrong_capability",
    }
)
# The effective class each declared kind's recipe produces on the wire.
DECLARED_CLASS = {
    "none": "none",
    "operator": "operator",
    "grant": "grant",
    "break_glass": "break_glass",
    "cookie": "cookie",
    "cookie_revoked": "cookie",
    "browser": "browser",
    "api_key": "api_key",
    "machine": "api_key",
    "session": "agent_session",
    "session_unbound": "agent_session",
    "maintenance": "agent_session",
    "tool": "agent_session",
    "managed": "agent_session",
    "agent_run": "agent_run",
    "agent_run_unbound": "agent_run",
    "agent_run_expired": "agent_run",
    "signed": "signed",
    "grant_for": "grant_for",
}
# The one machine credential that presents the bootstrap bearer, admitted on the backend leg only.
BOOTSTRAP_MACHINE = "machine:bootstrap"
# A one-segment placeholder: ``{name}``, ``{name:converter}`` or ``*``. A ``{name:path}``
# converter instead spans one or more segments.
_SEGMENT = re.compile(r"\{[a-z_]+(?::[a-z]+)?\}|\*")
_PATH_SEGMENT = re.compile(r"\{[a-z_]+:path\}")
# Any ``{...:path}`` converter wherever it stands, whatever its name is spelled with.
_ANY_PATH_CONVERTER = re.compile(r"\{[^{}/]*:path\}")


class SendRefusedError(RuntimeError):
    """The policy refused a request; nothing was sent."""


class LivenessError(RuntimeError):
    """After an activation-route case the daemon is not the same live, healthy process."""


def load_policy(path: Path = POLICY_PATH) -> dict[str, Any]:
    """Read the inventory file."""
    document = json.loads(path.read_text())
    if not isinstance(document, dict):
        raise SendRefusedError(f"{path.name} must be a JSON object")
    return document


class FamilyPolicyError(ValueError):
    """A family policy file is malformed, or it admits a route the pilot does not restrict."""


FAMILY_REQUIRED_KEYS = frozenset({"family", "cannot_record", "admits"})
FAMILY_OPTIONAL_KEYS = frozenset(
    {
        "routes",
        "tools",
        "role_issuers",
        "signed_headers",
        "daemon_side",
        "pipelines",
        "issued_tokens",
    }
)
SIGNING_KINDS = ("hmac_sha256", "ed25519", "static_token")
SIGNING_ENCODINGS = ("hex", "base64")
# Every signed header declaration names these; a signing kind other than the static token also
# names what it signs, its value template and the signature's encoding.
_SIGNED_FIELDS = frozenset({"route", "header", "kind", "secret"})
_SIGNATURE_FIELDS = frozenset({"signs", "value", "encoding"})
# Every issued token declaration names these, and may name the claims it copies from the wire
# body. A provider presents its token as a bearer, and the issuer sets the time claims itself.
_ISSUED_FIELDS = frozenset(
    {"route", "header", "value", "key_set", "kid", "claims", "lifetime_seconds"}
)
_ISSUED_OPTIONAL = frozenset({"body_claims"})
ISSUED_HEADER = "Authorization"
ISSUED_VALUE = "Bearer {token}"
ISSUED_ALGORITHM = "RS256"
ISSUER_CLAIMS = frozenset({"iat", "nbf", "exp"})
_ADMITS_ENTRY = re.compile(r"([A-Z]+) (/\S*)")


def _admits_pair(entry: Any, name: str) -> tuple[str, str]:
    match = _ADMITS_ENTRY.fullmatch(entry) if isinstance(entry, str) else None
    if match is None:
        raise FamilyPolicyError(
            f"{name}: malformed admits entry {entry!r}; expected 'METHOD /route'"
        )
    return match.group(1), match.group(2)


def _pair_matches(pair: Mapping[str, Any], method: str, route: str) -> bool:
    template = str(pair.get("route"))
    return pair.get("method") == method and (template == route or route_matches(template, route))


def _path_span(parts: list[str]) -> tuple[list[str], list[str]] | None:
    """The segments before and after the first ``{name:path}`` segment, or None without one."""
    for index, part in enumerate(parts):
        if _PATH_SEGMENT.fullmatch(part) is not None:
            return parts[:index], parts[index + 1 :]
    return None


def _segments_overlap(first: list[str], second: list[str]) -> bool:
    return len(first) == len(second) and all(
        a == b or _SEGMENT.fullmatch(a) is not None or _SEGMENT.fullmatch(b) is not None
        for a, b in zip(first, second, strict=True)
    )


def _routes_overlap(left: str, right: str) -> bool:
    """Whether some path matches both routes: each segment is equal or a placeholder, and a
    path converter spans one or more segments. Two path converters overlap when the segments
    both routes fix before and after them agree."""
    first, second = left.split("/"), right.split("/")
    span, other = _path_span(first), _path_span(second)
    if span is None and other is None:
        return _segments_overlap(first, second)
    if span is None:
        first, second, span, other = second, first, other, span
    assert span is not None
    prefix, suffix = span
    if other is None:
        if len(second) < len(prefix) + 1 + len(suffix):
            return False
        return _segments_overlap(prefix, second[: len(prefix)]) and _segments_overlap(
            suffix, second[len(second) - len(suffix) :]
        )
    head = min(len(prefix), len(other[0]))
    tail = min(len(suffix), len(other[1]))
    return _segments_overlap(prefix[:head], other[0][:head]) and _segments_overlap(
        suffix[len(suffix) - tail :], other[1][len(other[1]) - tail :]
    )


def _covers_activation(policy: Mapping[str, Any], route: str) -> bool:
    """Whether ``route``, literally or as a template, reaches a route of the activation block,
    whatever the method: a family admit never applies there."""
    pairs = policy.get("routes", {}).get("activation", [])
    return any(_routes_overlap(str(pair.get("route")), route) for pair in pairs)


def _never_sent(policy: Mapping[str, Any], method: str, route: str) -> bool:
    return any(row.get("item") == f"{method} {route}" for row in policy.get("cannot_record", []))


def _check_admits(policy: Mapping[str, Any], admits: Any, name: str) -> None:
    """Refuse an admits list unless each entry names a route the pilot restricts."""
    if not isinstance(admits, list):
        raise FamilyPolicyError(f"{name}: admits must be a list")
    routes = policy.get("routes", {})
    for entry in admits:
        method, route = _admits_pair(entry, name)
        _check_converters(route, f"{name}: the admits entry {entry}")
        if _covers_activation(policy, route):
            raise FamilyPolicyError(
                f"{name}: {entry} names or covers an activation route, which the pilot restricts"
                " to a session credential; a family cannot admit it"
            )
        restricted = (
            any(_pair_matches(p, method, route) for p in routes.get("matrix_post_refusal_only", []))
            or _grant_status(policy, method, route) == "refusal_only"
            or _never_sent(policy, method, route)
        )
        if not restricted:
            raise FamilyPolicyError(
                f"{name}: the pilot does not restrict {entry}; nothing to admit"
            )


def _check_rows(rows: Any, name: str) -> None:
    if not isinstance(rows, list) or not all(
        isinstance(row, Mapping) and all(isinstance(row.get(k), str) for k in ("item", "owner"))
        for row in rows
    ):
        raise FamilyPolicyError(f"{name}: cannot_record must be a list of rows with item and owner")


def _check_converters(route: str, label: str) -> None:
    """Refuse a route template that holds more than one ``{...:path}`` converter anywhere:
    where one path converter ends and the next begins is not decided by the path. Refuse a
    single converter unless it is a whole segment named in lowercase letters and underscores,
    since route_matches matches no other placement."""
    converters = _ANY_PATH_CONVERTER.findall(route)
    if len(converters) > 1:
        raise FamilyPolicyError(f"{label} holds more than one path converter")
    if converters and not any(_PATH_SEGMENT.fullmatch(part) for part in route.split("/")):
        raise FamilyPolicyError(
            f"{label} holds a path converter that is not a whole segment named in lowercase"
            " letters and underscores"
        )


def _owning_family(case: str, families: Iterable[str]) -> str | None:
    """The longest of ``families`` whose name and an underscore prefix ``case`` with more
    after them, or None when none does."""
    owners = [
        family
        for family in families
        if case.startswith(f"{family}_") and len(case) > len(family) + 1
    ]
    return max(owners, key=len) if owners else None


def _check_role_issuers(
    listed: dict[str, str], document: Mapping[str, Any], name: str, families: frozenset[str]
) -> None:
    """Refuse a role issuers block that is not the pilot block's shape, that lists a case
    outside the file's family, or that lists a case under a second class.

    ``listed`` maps every case name already listed, by the pilot or an earlier family file, to
    its class; the block's names are added to it. A case belongs to the longest name among
    ``families`` and the file's own family that prefixes it.
    """
    block = document.get("role_issuers", {})
    if not isinstance(block, Mapping) or not all(
        isinstance(prefix, str)
        and prefix
        and isinstance(names, list)
        and all(isinstance(case, str) and case for case in names)
        for prefix, names in block.items()
    ):
        raise FamilyPolicyError(
            f"{name}: role_issuers must map each role class prefix to a list of case names"
        )
    family = str(document["family"])
    for prefix, names in block.items():
        for case in names:
            if _owning_family(case, families | {family}) != family:
                raise FamilyPolicyError(
                    f"{name}: role issuer {case} is outside the family {document['family']}"
                )
            if listed.setdefault(case, prefix) != prefix:
                raise FamilyPolicyError(
                    f"{name}: role issuer {case} is already listed under {listed[case]}"
                )


def _reserved_header(header: str) -> bool:
    """Whether the send policy classifies ``header`` itself, so no signer may set it. That covers
    the headers it admits only under a condition of its own (the forwarded-for header on a
    backend case, a forged credential form), which a declared signed name would admit on any."""
    lower = header.lower()
    return (
        lower in CLIENT_HEADERS
        or lower in CREDENTIAL_HEADERS
        or lower in SELECTOR_HEADERS
        or lower in FORM_HEADERS.values()
        or lower in {"content-type", "x-forwarded-for"}
        or lower.startswith(SIGNED_PREFIX)
    )


def _check_signed_declaration(
    seen: dict[str, set[Any]], label: str, declaration: Mapping[str, Any]
) -> None:
    kind = declaration.get("kind")
    if kind not in SIGNING_KINDS:
        raise FamilyPolicyError(f"{label} has an unknown signing kind {kind!r}")
    if not isinstance(declaration.get("header"), str) or not declaration["header"]:
        raise FamilyPolicyError(f"{label} names no header")
    secret = declaration.get("secret")
    if not isinstance(secret, str) or not secret:
        raise FamilyPolicyError(f"{label} names no daemon secret")
    match = _ADMITS_ENTRY.fullmatch(str(declaration.get("route")))
    if match is None or (match.group(1), match.group(2)) not in seen["routes"]:
        raise FamilyPolicyError(f"{label} signs a route outside the inventory")
    fields = _SIGNED_FIELDS if kind == "static_token" else _SIGNED_FIELDS | _SIGNATURE_FIELDS
    optional = set() if kind == "static_token" else {"timestamp_header"}
    if set(declaration) - fields - optional or fields - set(declaration):
        raise FamilyPolicyError(
            f"{label} must give {sorted(fields)} and may give only {sorted(optional)} besides"
        )
    if kind != "static_token" and not (
        isinstance(declaration["signs"], str)
        and isinstance(declaration["value"], str)
        and "{signature}" in declaration["value"]
        and declaration["encoding"] in SIGNING_ENCODINGS
    ):
        raise FamilyPolicyError(
            f"{label} must sign a text template into a value holding {{signature}}, encoded as"
            f" one of {list(SIGNING_ENCODINGS)}"
        )
    headers = [declaration["header"], declaration.get("timestamp_header", declaration["header"])]
    for header in headers:
        if not isinstance(header, str) or not header or _reserved_header(header):
            raise FamilyPolicyError(f"{label} sets a header the send policy classifies itself")
        if (match.group(0), header.lower()) in seen["signed.headers"]:
            raise FamilyPolicyError(f"{label} sets {header}, which its route already signs")
    seen["signed.headers"].update((match.group(0), header.lower()) for header in set(headers))
    if secret in seen["signed.secrets"]:
        raise FamilyPolicyError(f"{label} names the daemon secret {secret}, already declared")
    seen["signed.secrets"].add(secret)


def _check_signed_headers(
    seen: dict[str, set[Any]], document: Mapping[str, Any], name: str
) -> None:
    """Refuse a signed headers block unless each declaration names a known signing kind, a
    header the send policy does not classify itself, a daemon secret and a route in the
    inventory; a block name, a daemon secret and a header on one route are each declared once."""
    block = document.get("signed_headers", {})
    if not isinstance(block, Mapping) or not all(
        isinstance(entry, str) and entry and isinstance(declaration, Mapping)
        for entry, declaration in block.items()
    ):
        raise FamilyPolicyError(f"{name}: signed_headers must map block names to declarations")
    for entry, declaration in block.items():
        label = f"{name}: the signed header {entry}"
        if entry in seen["signed.blocks"]:
            raise FamilyPolicyError(f"{label} is already declared")
        seen["signed.blocks"].add(entry)
        _check_signed_declaration(seen, label, declaration)


def _check_issued_declaration(
    seen: dict[str, set[Any]], label: str, declaration: Mapping[str, Any]
) -> None:
    if set(declaration) - _ISSUED_FIELDS - _ISSUED_OPTIONAL or _ISSUED_FIELDS - set(declaration):
        raise FamilyPolicyError(
            f"{label} must give {sorted(_ISSUED_FIELDS)} and may give only"
            f" {sorted(_ISSUED_OPTIONAL)} besides"
        )
    match = _ADMITS_ENTRY.fullmatch(str(declaration["route"]))
    if match is None or (match.group(1), match.group(2)) not in seen["routes"]:
        raise FamilyPolicyError(f"{label} issues a token on a route outside the inventory")
    header, value = declaration["header"], declaration["value"]
    if not isinstance(header, str) or header.lower() != ISSUED_HEADER.lower():
        raise FamilyPolicyError(f"{label} presents its token other than as {ISSUED_HEADER}")
    if value != ISSUED_VALUE:
        raise FamilyPolicyError(f"{label} presents its token other than as {ISSUED_VALUE!r}")
    try:
        key_set = urlsplit(declaration["key_set"])
        https_host = key_set.scheme == "https" and bool(key_set.hostname)
    except (TypeError, AttributeError, ValueError):
        https_host = False
    if not https_host:
        raise FamilyPolicyError(f"{label} names a key set that is not an https URL with a host")
    if not isinstance(declaration["kid"], str) or not declaration["kid"]:
        raise FamilyPolicyError(f"{label} names no key id")
    claims = declaration["claims"]
    if not isinstance(claims, Mapping) or not all(isinstance(name, str) for name in claims):
        raise FamilyPolicyError(f"{label} is malformed: claims must map claim names to values")
    body_claims = declaration.get("body_claims", {})
    if not isinstance(body_claims, Mapping) or not all(
        isinstance(name, str) and isinstance(pointer, str) and pointer.startswith("/")
        for name, pointer in body_claims.items()
    ):
        raise FamilyPolicyError(
            f"{label} is malformed: body_claims must map claim names to JSON pointers"
        )
    if ISSUER_CLAIMS & (set(claims) | set(body_claims)):
        raise FamilyPolicyError(f"{label} must leave iat, nbf and exp to the issuer")
    lifetime = declaration["lifetime_seconds"]
    if not isinstance(lifetime, int) or isinstance(lifetime, bool) or lifetime <= 0:
        raise FamilyPolicyError(
            f"{label} is malformed: lifetime_seconds must be a positive whole number"
        )
    if match.group(0) in seen["issued.routes"]:
        raise FamilyPolicyError(
            f"{label} names {match.group(0)}, but its route already carries an issued token"
        )
    seen["issued.routes"].add(match.group(0))


def _check_issued_tokens(seen: dict[str, set[Any]], document: Mapping[str, Any], name: str) -> None:
    """Refuse an issued tokens block unless each declaration presents a bearer on a route in
    the inventory, names an https key set, a key id, the claims it always carries and a positive
    lifetime; a block name, and an issued token on one route, are each declared once."""
    block = document.get("issued_tokens", {})
    if not isinstance(block, Mapping) or not all(
        isinstance(entry, str) and entry and isinstance(declaration, Mapping)
        for entry, declaration in block.items()
    ):
        raise FamilyPolicyError(f"{name}: issued_tokens must map block names to declarations")
    for entry, declaration in block.items():
        label = f"{name}: the issued token {entry}"
        if entry in seen["issued.blocks"]:
            raise FamilyPolicyError(f"{label} is already declared")
        seen["issued.blocks"].add(entry)
        _check_issued_declaration(seen, label, declaration)


def signed_declarations(
    families: Mapping[str, Mapping[str, Any]], case: Mapping[str, Any], method: str, path: str
) -> list[tuple[str, Mapping[str, Any]]]:
    """The signed header declarations the case's own family makes for ``method path``."""
    document = families.get(str(case.get("family"))) if case.get("family") is not None else None
    found: list[tuple[str, Mapping[str, Any]]] = []
    for entry, declaration in (document or {}).get("signed_headers", {}).items():
        match = _ADMITS_ENTRY.fullmatch(str(declaration.get("route")))
        if match is not None and match.group(1) == method and route_matches(match.group(2), path):
            found.append((str(entry), declaration))
    return found


def role_issuers(
    policy: Mapping[str, Any], families: Mapping[str, Mapping[str, Any]]
) -> dict[str, list[str]]:
    """The pilot's role issuer block united with every family's block: each class prefix and
    the cases that issue it, each case once; the pilot block itself is left as it is."""
    merged = {prefix: list(names) for prefix, names in policy.get("role_issuers", {}).items()}
    for document in families.values():
        for prefix, names in document.get("role_issuers", {}).items():
            cases = merged.setdefault(prefix, [])
            for case in names:
                if case not in cases:
                    cases.append(case)
    return merged


def _family_blocks(document: Mapping[str, Any], section: str) -> dict[str, list[Any]]:
    """The family's ``section`` blocks under their effective names, ``<family>.<block>``."""
    family = str(document["family"])
    blocks = document.get(section, {})
    return {f"{family}.{block}": list(entries) for block, entries in blocks.items()}


def _check_inventory(
    seen: dict[str, set[Any]], document: Mapping[str, Any], name: str, policy: Mapping[str, Any]
) -> None:
    """Refuse a family block name, route pair or tool entry the inventory already holds."""
    fields = {"routes": ("method", "route"), "tools": ("server", "tool")}
    for section, (first, second) in fields.items():
        blocks = document.get(section, {})
        if not isinstance(blocks, Mapping) or not all(
            isinstance(entries, list)
            and all(isinstance(e, Mapping) and e.get(first) and e.get(second) for e in entries)
            for entries in blocks.values()
        ):
            raise FamilyPolicyError(f"{name}: {section} must map block names to {first} rows")
        for block, entries in _family_blocks(document, section).items():
            if block in policy.get(section, {}) or block in seen[f"{section}.blocks"]:
                raise FamilyPolicyError(f"{name}: the {section} block {block} already exists")
            seen[f"{section}.blocks"].add(block)
            for entry in entries:
                key = (str(entry[first]), str(entry[second]))
                label = f"{key[0]} {key[1]}" if section == "routes" else f"{key[0]}:{key[1]}"
                if section == "routes":
                    _check_converters(key[1], f"{name}: the routes block {block} route {label}")
                if section == "routes" and _covers_activation(policy, key[1]):
                    raise FamilyPolicyError(
                        f"{name}: {label} names or covers an activation route; only the pilot's"
                        " activation block can list one"
                    )
                if key in seen[section]:
                    raise FamilyPolicyError(f"{name}: {label} is already in the inventory")
                seen[section].add(key)


def load_family_policies(
    directory: Path | None = None,
    *,
    policy: Mapping[str, Any] | None = None,
    manifest_families: Iterable[str] | None = None,
) -> dict[str, dict[str, Any]]:
    """Every ``<family>.json`` in ``directory`` (the family policy directory by default),
    validated against the pilot policy and keyed by family.

    ``manifest_families`` are the family names a case can belong to (the committed v3
    manifest's families by default); a file's own family is always one of them. A case
    belongs to the longest of them that prefixes its name, so a file lists only its own
    cases. A route template in the pilot's routes or in a file's routes or admits holds at
    most one path converter, and that converter is a whole segment.
    """
    from tests.contracts.pilot_family_calls import check_family_calls

    directory = directory if directory is not None else FAMILY_POLICY_DIR
    policy = policy if policy is not None else load_policy()
    if manifest_families is None:
        manifest_families = pilot_family.manifest().get("families", {})
    names = frozenset(str(family) for family in manifest_families)
    for block, pair in _pairs(policy):
        route = str(pair.get("route"))
        _check_converters(route, f"{POLICY_PATH.name}: the routes block {block} route {route}")
    seen: dict[str, set[Any]] = {
        "routes": {(str(p["method"]), str(p["route"])) for _block, p in _pairs(policy)},
        "tools": set(_tool_entries(policy)),
        "routes.blocks": set(),
        "tools.blocks": set(),
        "signed.blocks": set(),
        "signed.secrets": set(),
        "signed.headers": set(),
        "issued.blocks": set(),
        "issued.routes": set(),
    }
    listed = {
        str(case): str(prefix)
        for prefix, names in policy.get("role_issuers", {}).items()
        for case in names
    }
    families: dict[str, dict[str, Any]] = {}
    paths = sorted(directory.glob("*.json")) if directory.is_dir() else []
    for path in paths:
        name = path.name
        try:
            document = json.loads(path.read_text())
        except ValueError as error:
            raise FamilyPolicyError(f"{name}: not valid JSON") from error
        if not isinstance(document, dict):
            raise FamilyPolicyError(f"{name}: a family policy file must be a JSON object")
        unknown = set(document) - FAMILY_REQUIRED_KEYS - FAMILY_OPTIONAL_KEYS
        if unknown:
            raise FamilyPolicyError(f"{name}: unknown key {sorted(unknown)}")
        missing = FAMILY_REQUIRED_KEYS - set(document)
        if missing:
            raise FamilyPolicyError(f"{name}: missing key {sorted(missing)}")
        family = document["family"]
        if family != path.stem:
            raise FamilyPolicyError(f"{name}: family {family!r} differs from the file stem")
        _check_rows(document["cannot_record"], name)
        _check_admits(policy, document["admits"], name)
        _check_inventory(seen, document, name, policy)
        _check_role_issuers(listed, document, name, names)
        check_family_calls(seen, document, name, policy)
        families[family] = document
    # A signed header or an issued token may sit on a route a later file lists, so both are
    # checked once every file's routes are in the inventory, still in file order.
    for path in paths:
        document = families[path.stem]
        _check_signed_headers(seen, document, path.name)
        _check_issued_tokens(seen, document, path.name)
    return families


def effective_policy(
    policy: Mapping[str, Any], families: Mapping[str, Mapping[str, Any]]
) -> Mapping[str, Any]:
    """The pilot policy with every family's routes and tools blocks merged in, under their
    family-prefixed names, and every family's daemon-side entries after the pilot's; the pilot
    policy itself is left as it is. A family's pipeline names stay with that family."""
    sections = ("routes", "tools", "daemon_side")
    if not any(document.get(key) for document in families.values() for key in sections):
        return policy
    merged = dict(policy)
    for section in ("routes", "tools"):
        blocks = dict(policy.get(section, {}))
        for document in families.values():
            blocks.update(_family_blocks(document, section))
        merged[section] = blocks
    merged["daemon_side"] = [*policy.get("daemon_side", [])] + [
        entry for document in families.values() for entry in document.get("daemon_side", [])
    ]
    return merged


def _family_admits(
    families: Mapping[str, Mapping[str, Any]], case: Mapping[str, Any], method: str, path: str
) -> bool:
    """Whether the case's own family lists ``method path`` in its admits."""
    document = families.get(str(case.get("family"))) if case.get("family") is not None else None
    if document is None:
        return False
    for entry in document.get("admits", []):
        entry_method, route = _admits_pair(entry, str(case.get("family")))
        if entry_method == method and route_matches(route, path):
            return True
    return False


def cannot_record_index(
    policy: Mapping[str, Any] | None = None,
    families: Mapping[str, Mapping[str, Any]] | None = None,
) -> list[dict[str, Any]]:
    """The pilot's cannot-record rows, then each family's rows tagged with its family."""
    policy = policy if policy is not None else load_policy()
    families = families if families is not None else load_family_policies(policy=policy)
    index = [dict(row) for row in policy.get("cannot_record", [])]
    for family, document in families.items():
        index.extend({**row, "family": family} for row in document.get("cannot_record", []))
    return index


def _refuse(case: Mapping[str, Any], why: str) -> SendRefusedError:
    return SendRefusedError(f"{case.get('name', '?')}: {why}")


def _declared_kind(credential: str) -> str:
    return credential.split(":", 1)[0]


def _operator_key(run_root: Path) -> str | None:
    bootstrap = run_root / HOME_NAME / "bootstrap.yaml"
    try:
        loaded = yaml.safe_load(bootstrap.read_text()) or {}
    except FileNotFoundError:
        return None
    key = loaded.get("api_key") if isinstance(loaded, Mapping) else None
    return key if isinstance(key, str) and key else None


def _session_cookie(header: str) -> str | None:
    """The ``gobby_session`` value of a Cookie header, or None when it sends no session cookie."""
    for part in header.split(";"):
        name, separator, value = part.strip().partition("=")
        if separator and name == SESSION_COOKIE:
            return value
    return None


def effective_credential(request: httpx.Request, *, run_root: Path) -> str:
    """Classify the credential the request's headers present; refuse a mixed or doubled one."""
    authorizations = request.headers.get_list("authorization")
    if len(authorizations) > 1:
        raise SendRefusedError("the request carries a second Authorization header")
    names = {name.lower() for name in request.headers}
    primary: list[str] = []
    bearer: str | None = None
    if authorizations:
        scheme, _, value = authorizations[0].partition(" ")
        if scheme.lower() != "bearer" or not value:
            primary.append("invalid")
        else:
            bearer = value
            if value == _operator_key(run_root):
                primary.append("operator")
            elif value.startswith(AGENT_PREFIX):
                primary.append("agent_run" if RUN_HEADER in names else "agent_session")
            elif value.startswith(BROWSER_PREFIX):
                primary.append("browser")
            elif value.startswith("gobby_"):
                primary.append("api_key")
            else:
                primary.append("invalid")
    cookie = _session_cookie(request.headers.get("cookie", ""))
    if cookie is not None:
        # The daemon reads a confined browser credential from the session cookie's value.
        primary.append("browser" if cookie.startswith(BROWSER_PREFIX) else "cookie")
    if BREAK_GLASS_HEADER in names:
        primary.append("break_glass")
    if any(name.startswith(SIGNED_PREFIX) for name in names):
        primary.append("signed")
    if len(primary) > 1:
        raise SendRefusedError(f"the request carries two credentials: {sorted(primary)}")
    found = primary[0] if primary else "none"
    if GRANT_HEADER in names:
        if found == "operator":
            return "grant"
        if found in ("agent_session", "agent_run") and bearer is not None:
            return "grant_for"
        return "grant_only"
    return found


def canonical_path(request: httpx.Request, *, origin: str) -> str:
    """The request's path as it will be written on the wire, refused unless canonical."""
    expected = httpx.URL(origin)
    url = request.url
    if url.scheme != "http" or url.host != "127.0.0.1" or url.port != expected.port:
        raise SendRefusedError("the destination is not the fixed loopback origin")
    if url.userinfo:
        raise SendRefusedError("the request target carries userinfo")
    raw = url.raw_path.decode("ascii", errors="replace").split("?", 1)[0]
    if not raw.startswith("/") or raw.startswith("//"):
        raise SendRefusedError("the request target is not origin-form")
    if re.search(r"%(2f|5c)", raw, re.IGNORECASE) or "\\" in raw:
        raise SendRefusedError("the path holds an encoded slash or a backslash")
    decoded = unquote(raw)
    if unquote(decoded) != decoded:
        raise SendRefusedError("the path changes under a second decoding")
    if any(ord(char) < 0x20 or ord(char) == 0x7F for char in decoded) or "@" in decoded:
        raise SendRefusedError("the path holds a control character or an at-sign")
    segments = decoded.split("/")[1:]
    if decoded != "/" and any(segment in ("", ".", "..") for segment in segments):
        raise SendRefusedError("the path holds an empty or dot segment")
    return decoded


def route_matches(template: str, path: str) -> bool:
    """Whether ``path`` matches ``template``: ``{name}``, ``{name:converter}`` and ``*`` each
    stand for one non-empty segment, and ``{name:path}`` for one or more of them."""
    left, right = template.split("/"), path.split("/")
    span = _path_span(left)
    if span is None:
        return _segments_match(left, right)
    prefix, suffix = span
    if len(right) < len(prefix) + 1 + len(suffix):
        return False
    middle = right[len(prefix) : len(right) - len(suffix)]
    return (
        _segments_match(prefix, right[: len(prefix)])
        and _segments_match(suffix, right[len(right) - len(suffix) :])
        and all(value != "" for value in middle)
    )


def _segments_match(template: list[str], values: list[str]) -> bool:
    return len(template) == len(values) and all(
        (_SEGMENT.fullmatch(part) is not None and value != "") or part == value
        for part, value in zip(template, values, strict=True)
    )


def route_shape(path: str) -> str:
    """Which tool-carrying shape a canonical path has, decided by the path alone."""
    if path == "/mcp" or path in BODY_TOOL_ROUTES:
        return path
    if route_matches(REST_TOOL_ROUTE, path):
        return REST_TOOL_ROUTE
    if route_matches(SERVER_LISTING_ROUTE, path) and path not in BODY_TOOL_ROUTES:
        return SERVER_LISTING_ROUTE
    return path


def _pairs(policy: Mapping[str, Any]) -> Iterator[tuple[str, Mapping[str, Any]]]:
    for block, pairs in policy.get("routes", {}).items():
        for pair in pairs:
            yield block, pair


def _matching_pairs(
    policy: Mapping[str, Any], method: str, path: str
) -> list[tuple[str, Mapping[str, Any]]]:
    found: list[tuple[str, Mapping[str, Any]]] = []
    for block, pair in _pairs(policy):
        if not route_matches(str(pair["route"]), path):
            continue
        if pair["method"] == method or (method == "OPTIONS" and block != "activation"):
            found.append((block, pair))
    return found


def _json_body(request: httpx.Request) -> Any:
    content = request.content
    if not content:
        return None
    try:
        return json.loads(content)
    except ValueError as error:
        raise SendRefusedError("the request body is not JSON") from error


WRITE_METHODS = ("POST", "PUT", "PATCH", "DELETE")
MULTIPART_TYPE = "multipart/form-data"


def _write_body(
    request: httpx.Request, case: Mapping[str, Any], run_root: Path, policy: Mapping[str, Any]
) -> Any:
    """A write request's JSON body; a multipart/form-data body is checked part by part instead,
    with the policy's reviewed part exemptions.

    The body is parsed as JSON only under a JSON content type, and any other content type is
    refused. ``read`` keeps a streamed body replayable, so the transport sends the same bytes.
    """
    request.read()
    if not request.content:
        return None
    media, _, params = request.headers.get("content-type", "").partition(";")
    media = media.strip().lower()
    if media == "application/json" or (
        media.startswith("application/") and media.endswith("+json")
    ):
        return _json_body(request)
    if media == MULTIPART_TYPE:
        # Imported here: the multipart check imports this module's refusal type.
        from tests.contracts.pilot_policy_multipart import check_multipart_body, load_part_allowed

        operator = _operator_key(run_root)
        check_multipart_body(
            request.content,
            params,
            case=case,
            run_root=run_root,
            operator=operator,
            allowed=load_part_allowed(policy),
        )
        return None
    raise _refuse(
        case, f"the write body's content type {media or '(none)'} is not JSON or multipart"
    )


def _tool_entries(policy: Mapping[str, Any]) -> set[tuple[str, str]]:
    return {
        (str(entry["server"]), str(entry["tool"]))
        for entries in policy.get("tools", {}).values()
        for entry in entries
    }


def _check_tool(policy: Mapping[str, Any], server: str, tool: str, case: Mapping[str, Any]) -> None:
    if (server, tool) in _tool_entries(policy):
        return
    discovery = policy.get("discovery_refusals", {})
    if server in discovery.get("servers", []):
        return
    if [server, tool] in discovery.get("tools", []):
        return
    raise _refuse(case, f"the tool {server}:{tool} is not in the inventory")


def _inner_calls(path: str, route: str, body: Any) -> Iterator[tuple[str, str, Mapping[str, Any]]]:
    """The (server, tool, arguments) a tool route or a /mcp request carries."""
    if route == REST_TOOL_ROUTE:
        parts = path.split("/")
        yield parts[3], parts[5], body if isinstance(body, Mapping) else {}
    elif route in BODY_TOOL_ROUTES and isinstance(body, Mapping):
        arguments = body.get("arguments", {})
        yield str(body.get("server_name")), str(body.get("tool_name")), arguments or {}
    elif route == "/mcp" and isinstance(body, Mapping) and body.get("method") == "tools/call":
        params = body.get("params", {})
        name = str(params.get("name"))
        arguments = params.get("arguments", {}) or {}
        yield MCP_PROXY_SERVER, name, arguments
        if name in ("call_tool", "get_tool_schema"):
            inner = arguments.get("arguments", {}) if name == "call_tool" else {}
            yield str(arguments.get("server_name")), str(arguments.get("tool_name")), inner or {}


def _strings(node: Any) -> Iterator[str]:
    if isinstance(node, str):
        yield node
    elif isinstance(node, Mapping):
        for value in node.values():
            yield from _strings(value)
    elif isinstance(node, list):
        for value in node:
            yield from _strings(value)


def _check_paths(arguments: Mapping[str, Any], run_root: Path, case: Mapping[str, Any]) -> None:
    root = run_root.resolve()
    for key, value in arguments.items():
        candidates = list(_strings(value))
        for text in candidates:
            path_like = key.endswith("_path") or text.startswith("/")
            if not path_like:
                continue
            if ".." in PurePosixPath(text).parts:
                raise _refuse(case, f"the argument {key} has a parent segment")
            if text.startswith("/") and not Path(text).resolve().is_relative_to(root):
                raise _refuse(case, f"the argument {key} lies outside the run root")
            if key.endswith("_path") and not text.startswith("/"):
                raise _refuse(case, f"the argument {key} is not an absolute run path")


def _check_headers(
    request: httpx.Request,
    case: Mapping[str, Any],
    policy: Mapping[str, Any],
    landed: bool,
    signed: frozenset[str] = frozenset(),
) -> None:
    allowed = {str(name).lower() for name in policy.get("header_overrides", [])}
    if landed:
        allowed |= {str(name).lower() for name in policy.get("landed", {}).get("headers", [])}
    if case.get("target") != "backend":
        allowed.discard("x-forwarded-for")
    template = (case.get("request") or {}).get("headers") or {}
    for name in template:
        if str(name).lower() not in allowed:
            raise _refuse(case, f"the template header {name} is not a listed override")
    form_header = FORM_HEADERS.get(str(case.get("credential", "none")))
    for name in request.headers:
        lower = name.lower()
        if lower in CLIENT_HEADERS or lower in CREDENTIAL_HEADERS or lower in allowed:
            continue
        if lower == form_header or lower in signed:
            continue
        if lower.startswith(SIGNED_PREFIX) or lower in SELECTOR_HEADERS or lower == "content-type":
            continue
        if lower in {str(sent).lower() for sent in policy.get("sender_headers", [])}:
            continue
        raise _refuse(case, f"the header {name} is not a listed override")


def _check_credential(declared: str, effective: str, case: Mapping[str, Any]) -> None:
    kind = _declared_kind(declared)
    if kind == "invalid":
        if declared in INVALID_GRANT_FORMS:
            if effective != "grant":
                raise _refuse(
                    case, f"the headers present {effective}, the case declares {declared}"
                )
            return
        if effective in ("operator", "grant"):
            raise _refuse(case, "an invalid form presents the operator key")
        return
    expected = DECLARED_CLASS.get(kind)
    if expected is None:
        raise _refuse(case, f"the credential {declared} is not a known kind")
    if declared == BOOTSTRAP_MACHINE and case.get("target") == "backend":
        # The bootstrap key is the operator's key: on the backend leg it is presented as such.
        expected = DECLARED_CLASS["operator"]
    if effective != expected:
        raise _refuse(case, f"the headers present {effective}, the case declares {declared}")


def _issued_declaration(
    families: Mapping[str, Mapping[str, Any]], case: Mapping[str, Any], method: str, path: str
) -> Mapping[str, Any] | None:
    """The issued token declaration the case's credential names, when the case's own family
    declares it on ``method path``; None otherwise."""
    label = str(case.get("credential", "")).partition(":")[2]
    document = families.get(str(case.get("family"))) if case.get("family") is not None else None
    declaration = (document or {}).get("issued_tokens", {}).get(label)
    if not isinstance(declaration, Mapping):
        return None
    match = _ADMITS_ENTRY.fullmatch(str(declaration.get("route")))
    if match is None or match.group(1) != method or not route_matches(match.group(2), path):
        return None
    return declaration


def _presents_issued_token(request: httpx.Request, declaration: Mapping[str, Any]) -> bool:
    """Whether the request's bearer has the declared shape: an RS256 token under the declared
    key id that carries every declared claim, and each body claim equal to the wire body's
    value at its pointer. The send policy holds no run key, so the signature is not checked
    here; the daemon checks it against the key set the provider edge serves."""
    prefix, _, suffix = ISSUED_VALUE.partition("{token}")
    value = request.headers.get(ISSUED_HEADER, "")
    if not value.startswith(prefix) or not value.endswith(suffix):
        return False
    token = value[len(prefix) : len(value) - len(suffix)]
    try:
        header = jwt.get_unverified_header(token)
        claims = jwt.decode(token, options={"verify_signature": False})
    except jwt.InvalidTokenError:
        return False
    if header.get("alg") != ISSUED_ALGORITHM or header.get("kid") != declaration["kid"]:
        return False
    if any(claims.get(name) != claim for name, claim in declaration["claims"].items()):
        return False
    body_claims: Mapping[str, str] = declaration.get("body_claims", {})
    if not body_claims:
        return True
    try:
        document = json.loads(request.content)
    except ValueError:
        return False
    return all(
        name in claims and claims[name] == at_pointer(document, pointer)
        for name, pointer in body_claims.items()
    )


def _check_issued(
    request: httpx.Request,
    case: Mapping[str, Any],
    families: Mapping[str, Mapping[str, Any]],
    method: str,
    path: str,
    effective: str,
) -> None:
    """Refuse an issued credential unless the case's own family declares it on this route and
    the request presents that declaration's bearer. The bearer's wire class stays invalid: it
    is admitted only here, never as a daemon credential."""
    declared = str(case.get("credential"))
    declaration = _issued_declaration(families, case, method, path)
    if declaration is None:
        raise _refuse(
            case,
            f"the credential {declared} is not declared on {method} {path} for the family"
            f" {case.get('family')}",
        )
    if effective != "invalid" or not _presents_issued_token(request, declaration):
        raise _refuse(
            case, f"the {ISSUED_HEADER} header is not the token the credential {declared} declares"
        )


def _check_mcp(
    request: httpx.Request, case: Mapping[str, Any], policy: Mapping[str, Any], declared: str
) -> None:
    block = policy.get("mcp_credentials", {})
    kind = _declared_kind(declared)
    exception = block.get("exceptions", {}).get(str(case.get("name")))
    if exception is not None and kind == exception:
        return
    if kind not in block.get("credentials", []):
        raise _refuse(case, f"/mcp admits only {block.get('credentials')}")
    if not block.get("selector_headers", False):
        names = {name.lower() for name in request.headers}
        if names & set(SELECTOR_HEADERS):
            raise _refuse(case, "/mcp refuses the session selector headers")


def _check_pipeline(
    body: Any,
    case: Mapping[str, Any],
    policy: Mapping[str, Any],
    families: Mapping[str, Mapping[str, Any]],
) -> None:
    from tests.contracts.pilot_family_calls import admitted_pipelines
    from tests.contracts.recorder_v3_seeds import case_project_id

    if not isinstance(body, Mapping) or not set(body) <= PIPELINE_BODY_KEYS:
        raise _refuse(case, "the pipeline run body holds an unlisted key")
    if body.get("name") not in admitted_pipelines(policy, families, case):
        raise _refuse(case, "the pipeline run names no listed pipeline")
    if body.get("project_id") != case_project_id(str(case.get("name"))):
        raise _refuse(case, "the pipeline run names another project")


def _grant_status(policy: Mapping[str, Any], method: str, path: str) -> str | None:
    for row in policy.get("grant_status", []):
        if row.get("method") == method and route_matches(str(row.get("route")), path):
            return str(row.get("status"))
    return None


def _landed_pairs(policy: Mapping[str, Any], method: str, path: str) -> bool:
    routes = policy.get("landed", {}).get("routes", [])
    return any(pair["method"] == method and pair["route"] == path for pair in routes)


def check_send(
    request: httpx.Request,
    *,
    case: Mapping[str, Any],
    run_root: Path,
    origin: str,
    policy: Mapping[str, Any] | None = None,
    families: Mapping[str, Mapping[str, Any]] | None = None,
) -> None:
    """Refuse ``request`` with SendRefusedError unless the policy admits it for ``case``.

    ``families`` are the loaded family policy files (read from the family policy directory when
    None). Their routes and tools join the inventory; a family's admits entry lets a success
    through a route the pilot restricts, for a case of that family only. On a path the
    activation block covers, only that block's pairs count: no family admit or other block
    reaches it.
    """
    policy = policy if policy is not None else load_policy()
    families = families if families is not None else load_family_policies(policy=policy)
    policy = effective_policy(policy, families)
    method = request.method.upper()
    path = canonical_path(request, origin=origin)
    declared_request = case.get("request") or {}
    declared_path = declared_request.get("path")
    if declared_path is not None and unquote(str(declared_path)) != path:
        raise _refuse(case, "the canonical path differs from the declared path")
    declared = str(case.get("credential", "none"))
    effective = effective_credential(request, run_root=run_root)
    if _declared_kind(declared) == "issued":
        _check_issued(request, case, families, method, path, effective)
    else:
        _check_credential(declared, effective, case)
    landed = str(case.get("name")) in policy.get("landed", {}).get("cases", [])
    signed = frozenset(
        str(header).lower()
        for _entry, declaration in signed_declarations(families, case, method, path)
        for header in (declaration["header"], declaration.get("timestamp_header"))
        if header
    )
    _check_headers(request, case, policy, landed, signed)
    body = _write_body(request, case, run_root, policy) if method in WRITE_METHODS else None
    if landed and _landed_pairs(policy, method, path):
        tools = {(str(t["server"]), str(t["tool"])) for t in policy["landed"].get("tools", [])}
        for server, tool, _arguments in _inner_calls(path, route_shape(path), body):
            if (server, tool) not in tools:
                raise _refuse(case, f"the landed tool {server}:{tool} is not in the landed block")
        return
    on_activation = _covers_activation(policy, path)
    admitted = _family_admits(families, case, method, path) and not on_activation
    matches = _matching_pairs(policy, method, path)
    if on_activation:
        matches = [(block, pair) for block, pair in matches if block == "activation"]
    if not matches and not admitted:
        raise _refuse(case, f"{method} {path} is not in the inventory")
    blocks = {block for block, _pair in matches}
    kind = _declared_kind(declared)
    if "activation" in blocks and kind not in SESSION_KINDS:
        raise _refuse(case, "an activation route admits only a session credential")
    refusal_only = "matrix_post_refusal_only" in blocks or (
        _grant_status(policy, method, path) == "refusal_only"
    )
    if refusal_only and kind not in REFUSING_KINDS and not admitted:
        # The grant layer decides these rows: a grantless session or run kind is refused there.
        if kind not in GRANTLESS_KINDS or effective in GRANT_FORMS:
            raise _refuse(case, "a refusal-only row admits refusing or grantless credentials only")
    if path in policy.get("mcp_credentials", {}).get("paths", []):
        _check_mcp(request, case, policy, declared)
    route = route_shape(path)
    if route == "/mcp" and method == "POST" and not isinstance(body, Mapping):
        raise _refuse(case, "a /mcp body that is not one JSON-RPC object is refused")
    if (method, path) == PIPELINE_RUN_ROUTE:
        _check_pipeline(body, case, policy, families)
    if route == SERVER_LISTING_ROUTE:
        server = path.split("/")[3]
        servers = {server_name for server_name, _tool in _tool_entries(policy)}
        if server not in servers and server not in policy.get("discovery_refusals", {}).get(
            "servers", []
        ):
            raise _refuse(case, f"the server listing {server} is not in the inventory")
    for server, tool, arguments in _inner_calls(path, route, body):
        _check_tool(policy, server, tool, case)
        if isinstance(arguments, Mapping):
            _check_paths(arguments, run_root, case)


def is_activation_pair(method: str, path: str, policy: Mapping[str, Any] | None = None) -> bool:
    """Whether ``method path`` is a pair of the activation block."""
    policy = policy if policy is not None else load_policy()
    pairs = policy.get("routes", {}).get("activation", [])
    return any(_pair_matches(pair, method.upper(), path) for pair in pairs)


def check_activation_liveness(
    *, expected_pid: int, pid: int, alive: bool, auth_status: int
) -> None:
    """Raise LivenessError unless the daemon kept its pid, is alive and answers auth status 200."""
    if pid != expected_pid:
        raise LivenessError(f"the daemon pid changed from {expected_pid} to {pid}")
    if not alive:
        raise LivenessError("the daemon process is not alive")
    if auth_status != 200:
        raise LivenessError(f"GET /api/auth/status answered {auth_status}")


def _mcp_rest_route(invocation: Mapping[str, Any]) -> str:
    return f"/api/mcp/{invocation['server']}/tools/{invocation['tool']}"


def landed_templates() -> list[Path]:
    """The templates of the landed cases; a pilot family's templates are checked by its tests."""
    landed = set(v3_pins.LANDED)
    return [path for path in sorted(TEMPLATE_DIR.glob("*.json")) if path.name in landed]


def landed_block() -> dict[str, Any]:
    """The inventory block generated from the landed templates."""
    cases: list[str] = []
    routes: set[tuple[str, str]] = set()
    tools: set[tuple[str, str]] = set()
    frame_types: set[str] = set()
    argv: list[list[str]] = []
    headers: set[str] = set()
    for path in landed_templates():
        template = json.loads(path.read_text())
        cases.append(str(template["name"]))
        for step in template.get("seed", []) or []:
            seed = step.get("http")
            if seed is not None:
                routes.add((seed["method"], seed["path"]))
                headers.update(seed.get("headers", {}))
        kind = template.get("kind")
        if kind == "http":
            request = template["request"]
            routes.add((request["method"], request["path"]))
            headers.update(request.get("headers", {}))
        elif kind == "mcp":
            invocation = template["invocation"]
            tools.add((invocation["server"], invocation["tool"]))
            if invocation.get("transport") == "rest":
                routes.add(("POST", _mcp_rest_route(invocation)))
            elif invocation.get("transport") == "http":
                routes.add(("POST", "/mcp"))
                tools.add((MCP_PROXY_SERVER, invocation["tool"]))
        elif kind == "ws":
            for frame in template["invocation"]["frames"]:
                frame_types.add(str(json.loads(frame).get("type")))
        elif kind == "cli":
            entry = list(template["invocation"]["argv"])
            if entry not in argv:
                argv.append(entry)
    return {
        "cases": sorted(cases),
        "routes": [{"method": method, "route": route} for method, route in sorted(routes)],
        "tools": [{"server": server, "tool": tool} for server, tool in sorted(tools)],
        "ws_frame_types": sorted(frame_types),
        "cli_argv": sorted(argv),
        "headers": sorted(headers),
    }


def main(argv: Sequence[str] | None = None) -> int:
    """Print the landed block as JSON."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--landed-block", action="store_true")
    args = parser.parse_args(argv)
    if args.landed_block:
        print(json.dumps(landed_block(), indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
