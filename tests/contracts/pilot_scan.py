"""Corpus scan and pilot lint.

The scan reads every data file (``.json``, ``.sql``, ``.csv``, ``.yaml``, ``.md``) under every
directory the one writer can target and names each refused shape it finds: credential prefixes,
bearer and cookie text, a database URL or keyword that carries a password, the test hub's fixed
password as a whole word or in a known encoded form, credential header names, every value of the
secret-seal vector, host paths, and the proof-value shape. A finding names the file, the pointer
and the shape, never the matched value. The pilot lint checks a pilot case's own rules.

The proof-value detector reads maximal runs of ``[A-Za-z0-9_-]``: a run of exactly 43
characters, or a longer run holding an uppercase letter, is a hit unless a reviewed
``proof_shape_allowed`` entry admits that exact value at that exact file and pointer.
"""

from __future__ import annotations

import base64
import fnmatch
import hashlib
import json
import re
from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass
from functools import cache
from pathlib import Path
from typing import Any

from gobby.servers.browser_sessions import PREFIX as BROWSER_COOKIE_PREFIX
from tests.contracts.comms.credential_scan import find_credential_shapes
from tests.fixtures.hub_guard import TEST_HUB_DBNAME, TEST_HUB_PORTS, TEST_HUB_USER

CONTRACTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = CONTRACTS_DIR.parents[1]
SEAL_VECTOR = REPO_ROOT / "crates/gruntime/tests/fixtures/secret_seal_vector.json"
DATA_SUFFIXES = frozenset({".json", ".sql", ".csv", ".yaml", ".md"})
PROOF_LENGTH = 43
_RUN = re.compile(r"[A-Za-z0-9_-]+")
_SHA256 = re.compile(r"[0-9a-f]{64}")
CREDENTIAL_HEADERS = (
    "authorization",
    "cookie",
    "set-cookie",
    "x-gobby-front-door",
    "x-gobby-break-glass",
    "x-gobby-runtime-grant",
)
_PASSWORD = re.escape(TEST_HUB_USER)
# The placeholder's own text is matched case-sensitively; only the percent escapes fold case.
_PLACEHOLDER = r"@(?-i:redacted:[a-z0-9_]+)@"
_ENCODED_PLACEHOLDER = r"(?:@|%40)(?-i:redacted)(?::|%3a)(?-i:[a-z0-9_]+)(?:@|%40)"
_QUOTES = ("'", '"', r"\\\"")
_ENCODED_QUOTES = (*_QUOTES, "%27", "%22")
# The quote that ends a JSON string, or the escaped one that ends a string inside a JSON string,
# counts as the end of the text only when JSON structure or the end of the text follows it.
_STRING_END = r"(?:\"|\\\")(?=[\s,}\]]|$)"


def _keyword_password(
    key: str, held: str, quotes: Sequence[str], space: str, parameter_end: str
) -> re.Pattern[str]:
    """A keyword-DSN password that is neither empty nor exactly one placeholder.

    libpq skips whitespace on both sides of ``=``, so whitespace does not end an empty value.
    The value is admitted only when the text or the parameter (``parameter_end``) ends there, or
    when it is exactly one placeholder, bare or inside one pair of quotes, followed by whitespace,
    one of those ends or the end of the enclosing JSON string (``_STRING_END``). A quote right
    after ``=`` never ends an empty value, because libpq reads it as the password. Any other value,
    quoted or not, and any text joined to a placeholder, a single quote, a percent-encoded quote
    or a raw ``&`` of the plain form included, is a password.
    """
    quoted = "|".join(f"{q}(?:{held})?{q}" for q in quotes)
    empty_end = rf"(?:{parameter_end}$)"
    end = rf"(?:{empty_end}|{_STRING_END})"
    whole = rf"(?:{space})*(?:{empty_end}|(?:{held}|{quoted})(?:{space}|{end}))"
    return re.compile(rf"{key}(?!{whole})", re.IGNORECASE)


