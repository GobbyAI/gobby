"""Loader, normalizers and the scripted fake-agent engine of the agent wire family.

The agent wire family records the stdin and stdout lines between a real Python agent client and a
scripted fake agent at the client's process edge. Three clients are recorded: the Claude SDK
(``claude`` stream-json control protocol), the Codex app-server (``codex`` JSON-RPC) and the ACP
client (``grok`` JSON-RPC). Each fake agent lives in ``fakes/<binary>.py`` and is installed under
a temporary PATH directory by its binary name, which is where the clients already look.

A session fixture holds:

- ``session``: the fixture name, matching the file stem; ``client``: one of ``CLIENTS``.
- ``argv``: the argv the fake agent received, with ``argv[0]`` normalized to the binary name and
  each credential masked by ``mask_argv``.
- ``env``: the environment keys the client added or changed over the recorder's baseline, each
  value replaced by ``ENV_MASK``. The baseline file holds key names and value digests only
  (``write_baseline``), so no inherited value is written to disk.
- ``lines``: the ordered wire lines, each ``{"dir": "stdin" | "stdout", "json": <object>}``.
- ``exit``: the fake agent's exit status.

A fake agent is scripted from the fixture itself. It walks ``lines`` in order: for a ``stdin``
entry it reads one line from its stdin and records it without judging it, and for a ``stdout``
entry it writes the entry rendered by ``render_reply`` against the stdin lines read so far. The
replay test, not the fake, compares the recorded lines with the fixture. The fake writes its
capture (the fixture shape plus ``complete``) when the script ends and when its stdin closes
early, so a partial transcript and its exit status are never lost.

The script and capture paths default to ``<binary>.script.json`` and ``<binary>.capture.json``
beside the installed launcher, the baseline environment to ``baseline.json`` there, the run
placeholders to ``placeholders.json`` there (see ``WirePins``), and ``SCRIPT_ENV``,
``CAPTURE_ENV``, ``BASELINE_ENV`` and ``PLACEHOLDERS_ENV`` override them for one process.
"""

from __future__ import annotations

import copy
import hashlib
import json
import os
import re
import signal
import sys
import threading
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from types import FrameType
from typing import Any, TextIO, TypeGuard

AGENT_WIRE_DIR = Path(__file__).resolve().parent
FAKES_DIR = AGENT_WIRE_DIR / "fakes"
FAMILY = "agent_wire"
CLIENTS = ("claude", "codex", "grok")
LINE_DIRECTIONS = ("stdin", "stdout")
FIXTURE_KEYS = ("session", "client", "argv", "env", "lines", "exit")

ENV_MASK = "@MASKED@"
CODEX_API_KEY_MASK = "@CODEX_API_KEY@"
CLAUDE_REQUEST_HEX = "@HEX@"

SCRIPT_ENV = "AGENT_WIRE_SCRIPT"
CAPTURE_ENV = "AGENT_WIRE_CAPTURE"
BASELINE_ENV = "AGENT_WIRE_BASELINE"
PLACEHOLDERS_ENV = "AGENT_WIRE_PLACEHOLDERS"
CONTROL_ENV = frozenset({SCRIPT_ENV, CAPTURE_ENV, BASELINE_ENV, PLACEHOLDERS_ENV})
# Keys the platform adds to a process at its own start, not the client: macOS sets this one in
# every process that loads CoreFoundation, the fake's interpreter included.
PLATFORM_ENV = frozenset({"__CF_USER_TEXT_ENCODING"})
# ``[[placeholder, live value], ...]`` beside the launcher: run paths the wire carries.
PLACEHOLDERS_FILE = "placeholders.json"

# The version the fake ``claude`` prints for the SDK's ``-v`` probe (at least 2.0.0).
CLAUDE_FAKE_VERSION = "2.1.0"
EARLY_EOF_EXIT = 3
# The exit status of a fake agent stopped by SIGTERM mid-script (the Codex client's close sends
# SIGTERM without closing stdin first). A SIGKILL, or a Windows terminate, cannot be caught.
TERMINATED_EXIT = 128 + signal.SIGTERM
# The exit status of a fake agent that refuses its script or baseline, or cannot render a reply.
SCRIPT_REFUSED_EXIT = 2
BASELINE_FILE = "baseline.json"
VERSION_PROBES = (["-v"], ["--version"])

