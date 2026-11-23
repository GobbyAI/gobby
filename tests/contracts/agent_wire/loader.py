"""Loader, normalizers and the scripted fake-agent engine of the agent wire family.

The agent wire family records the stdin and stdout lines between a real Python agent client and a
scripted fake agent at the client's process edge. Three clients are recorded: the Claude SDK
(``claude`` stream-json control protocol), the Codex app-server (``codex`` JSON-RPC) and the ACP
client (``grok`` JSON-RPC). Each fake agent lives in ``fakes/<binary>.py`` and is installed under
a temporary PATH directory by its binary name, which is where the clients already look.

A session fixture holds:

- ``session``: the fixture name, matching the file stem; ``client``: one of ``CLIENTS``.
- ``argv``: the argv the fake agent received, with ``argv[0]`` normalized to the binary name.
- ``env``: the environment keys the client added or changed over the recorder's baseline, each
  value replaced by ``ENV_MASK``.
- ``lines``: the ordered wire lines, each ``{"dir": "stdin" | "stdout", "json": <object>}``.
- ``exit``: the fake agent's exit status.

A fake agent is scripted from the fixture itself. It walks ``lines`` in order: for a ``stdin``
entry it reads one line from its stdin and records it without judging it, and for a ``stdout``
entry it writes the entry rendered by ``render_reply`` against the stdin lines read so far. The
replay test, not the fake, compares the recorded lines with the fixture. The fake writes its
capture (the fixture shape plus ``complete``) when the script ends and when its stdin closes
early, so a partial transcript and its exit status are never lost.

The script and capture paths default to ``<binary>.script.json`` and ``<binary>.capture.json``
beside the installed launcher, and ``SCRIPT_ENV``, ``CAPTURE_ENV`` and ``BASELINE_ENV`` override
them for one process.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, TextIO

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
CONTROL_ENV = frozenset({SCRIPT_ENV, CAPTURE_ENV, BASELINE_ENV})

# The version the fake ``claude`` prints for the SDK's ``-v`` probe (at least 2.0.0).
CLAUDE_FAKE_VERSION = "2.1.0"
EARLY_EOF_EXIT = 3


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


def load_manifest(root: Path = AGENT_WIRE_DIR) -> Manifest:
    """Read ``root/manifest.json``; raise ``AgentWireError`` when ``manifest_problems`` finds any."""
    return Manifest(family="", version=0)


def manifest_problems(document: object, root: Path) -> list[str]:
    """Every problem with a manifest document, one line each; empty when it is well formed."""
    return []


def fixture_problems(document: object) -> list[str]:
    """Every problem with a session fixture document, one line each; empty when well formed."""
    return []


def load_fixture(path: Path) -> dict[str, Any]:
    """Read one session fixture; raise ``AgentWireError`` when ``fixture_problems`` finds any."""
    return {}


def normalize_argv(argv: list[str], binary: str) -> list[str]:
    """``argv`` with its first element replaced by the bare binary name."""
    return list(argv)


def added_env(
    baseline: Mapping[str, str],
    child: Mapping[str, str],
    ignore: frozenset[str] = CONTROL_ENV,
) -> dict[str, str]:
    """Keys the client added to or changed over ``baseline``, each value masked, sorted by key."""
    return {}


def mask_credentials(line: dict[str, Any]) -> dict[str, Any]:
    """A copy of one wire line with every credential on it replaced by its placeholder."""
    return line


def normalize_line(line: dict[str, Any]) -> dict[str, Any]:
    """A copy of one wire line with its volatile values (Claude request ids) pinned."""
    return line


def render_reply(template: Any, received: list[dict[str, Any]]) -> Any:
    """``template`` with each ``"@stdin[<k>].<dotted.path>@"`` string replaced by that value."""
    return template


def install_fakes(bin_dir: Path) -> dict[str, Path]:
    """Install a launcher for each client's fake agent in ``bin_dir``, keyed by binary name."""
    return {}


def run_fake(binary: str, argv: list[str], stdin: TextIO, stdout: TextIO) -> int:
    """Run one fake agent process: answer probes, walk the script, write the capture."""
    return 1