TEXT_SHAPES: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("agent_token", re.compile(r"gobby-agent-v1\.")),
    ("browser_token", re.compile(re.escape(BROWSER_COOKIE_PREFIX))),
    ("api_key", re.compile(r"(?<![A-Za-z0-9])gobby_[A-Za-z0-9]{32,}")),
    ("session_cookie", re.compile(r"gobby_session=")),
    ("bearer", re.compile(r"Bearer\s+(?!@)[A-Za-z0-9._~+/=-]+")),
    ("set_cookie", re.compile(r"set-cookie", re.IGNORECASE)),
    ("database_url_password", re.compile(r"postgres(?:ql)?://[^\s:/@\"']+:(?!@)[^\s@\"'/]+@")),
    # A keyword DSN whose whole password the registry wrote as its placeholder holds no secret.
    ("libpq_password", _keyword_password(r"password\s*=", _PLACEHOLDER, _QUOTES, r"\s", "")),
    ("hub_password", re.compile(rf"(?<![A-Za-z0-9_]){_PASSWORD}(?![A-Za-z0-9_])")),
    ("hub_password_encoded", re.compile(rf"%3a{_PASSWORD}%40", re.IGNORECASE)),
    ("hub_password_encoded", re.compile(rf"%253a{_PASSWORD}%2540", re.IGNORECASE)),
    (
        "encoded_database_url_password",
        re.compile(r"postgres(?:ql)?%3a%2f%2f[^\s\"'%]+%3a(?!%40)[^\s\"']*?%40", re.IGNORECASE),
    ),
    (
        "encoded_libpq_password",
        # In the encoded form a raw ``&`` ends the outer parameter, so it ends the value too.
        _keyword_password(
            r"password(?:\s|%20)*%3d", _ENCODED_PLACEHOLDER, _ENCODED_QUOTES, r"\s|%20", "&|"
        ),
    ),
    (
        "credential_header",
        re.compile(
            r"\"(?:authorization|cookie|x-gobby-front-door|x-gobby-break-glass"
            r"|x-gobby-runtime-grant|x-gobby-signed-[a-z0-9-]+)\"\s*:",
            re.IGNORECASE,
        ),
    ),
    (
        "host_path",
        re.compile(
            r"/Users/|/home/|/private/|/var/folders/|(?<![A-Za-z0-9])[A-Za-z]:\\\\?[A-Za-z]"
        ),
    ),
    (
        "secret_key",
        re.compile(
            r"\"[A-Za-z_]*(?:api_key|apikey|client_secret|private_key"
            r"|access_token|refresh_token)\"\s*:\s*\"(?!@|\$secret:)[^\"]+\""
        ),
    ),
)


class PolicyFileError(ValueError):
    """A block of the policy file breaks its declared form."""


@dataclass(frozen=True)
class ProofShapeEntry:
    """One reviewed exemption: the exact file, the exact pointer and the value's digest."""

    file: str
    pointer: str
    sha256: str
    reason: str


def scanned_dirs() -> tuple[Path, ...]:
    """The directories the scan covers."""
    from tests.contracts.pilot_writer import TARGET_DIRS

    return TARGET_DIRS


def _base64_forms(text: str) -> list[str]:
    raw = text.encode()
    standard = base64.b64encode(raw).decode()
    urlsafe = base64.urlsafe_b64encode(raw).decode()
    return [standard, standard.rstrip("="), urlsafe, urlsafe.rstrip("=")]


@cache
def hub_password_forms() -> tuple[str, ...]:
    """The known encoded forms of the test hubs' fixed password, built from their constants."""
    password = user = TEST_HUB_USER
    bases = [
        f"postgresql://{user}:{password}@127.0.0.1:{port}/{TEST_HUB_DBNAME}"
        for port in TEST_HUB_PORTS
    ]
    forms = [
        *_base64_forms(password),
        *_base64_forms(f"{user}:{password}"),
        *(form for base in bases for form in _base64_forms(base)),
        f"%3A{password}%40",
        f"%3a{password}%40",
        f"%253A{password}%2540",
        f"%253a{password}%2540",
    ]
    return tuple(dict.fromkeys(forms))


@cache
def _seal_values() -> tuple[str, ...]:
    found: list[str] = []

    def walk(node: Any) -> None:
        if isinstance(node, Mapping):
            for value in node.values():
                walk(value)
        elif isinstance(node, list):
            for value in node:
                walk(value)
        elif isinstance(node, str) and node:
            found.append(node)

    walk(json.loads(SEAL_VECTOR.read_text()))
    return tuple(found)


def proof_run_hit(run: str) -> bool:
    """Whether one maximal run is proof-shaped (rule (a) or rule (b))."""
    return len(run) == PROOF_LENGTH or (
        len(run) > PROOF_LENGTH and any(char.isupper() for char in run)
    )


def text_shapes(text: str) -> list[str]:
    """Every refused shape in ``text`` except the proof-value shape."""
    hits = [name for name, pattern in TEXT_SHAPES if pattern.search(text)]
    hits.extend("hub_password_encoded" for form in hub_password_forms() if form in text)
    hits.extend("secret_seal_vector" for value in _seal_values() if value in text)
    hits.extend(find_credential_shapes(text))
    return hits


def find_shapes(text: str) -> list[str]:
    """The name of each refused shape in ``text``, one name per hit."""
    hits = text_shapes(text)
    hits.extend("proof_shape" for match in _RUN.finditer(text) if proof_run_hit(match.group()))
    return hits