# Credential keys on the wire and the placeholder each is replaced with, wherever it appears.
CREDENTIAL_MASKS = {"apiKey": CODEX_API_KEY_MASK}
# What a credential inside free text (an argv element, an unparsed stdin line) becomes.
CREDENTIAL_MASK = "@CREDENTIAL@"
# Value shapes that are credentials wherever they appear. The first three are the shapes of
# ``tests/contracts/comms/credential_scan.py`` (a test keeps them equal); a fake agent cannot
# import that module, whose import chain is far slower than a client's start timeout.
CREDENTIAL_SHAPES: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("slack_bot_token", re.compile(r"\bxox[abposr]-[0-9A-Za-z-]{10,}")),
    ("telegram_bot_token", re.compile(r"\b\d{8,10}:[A-Za-z0-9_-]{35}\b")),
    ("generated_fake_secret", re.compile(r"corpus-fake-")),
    ("openai_style_key", re.compile(r"\bsk-[A-Za-z0-9_-]{8,}")),
)
# A shape is masked through the rest of its token, so no tail of a secret stays behind.
_SHAPE_MASKS = tuple(
    re.compile(pattern.pattern + r"[A-Za-z0-9_-]*") for _, pattern in CREDENTIAL_SHAPES
)
# Names that mark the value beside them as a credential in free text.
_CREDENTIAL_NAME = r"(?:api[_-]?key|access[_-]?token|auth[_-]?token|client[_-]?secret|password)"
# ``"<name>": "<value>"`` inside text that did not parse as JSON (or a JSON argv element).
_CREDENTIAL_MEMBER = re.compile(rf'(?i)("{_CREDENTIAL_NAME}"\s*:\s*")(?:[^"\\]|\\.)*(")')
# ``<name>=<value>``, ``--<name>=<value>`` and dotted config keys such as ``a.b.api_key=<value>``.
# The value may be quoted as a TOML ``-c`` override is (``api_key="<value>"``, ``'<value>'``, or
# ``\"<value>\"`` inside JSON text); the quotes stay and only the value between them is masked.
# An unterminated opening quote is masked with the rest of its token.
_CREDENTIAL_ASSIGNMENT = re.compile(
    rf"(?i)(\b[\w.-]*{_CREDENTIAL_NAME}=)"
    r"(?:(\\\")(?:(?!\\\").)+\\\"|(\")(?:[^\"\\]|\\.)+\"|(')[^']+'|(?:\\?[\"'])?[^\s\"'&;,]+)"
)


def _mask_assignment(match: re.Match[str]) -> str:
    quote = match.group(2) or match.group(3) or match.group(4) or ""
    return f"{match.group(1)}{quote}{CREDENTIAL_MASK}{quote}"


# A flag whose next argv element is a credential, such as ``--api-key <value>``.
_CREDENTIAL_FLAG = re.compile(rf"(?i)^--?[\w.-]*{_CREDENTIAL_NAME}$")
# The Claude SDK's control request id: ``req_<counter>_<4 random bytes as hex>``.
CLAUDE_REQUEST_ID = re.compile(r"^(req_\d+_)[0-9a-f]{8}$")
# The ACP client's terminal id, ``term_<uuid4 hex>``, pinned to ``term_@<n>@`` by first sight.
ACP_TERMINAL_ID = re.compile(r"^term_[0-9a-f]{32}$")
REPLY_REFERENCE = re.compile(r"^@stdin\[(\d+)\]((?:\.[^.@]+)+)@$")
SHA256_HEX = re.compile(r"^[0-9a-f]{64}$")
REPO_ROOT = AGENT_WIRE_DIR.parents[2]
# The key a received stdin line is recorded under when it is not a JSON object.
UNPARSED_KEY = "@unparsed@"


class AgentWireError(ValueError):
    """A manifest, fixture or script that the agent wire family refuses."""


@dataclass(frozen=True)
class ClientEntry:
    """One manifest client: its fake agent script and the protocol it speaks."""

    fake: Path
    protocol: str


@dataclass(frozen=True)
class Manifest:
    """The agent wire manifest: the family, its clients and its session fixture names."""

    family: str
    version: int
    clients: Mapping[str, ClientEntry] = field(default_factory=dict)
    sessions: tuple[str, ...] = ()