def load_proof_shape_allowed(policy: Mapping[str, Any]) -> tuple[ProofShapeEntry, ...]:
    """The reviewed proof-shape exemptions; an entry without a valid digest is refused."""
    raw = policy.get("proof_shape_allowed")
    if not isinstance(raw, list):
        raise PolicyFileError("proof_shape_allowed must be a list")
    entries: list[ProofShapeEntry] = []
    for item in raw:
        if not isinstance(item, Mapping) or set(item) != {"file", "pointer", "sha256", "reason"}:
            raise PolicyFileError("a proof_shape_allowed entry needs file, pointer, sha256, reason")
        digest = item["sha256"]
        if not (isinstance(digest, str) and _SHA256.fullmatch(digest)):
            raise PolicyFileError(
                f"the proof_shape_allowed entry for {item['file']} has a bad digest"
            )
        if not all(
            isinstance(item[key], str) and item[key] for key in ("file", "pointer", "reason")
        ):
            raise PolicyFileError("a proof_shape_allowed entry has an empty field")
        entries.append(ProofShapeEntry(item["file"], item["pointer"], digest, item["reason"]))
    return tuple(entries)


def _escape(token: str) -> str:
    return token.replace("~", "~0").replace("/", "~1")


def _strings(node: Any, pointer: str = "") -> Iterator[tuple[str, str, bool]]:
    """Every string of a document with its pointer; the flag marks a key."""
    active: set[int] = set()
    pending: list[tuple[str, Any, bool | None]] = [(pointer, node, False)]
    while pending:
        current, value, is_key = pending.pop()
        if is_key is None:
            active.remove(id(value))
            continue
        if isinstance(value, (Mapping, list)):
            identity = id(value)
            if identity in active:
                raise ValueError(f"cyclic container at JSON pointer {current!r}")
            active.add(identity)
            pending.append(("", value, None))
        if isinstance(value, Mapping):
            for key, child in reversed(tuple(value.items())):
                key_text = str(key)
                child_pointer = f"{current}/{_escape(key_text)}"
                pending.append((child_pointer, child, False))
                pending.append((child_pointer, key_text, True))
        elif isinstance(value, list):
            pending.extend(
                (f"{current}/{index}", value[index], False) for index in reversed(range(len(value)))
            )
        elif isinstance(value, str):
            yield current, value, is_key


def _admitted(value: str, *, file: str, pointer: str, allowed: Sequence[ProofShapeEntry]) -> bool:
    digest = hashlib.sha256(value.encode()).hexdigest()
    return any(
        entry.file == file and entry.pointer == pointer and entry.sha256 == digest
        for entry in allowed
    )


def proof_shape_hits(document: Any, *, file: str, allowed: Sequence[ProofShapeEntry]) -> list[str]:
    """The pointer of each proof-shaped run in ``document`` that no exemption admits."""
    hits = [f"{file}: file name" for run in _RUN.findall(Path(file).name) if proof_run_hit(run)]
    if isinstance(document, str):
        hits.extend(f"{file}: proof_shape" for run in _RUN.findall(document) if proof_run_hit(run))
        return hits
    for pointer, text, is_key in _strings(document):
        if not any(proof_run_hit(run) for run in _RUN.findall(text)):
            continue
        if not is_key and _admitted(text, file=file, pointer=pointer, allowed=allowed):
            continue
        hits.append(f"{file}#{pointer}: proof_shape")
    return hits


@cache
def policy_exemptions() -> tuple[ProofShapeEntry, ...]:
    """The reviewed exemptions of the committed policy file."""
    policy = json.loads((CONTRACTS_DIR / "pilot_policy.json").read_text())
    return load_proof_shape_allowed(policy)


def _relative(path: Path) -> str:
    resolved = path.resolve()
    return str(resolved.relative_to(REPO_ROOT)) if resolved.is_relative_to(REPO_ROOT) else str(path)


def _data_files(dirs: Sequence[Path]) -> Iterator[Path]:
    for directory in dirs:
        if directory.is_file():
            yield directory
        elif directory.is_dir():
            yield from sorted(p for p in directory.rglob("*") if p.suffix in DATA_SUFFIXES)


def scan_dirs(dirs: Sequence[Path] | None = None) -> list[str]:
    """Scan every data file under ``dirs`` (the writer's targets by default)."""
    allowed = policy_exemptions()
    hits: list[str] = []
    for path in _data_files(list(dirs) if dirs is not None else list(scanned_dirs())):
        text = path.read_text(errors="replace")
        relative = _relative(path)
        hits.extend(f"{relative}: {shape}" for shape in text_shapes(text))
        document: Any = text
        if path.suffix == ".json":
            try:
                document = json.loads(text)
            except ValueError:
                document = text
        hits.extend(proof_shape_hits(document, file=relative, allowed=allowed))
    return hits


REFUSED_NORMALIZERS = frozenset({"monotonic", "timestamp"})
REFUSED_KINDS = frozenset({"ws", "cli", "stdio"})
_NAMED_FIELDS = ("name", "label", "family")


def _normalizer_names(case: Mapping[str, Any]) -> Iterator[str]:
    def names(rules: Any) -> Iterator[str]:
        if isinstance(rules, Mapping):
            for spec in rules.values():
                if isinstance(spec, str):
                    yield spec
                elif isinstance(spec, Mapping) and isinstance(spec.get("name"), str):
                    yield spec["name"]

    yield from names(case.get("normalizers"))
    for entry in case.get("db_delta", []) or []:
        if isinstance(entry, Mapping):
            yield from names(entry.get("normalizers"))
    for entry in case.get("side_effects", []) or []:
        if isinstance(entry, Mapping):
            yield from names(entry.get("normalizers"))


def lint_pilot_case(
    case: Mapping[str, Any], *, policy: Mapping[str, Any] | None = None
) -> list[str]:
    """The pilot rules ``case`` breaks: refused normalizers, transports, tags and names."""
    problems: list[str] = []
    for name in _normalizer_names(case):
        if name in REFUSED_NORMALIZERS:
            problems.append(f"normalizer {name} is refused in a pilot case")
    kind = case.get("kind")
    invocation = case.get("invocation")
    invocation_kind = invocation.get("kind") if isinstance(invocation, Mapping) else None
    for value in (kind, invocation_kind):
        if value in REFUSED_KINDS:
            problems.append(f"kind {value} is refused in a pilot case")
    transport = invocation.get("transport") if isinstance(invocation, Mapping) else None
    if transport == "stdio":
        problems.append("the stdio transport is refused in a pilot case")
    request = case.get("request")
    path = request.get("path") if isinstance(request, Mapping) else None
    credential = case.get("credential")
    if (transport == "http" or path == "/mcp") and credential not in (None, "operator"):
        problems.append("an http mcp transport needs the operator credential")
    for field_name in _NAMED_FIELDS:
        value = case.get(field_name)
        if isinstance(value, str) and any(proof_run_hit(run) for run in _RUN.findall(value)):
            problems.append(f"{field_name} is proof-shaped")
    tags = case.get("tags", [])
    for tag in tags if isinstance(tags, list) else []:
        if isinstance(tag, str) and any(proof_run_hit(run) for run in _RUN.findall(tag)):
            problems.append("a tag is proof-shaped")
    return problems


def covered_ledger_keys(cases: Sequence[Mapping[str, Any]]) -> set[str]:
    """The ledger keys covered by front-door cases; a backend case never covers a row."""
    return {
        str(case["ledger_key"])
        for case in cases
        if case.get("ledger_key") and case.get("target", "front_door") != "backend"
    }


def check_global_state(
    family: str, *, cases: Sequence[Mapping[str, Any]] | None = None
) -> list[str]:
    """Each case of ``family`` that touches global state without its isolated group or tag.

    The ``global_state`` block lists case-name patterns per state. An ``isolated`` row requires a
    matching case to carry ``daemon: own`` or one of the row's named groups. A ``scope`` row with a
    ``tag`` requires the tag; the other scope rows are held by the per-case seeds and the
    own-project row checks, so this helper has nothing to check for them.
    """
    from tests.contracts import corpus_v3, pilot_policy

    policy = pilot_policy.load_policy()
    rows = [row for row in policy.get("global_state", []) if isinstance(row, Mapping)]
    if cases is None:
        manifest = corpus_v3.load_manifest(corpus_v3.V3_DIR)
        cases = [
            json.loads((corpus_v3.V3_DIR / name).read_text())
            for name in manifest["cases"]
            if json.loads((corpus_v3.V3_DIR / name).read_text()).get("family") == family
        ]
    problems: list[str] = []
    for case in cases:
        name = str(case.get("name", ""))
        tags = case.get("tags") or []
        for row in rows:
            if not any(fnmatch.fnmatchcase(name, str(p)) for p in row.get("cases", [])):
                continue
            state = row.get("state")
            if row.get("handling") == "isolated":
                own = case.get("daemon") == "own"
                if not own and case.get("group") not in row.get("groups", []):
                    problems.append(f"{name}: touches {state} outside its isolated group")
            elif row.get("tag") is not None and row["tag"] not in tags:
                problems.append(f"{name}: touches {state} without the tag {row['tag']}")
    return problems