def _read_json(path: Path) -> object:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise AgentWireError(f"{path.name}: cannot read JSON: {error}") from error


def _is_int(value: object) -> TypeGuard[int]:
    return isinstance(value, int) and not isinstance(value, bool)


def load_manifest(root: Path = AGENT_WIRE_DIR) -> Manifest:
    """Read ``root/manifest.json``; raise ``AgentWireError`` when ``manifest_problems`` finds any."""
    document = _read_json(root / "manifest.json")
    problems = manifest_problems(document, root)
    if problems:
        raise AgentWireError("manifest.json: " + "; ".join(problems))
    assert isinstance(document, dict)
    clients = {
        name: ClientEntry(fake=root / entry["fake"], protocol=entry["protocol"])
        for name, entry in document["clients"].items()
    }
    return Manifest(
        family=document["family"],
        version=document["version"],
        clients=clients,
        sessions=tuple(document["sessions"]),
    )


def _client_problems(clients: object, root: Path) -> list[str]:
    if not isinstance(clients, dict):
        return ["clients is not a JSON object"]
    problems = [f"client {name} is not one of {CLIENTS}" for name in clients if name not in CLIENTS]
    problems += [f"client {name} is missing" for name in CLIENTS if name not in clients]
    for name, entry in clients.items():
        if not isinstance(entry, dict):
            problems.append(f"client {name} is not a JSON object")
            continue
        fake = entry.get("fake")
        if fake != f"fakes/{name}.py":
            problems.append(f"client {name} names fake {fake!r}, not 'fakes/{name}.py'")
        elif not (root / fake).is_file():
            problems.append(f"client {name}'s fake {fake} is missing")
        protocol = entry.get("protocol")
        if not isinstance(protocol, str) or not protocol:
            problems.append(f"client {name} has no protocol")
    return problems


def _session_problems(sessions: object, root: Path) -> list[str]:
    if not isinstance(sessions, list) or not all(isinstance(name, str) for name in sessions):
        return ["sessions is not a list of fixture names"]
    problems = [
        f"session {name} is listed twice"
        for index, name in enumerate(sessions)
        if name in sessions[:index]
    ]
    problems += [
        f"session {name} has no fixture {name}.json"
        for name in sessions
        if not (root / f"{name}.json").is_file()
    ]
    problems += [
        f"fixture {path.name} is not in the manifest sessions"
        for path in sorted(root.glob("*.json"))
        if path.name != "manifest.json" and path.stem not in sessions
    ]
    return problems


def manifest_problems(document: object, root: Path) -> list[str]:
    """Every problem with a manifest document, one line each; empty when it is well formed."""
    if not isinstance(document, dict):
        return ["manifest is not a JSON object"]
    problems: list[str] = []
    if document.get("family") != FAMILY:
        problems.append(f"family {document.get('family')!r} is not {FAMILY!r}")
    version = document.get("version")
    if not _is_int(version) or version < 1:
        problems.append(f"version {version!r} is not a positive integer")
    problems += _client_problems(document.get("clients"), root)
    problems += _session_problems(document.get("sessions"), root)
    return problems


def _argv_problems(argv: object, client: object) -> list[str]:
    if not isinstance(argv, list) or not argv or not all(isinstance(arg, str) for arg in argv):
        return ["argv is not a non-empty list of strings"]
    binary = client if client in CLIENTS else None
    if argv[0] != binary and (binary is not None or argv[0] not in CLIENTS):
        return [f"argv[0] {argv[0]!r} is not the binary name {binary!r}"]
    # A problem names the index only, so an unmasked credential never reaches a log.
    return [
        f"argv[{index}] carries an unmasked credential"
        for index, (arg, masked) in enumerate(zip(argv, mask_argv(argv), strict=True))
        if arg != masked
    ]


def _env_problems(env: object) -> list[str]:
    if not isinstance(env, dict):
        return ["env is not a JSON object"]
    # A problem names the key only, so an unmasked value never reaches a log.
    return [f"env {key} is not masked" for key, value in env.items() if value != ENV_MASK]


def _lines_problems(lines: object) -> list[str]:
    if not isinstance(lines, list) or not lines:
        return ["lines is not a non-empty list"]
    problems: list[str] = []
    for index, entry in enumerate(lines):
        if not isinstance(entry, dict) or set(entry) != {"dir", "json"}:
            problems.append(f"lines[{index}] is not a dir and json object")
            continue
        if entry["dir"] not in LINE_DIRECTIONS:
            problems.append(f"lines[{index}] dir {entry['dir']!r} is not one of {LINE_DIRECTIONS}")
        if not isinstance(entry["json"], dict):
            problems.append(f"lines[{index}] json is not a JSON object")
        elif mask_credentials(entry["json"]) != entry["json"]:
            problems.append(f"lines[{index}] carries an unmasked credential")
    return problems


def fixture_problems(document: object) -> list[str]:
    """Every problem with a session fixture document, one line each; empty when well formed."""
    if not isinstance(document, dict):
        return ["fixture is not a JSON object"]
    problems = [f"fixture has no {key}" for key in FIXTURE_KEYS if key not in document]
    problems += [f"fixture has unknown key {key}" for key in document if key not in FIXTURE_KEYS]
    session = document.get("session")
    if "session" in document and (not isinstance(session, str) or not session):
        problems.append("session is not a non-empty string")
    client = document.get("client")
    if "client" in document and client not in CLIENTS:
        problems.append(f"client {client!r} is not one of {CLIENTS}")
    if "argv" in document:
        problems += _argv_problems(document["argv"], client)
    if "env" in document:
        problems += _env_problems(document["env"])
    if "lines" in document:
        problems += _lines_problems(document["lines"])
    if "exit" in document and not _is_int(document["exit"]):
        problems.append(f"exit {document['exit']!r} is not an integer")
    return problems


def load_fixture(path: Path) -> dict[str, Any]:
    """Read one session fixture; raise ``AgentWireError`` when ``fixture_problems`` finds any."""
    document = _read_json(path)
    problems = fixture_problems(document)
    if isinstance(document, dict) and document.get("session") != path.stem:
        problems.append(f"session {document.get('session')!r} is not the file stem {path.stem!r}")
    if problems:
        raise AgentWireError(f"{path.name}: " + "; ".join(problems))
    assert isinstance(document, dict)
    return document


def normalize_argv(argv: list[str], binary: str) -> list[str]:
    """``argv`` with its first element replaced by the bare binary name."""
    return [binary, *argv[1:]]


def env_digest(value: str) -> str:
    """The SHA-256 hex digest a baseline file holds in place of an environment value."""
    return hashlib.sha256(value.encode("utf-8", "surrogateescape")).hexdigest()


def baseline_digests(env: Mapping[str, str]) -> dict[str, str]:
    """``env`` as a baseline: each key name with its value's digest, sorted by key."""
    return {key: env_digest(env[key]) for key in sorted(env)}


def write_baseline(path: Path, env: Mapping[str, str]) -> Path:
    """Write ``env`` as a baseline file (key names and value digests, no value) and return it."""
    path.write_text(json.dumps(baseline_digests(env), indent=2) + "\n", encoding="utf-8")
    return path


def added_env(
    baseline: Mapping[str, str],
    child: Mapping[str, str],
    ignore: frozenset[str] = CONTROL_ENV,
) -> dict[str, str]:
    """Keys of ``child`` added or changed over ``baseline`` (value digests), each value masked."""
    return {
        key: ENV_MASK
        for key in sorted(child)
        if key not in ignore and baseline.get(key) != env_digest(child[key])
    }


def mask_text(text: str) -> str:
    """``text`` with each credential shape and each named credential value masked."""
    for shape in _SHAPE_MASKS:
        text = shape.sub(CREDENTIAL_MASK, text)
    text = _CREDENTIAL_MEMBER.sub(rf"\g<1>{CREDENTIAL_MASK}\g<2>", text)
    return _CREDENTIAL_ASSIGNMENT.sub(_mask_assignment, text)


def mask_argv(argv: Sequence[str]) -> list[str]:
    """A copy of ``argv`` with every credential masked, a credential flag's value included."""
    return [
        CREDENTIAL_MASK if index > 0 and _CREDENTIAL_FLAG.match(argv[index - 1]) else mask_text(arg)
        for index, arg in enumerate(argv)
    ]


def _mask(value: Any) -> Any:
    if isinstance(value, dict):
        return {
            key: CREDENTIAL_MASKS[key]
            if key in CREDENTIAL_MASKS and isinstance(item, str)
            else _mask(item)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [_mask(item) for item in value]
    if isinstance(value, str):
        return mask_text(value)
    return value


def mask_credentials(line: dict[str, Any]) -> dict[str, Any]:
    """A copy of one wire line with every credential on it replaced by its placeholder.

    A credential key's value becomes its ``CREDENTIAL_MASKS`` placeholder, and every other string,
    an unparsed line's text included, goes through ``mask_text``.
    """
    masked: dict[str, Any] = _mask(line)
    return masked


def _pin(value: Any) -> Any:
    if isinstance(value, dict):
        pinned: dict[str, Any] = {}
        for key, item in value.items():
            match = CLAUDE_REQUEST_ID.match(item) if isinstance(item, str) else None
            if key == "request_id" and match is not None:
                pinned[key] = match.group(1) + CLAUDE_REQUEST_HEX
            else:
                pinned[key] = _pin(item)
        return pinned
    if isinstance(value, list):
        return [_pin(item) for item in value]
    return value


def normalize_line(line: dict[str, Any]) -> dict[str, Any]:
    """A copy of one wire line with its volatile values (Claude request ids) pinned."""
    normalized: dict[str, Any] = _pin(line)
    return normalized


class WirePins:
    """The two-way map between a run's live values and the pinned values a fixture holds.

    A fixture holds no run-volatile value: a Claude request id is pinned to
    ``req_<n>_@HEX@``, an ACP terminal id to ``term_@<n>@`` (numbered by first sight), and each
    placeholder's live value (a run directory, the interpreter path) to the placeholder. A fake
    agent writes a fixture's stdout line with each pin mapped back to the live value it read on
    stdin, so a recorded reply still echoes the live id when the fixture is replayed.
    """

    def __init__(self, placeholders: Sequence[tuple[str, str]] = ()) -> None:
        # Longest live value first: a resolved run path contains its unresolved form.
        self._substitutions = sorted(
            ((token, live) for token, live in placeholders if live),
            key=lambda pair: len(pair[1]),
            reverse=True,
        )
        self._tokens: dict[str, str] = {}
        for token, live in placeholders:
            self._tokens.setdefault(token, live)
        self._pinned: dict[str, str] = {}
        self._live: dict[str, str] = {}
        self._terminals = 0

    def _register(self, live: str, pinned: str) -> None:
        if live not in self._pinned:
            self._pinned[live] = pinned
            self._live.setdefault(pinned, live)

    def observe(self, value: Any, key: str | None = None) -> None:
        """Learn the volatile ids that one received stdin line carries."""
        if isinstance(value, dict):
            for item_key, item in value.items():
                self.observe(item, item_key)
        elif isinstance(value, list):
            for item in value:
                self.observe(item)
        elif isinstance(value, str):
            request = CLAUDE_REQUEST_ID.match(value)
            if key == "request_id" and request is not None:
                self._register(value, request.group(1) + CLAUDE_REQUEST_HEX)
            elif ACP_TERMINAL_ID.match(value) and value not in self._pinned:
                self._terminals += 1
                self._register(value, f"term_@{self._terminals}@")

    def normalize(self, value: Any) -> Any:
        """A copy of ``value`` with every live value replaced by its pin."""
        if isinstance(value, dict):
            return {key: self.normalize(item) for key, item in value.items()}
        if isinstance(value, list):
            return [self.normalize(item) for item in value]
        if isinstance(value, str):
            if value in self._pinned:
                return self._pinned[value]
            for token, live in self._substitutions:
                value = value.replace(live, token)
        return value

    def denormalize(self, value: Any) -> Any:
        """A copy of ``value`` with every pin replaced by the live value it stands for."""
        if isinstance(value, dict):
            return {key: self.denormalize(item) for key, item in value.items()}
        if isinstance(value, list):
            return [self.denormalize(item) for item in value]
        if isinstance(value, str):
            if value in self._live:
                return self._live[value]
            for token, live in self._tokens.items():
                value = value.replace(token, live)
        return value


def load_placeholders(path: Path) -> list[tuple[str, str]]:
    """Read a placeholders file; an absent file means no placeholders."""
    if not path.is_file():
        return []
    document = _read_json(path)
    if not isinstance(document, list) or not all(
        isinstance(pair, list) and len(pair) == 2 and all(isinstance(part, str) for part in pair)
        for pair in document
    ):
        raise AgentWireError(f"{path.name}: placeholders are not a list of string pairs")
    return [(token, live) for token, live in document]


def _resolve_reference(reference: str, index: int, path: str, received: list[Any]) -> Any:
    if index >= len(received):
        raise AgentWireError(f"{reference}: only {len(received)} stdin lines were received")
    value = received[index]
    for segment in path.split(".")[1:]:
        if isinstance(value, dict) and segment in value:
            value = value[segment]
        elif isinstance(value, list) and segment.isdigit() and int(segment) < len(value):
            value = value[int(segment)]
        else:
            raise AgentWireError(f"{reference}: stdin line {index} has no {segment!r}")
    return copy.deepcopy(value)


def render_reply(template: Any, received: list[dict[str, Any]]) -> Any:
    """``template`` with each ``"@stdin[<k>].<dotted.path>@"`` string replaced by that value."""
    if isinstance(template, str):
        match = REPLY_REFERENCE.match(template)
        if match is None:
            return template
        return _resolve_reference(template, int(match.group(1)), match.group(2), received)
    if isinstance(template, dict):
        return {key: render_reply(item, received) for key, item in template.items()}
    if isinstance(template, list):
        return [render_reply(item, received) for item in template]
    return template


def _launcher_source(launcher: Path, fake: Path) -> str:
    """A Python launcher that runs ``fake``'s ``main`` with the repository importable.

    ``runpy.run_path`` points ``sys.argv[0]`` at the fake while the module runs, so the launcher
    loads the module, restores its own path as ``argv[0]`` and then calls ``main``. The fake then
    finds its script, baseline and capture beside the launcher.
    """
    return (
        f"#!{sys.executable}\n"
        '"""Agent wire launcher: runs the scripted fake agent under this binary name."""\n'
        "import runpy\n"
        "import sys\n\n"
        f"sys.path.insert(0, {str(REPO_ROOT)!r})\n"
        f"fake = runpy.run_path({str(fake)!r})\n"
        f"sys.argv[0] = {str(launcher)!r}\n"
        "raise SystemExit(fake['main']())\n"
    )


def install_fakes(bin_dir: Path) -> dict[str, Path]:
    """Install a launcher for each client's fake agent in ``bin_dir``, keyed by binary name."""
    launchers: dict[str, Path] = {}
    for binary in CLIENTS:
        launcher = bin_dir / binary
        launcher.write_text(
            _launcher_source(launcher, FAKES_DIR / f"{binary}.py"), encoding="utf-8"
        )
        launcher.chmod(0o755)
        launchers[binary] = launcher
        if os.name == "nt":
            # Windows resolves a bare name through PATHEXT, so the name needs a .cmd beside it.
            command = bin_dir / f"{binary}.cmd"
            command.write_text(f'@"{sys.executable}" "{launcher}" %*\r\n', encoding="utf-8")
            launchers[binary] = command
    return launchers


def _control_path(variable: str, default: Path) -> Path:
    value = os.environ.get(variable)
    return Path(value) if value else default


def _parse_stdin_line(text: str) -> dict[str, Any]:
    raw = text.rstrip("\r\n")
    try:
        message = json.loads(raw)
    except ValueError:
        return {UNPARSED_KEY: raw}
    return message if isinstance(message, dict) else {UNPARSED_KEY: raw}


@dataclass
class _Walk:
    """What one walk of a script observed: the wire lines, completeness and exit status."""

    lines: list[dict[str, Any]]
    complete: bool
    status: int


class _Terminated(Exception):
    """Raised in the fake agent's main thread when it receives SIGTERM."""


# Whether a script walk is running, so a SIGTERM outside one never raises past the capture write.
_WALKING = threading.Event()


def _raise_terminated(signum: int, frame: FrameType | None) -> None:
    # One SIGTERM ends the walk; a second one must not cut the capture write short.
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    if _WALKING.is_set():
        raise _Terminated


def _walk_script(script: dict[str, Any], stdin: TextIO, stdout: TextIO, pins: WirePins) -> _Walk:
    walk = _Walk(lines=[], complete=True, status=script["exit"])
    _WALKING.set()
    try:
        return _walk_lines(script, stdin, stdout, walk, pins)
    except _Terminated:
        return _Walk(walk.lines, complete=False, status=TERMINATED_EXIT)
    finally:
        _WALKING.clear()


def _walk_lines(
    script: dict[str, Any], stdin: TextIO, stdout: TextIO, walk: _Walk, pins: WirePins
) -> _Walk:
    received: list[dict[str, Any]] = []
    for entry in script["lines"]:
        if entry["dir"] == "stdin":
            text = stdin.readline()
            if not text:
                return _Walk(walk.lines, complete=False, status=EARLY_EOF_EXIT)
            message = _parse_stdin_line(text)
            pins.observe(message)
            received.append(message)
            walk.lines.append({"dir": "stdin", "json": message})
            continue
        try:
            reply = pins.denormalize(render_reply(entry["json"], received))
        except AgentWireError as error:
            sys.stderr.write(f"agent wire fake: {error}\n")
            return _Walk(walk.lines, complete=False, status=SCRIPT_REFUSED_EXIT)
        try:
            stdout.write(json.dumps(reply) + "\n")
            stdout.flush()
        except BrokenPipeError:
            return _Walk(walk.lines, complete=False, status=EARLY_EOF_EXIT)
        walk.lines.append({"dir": "stdout", "json": reply})
    return walk


def _load_script(binary: str, path: Path) -> dict[str, Any]:
    script = _read_json(path)
    problems = fixture_problems(script)
    if isinstance(script, dict) and script.get("client") != binary:
        problems.append(f"client {script.get('client')!r} is not {binary!r}")
    if problems:
        raise AgentWireError(f"{path.name}: " + "; ".join(problems))
    assert isinstance(script, dict)
    return script


def load_baseline(path: Path) -> dict[str, str]:
    """Read a baseline file; refuse one that holds anything but key names and value digests."""
    baseline = _read_json(path)
    if not isinstance(baseline, dict) or not all(
        isinstance(key, str) and isinstance(value, str) and SHA256_HEX.match(value)
        for key, value in baseline.items()
    ):
        raise AgentWireError(f"{path.name}: the baseline is not a key-to-SHA-256 object")
    return baseline


def run_fake(binary: str, argv: list[str], stdin: TextIO, stdout: TextIO) -> int:
    """Run one fake agent process: answer probes, walk the script, write the capture."""
    if binary == "claude" and argv[1:] in VERSION_PROBES:
        stdout.write(f"{CLAUDE_FAKE_VERSION} (Claude Code)\n")
        stdout.flush()
        return 0
    home = Path(argv[0]).resolve().parent
    try:
        script = _load_script(binary, _control_path(SCRIPT_ENV, home / f"{binary}.script.json"))
        baseline = load_baseline(_control_path(BASELINE_ENV, home / BASELINE_FILE))
        pins = WirePins(
            load_placeholders(_control_path(PLACEHOLDERS_ENV, home / PLACEHOLDERS_FILE))
        )
    except AgentWireError as error:
        sys.stderr.write(f"agent wire fake {binary}: {error}\n")
        return SCRIPT_REFUSED_EXIT
    in_main_thread = threading.current_thread() is threading.main_thread()
    previous = signal.signal(signal.SIGTERM, _raise_terminated) if in_main_thread else None
    try:
        walk = _walk_script(script, stdin, stdout, pins)
        _write_capture(binary, argv, home, script, baseline, walk, pins)
    finally:
        if in_main_thread:
            signal.signal(signal.SIGTERM, previous)
    return walk.status


def _write_capture(
    binary: str,
    argv: list[str],
    home: Path,
    script: dict[str, Any],
    baseline: dict[str, str],
    walk: _Walk,
    pins: WirePins,
) -> None:
    capture = {
        "session": script["session"],
        "client": binary,
        "argv": mask_argv(normalize_argv([argv[0], *pins.normalize(argv[1:])], binary)),
        "env": added_env(baseline, os.environ, CONTROL_ENV | PLATFORM_ENV),
        "lines": [
            {
                "dir": line["dir"],
                "json": mask_credentials(normalize_line(pins.normalize(line["json"]))),
            }
            for line in walk.lines
        ],
        "exit": walk.status,
        "complete": walk.complete,
    }
    capture_path = _control_path(CAPTURE_ENV, home / f"{binary}.capture.json")
    capture_path.parent.mkdir(parents=True, exist_ok=True)
    capture_path.write_text(json.dumps(capture, indent=2) + "\n", encoding="utf-8")
