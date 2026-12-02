"""The CLI sandbox: one sealed home per family, bound to its daemon and its per-run database.

A CLI case runs the checkout's gobby entry point with HOME and GOBBY_HOME set to the family's
CLI home under the run root. That home's bootstrap.yaml (mode 0600) names the family daemon's
port, the run's own derived database on the isolated test hub, and a credential minted at run
time. GOBBY_DAEMON_URL points at the family daemon, which is never on an operator port. The
child gets an explicit stdin (the empty string when the case gives none), a per-case timeout
whose expiry is a recorded failure rather than an exception, the case's cwd fixture
(``recorder_v3_cli_fixtures``; the sandbox cwd by default), and an env built
from nothing: no GOBBY_*, PG* or DATABASE_URL variable is inherited. The sandbox root never lies
under the account's real home. The child runs under GOBBY_TEST_PROTECT=1 with the isolated-home
marker (E2E_ISOLATED_HOME_ENV) naming the sealed home, so the CLI's daemon stop takes its real
path but reads pid files only under that home, never sweeps for daemons or asks the service
manager, and signals a pid only while it holds the sealed home's daemon lock.

The child's PATH leads with the sandbox's stub directory. Each external tool a CLI verb shells
out to resolves there, to a stub that appends its argv to the sandbox's capture file; a case's
``external_argv`` side effect is the captured calls of the tools it names, their argv aliased as
the response is, with the account uid of a launchctl per-user domain as ``@account:uid@``. A run
is refused when any of those tools resolves anywhere else. The one native binary the home holds
is the checkout's own gdaemon build, copied (never symlinked) to ``<home>/.gobby/bin/gdaemon``,
where the CLI's native binary resolver looks first, so a verb that opens the hub applies schema
with the code under test, and hard-linked to ``<home>/bin/gdaemon``, where its install check
looks, so both name one file inside the run root. The home holds its isolated daemon's synthetic envelope key as its own
``.secret_kek`` (mode 0600), so ``gobby secrets`` unwraps the data key that daemon wrapped.
The home's machine_id file (mode 0600) holds the machine the isolated daemon of the run runs as,
so the CLI and its daemon see one machine's rows, and a family seed registers a project checkout
for that one machine.

Output that names the checkout, its venv or the venv interpreter's base prefix is aliased as
``@root:checkout@``, ``@root:venv@`` and ``@root:interpreter@``, so a recording made in one
worktree replays in another. A case run beside the ``archive`` cwd fixture's archive names it as
``@root:archive@``.
"""

from __future__ import annotations

import contextlib
import functools
import json
import os
import shlex
import shutil
import signal
import subprocess
import sys
from collections.abc import Iterator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import TYPE_CHECKING, Any, Protocol, runtime_checkable
from urllib.parse import urlsplit

import yaml

from gobby.utils.env import E2E_ISOLATED_HOME_ENV
from tests.contracts.cli_edge_relay import ChildEdgeRelay
from tests.contracts.cli_send_policy import (
    RESET_SERVICE_START_KEY,
    UNINSTALLED_HOME_KEY,
    check_cli_send,
)
from tests.contracts.cli_text_aliases import (
    RunText,
    alias_cli_response,
    alias_external_argv,
    run_text,
    with_run_database,
)
from tests.contracts.comms.fake_edge import EDGE_DIR
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_v3_isolation import SYSTEM_PATH_DIRS
from tests.contracts.recorder_v3_isolation import real_home as real_home
from tests.contracts.recorder_v3_redact import KEK_NAME
from tests.contracts.recorder_v3_support import E2E_MACHINE_ID, RecorderError
from tests.e2e import conftest as e2e
from tests.fixtures.gdaemon_binary import build_checkout_gdaemon
from tests.fixtures.hub_guard import HARNESS_DATABASE_PATTERN, HubGuardError, check_derived_url

if TYPE_CHECKING:
    from tests.contracts.recorder_daemon_v3 import RecorderDaemon
    from tests.contracts.recorder_v3 import RunDatabase
    from tests.contracts.recorder_v3_cli_fixtures import CliFilesCapture

REPO_ROOT = Path(__file__).resolve().parents[2]
# The checkout's venv, aliased in CLI output wherever the entry point runs from.
CHECKOUT_VENV = REPO_ROOT / ".venv"
CLI_ENTRY_POINT = CHECKOUT_VENV / "bin" / "gobby"
CLI_TIMEOUT_SECONDS = 120.0
# The operator's daemon, websocket and UI ports; a sandbox never names one.
OPERATOR_PORTS = frozenset({60887, 60888, 60889})
LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})
# Each family's sandbox root is <scratch>/cli/<family>.
CLI_ROOT_NAME = "cli"
# The external tools a CLI case may reach (the service, container, database, build and keychain
# tools, plus the local-model services), listed in
# cli_stubs/tools.json, which the Rust replay's sealed CLI observer reads too. Each resolves into
# the sandbox's stub directory, whose stub writes its argv to the sandbox's capture file and
# touches nothing else.
STUB_TOOLS_FILE = Path(__file__).resolve().parent / "cli_stubs" / "tools.json"
CLI_STUB_TOOLS: tuple[str, ...] = tuple(json.loads(STUB_TOOLS_FILE.read_text(encoding="utf-8")))
STUB_DIR_NAME = "stub-bin"
# The stubs' shared capture file, under the sandbox root and outside its home.
CAPTURE_FILE_NAME = "external-argv.jsonl"
ARGV_STUB = Path(__file__).resolve().parent / "cli_stubs" / "argv_stub.py"
# The keys every sealed CLI bootstrap names and the aliased value of each, which the Rust
# replay's sealed observer reads too, so both sandboxes give the CLI the same bootstrap keys.
SEALED_BOOTSTRAP_FILE = Path(__file__).resolve().parent / "cli_sealed_bootstrap.json"
# Where the CLI's native binary resolver looks first, under the sandbox home.
MANAGED_BIN_DIR = Path(".gobby") / "bin"
# Where the CLI's install check looks for gdaemon, GOBBY_HOME/bin under the sandbox home.
INSTALL_BIN_DIR = Path("bin")
# The two files the CLI's install check reads, relative to the sandbox home: the only files an
# ``uninstalled_home`` case removes.
UNINSTALLED_HOME_FILES = (Path("bootstrap.yaml"), INSTALL_BIN_DIR / "gdaemon")
# The machine every CLI case runs as, written to the home's machine_id file, the Rust replay's too:
# the isolated daemon's own machine, which cli_machine_identity.json pins for both sides.
SANDBOX_MACHINE_ID = E2E_MACHINE_ID
# The variables that route a CLI child through the run's provider edge, as the Rust sealed
# observer's: the proxy and the loopback exemption in both spellings, and the trust root.
EDGE_PROXY_VARIABLES = ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy")
EDGE_NO_PROXY_VARIABLES = ("NO_PROXY", "no_proxy")
EDGE_TRUST_VARIABLES = ("SSL_CERT_FILE", "REQUESTS_CA_BUNDLE")


class CliSandboxError(RecorderError):
    """A CLI sandbox would reach the operator's daemon, database or real home."""


class CliProviderEdgeError(CliSandboxError):
    """A cli case's child reached a provider host that no script of the run's edge answers."""


@runtime_checkable
class CliProviderEdge(Protocol):
    """The run's provider edge as the CLI child meets it: its proxy, its test authority and log."""

    @property
    def address(self) -> tuple[str, int]: ...

    def ca_path(self) -> Path: ...

    def hits(self) -> list[dict[str, Any]]: ...


@functools.cache
def scripted_edge_hosts() -> frozenset[str]:
    """Every host a script of the provider edge answers, read from the edge's script files."""
    return frozenset(
        str(host)
        for path in sorted(EDGE_DIR.glob("*.json"))
        for host in json.loads(path.read_text(encoding="utf-8")).get("hosts", [])
    )


def edge_env(edge: CliProviderEdge) -> dict[str, str]:
    """The variables that route a CLI child through ``edge``, the Rust sealed observer's set.

    Both proxy spellings name the edge, both loopback exemptions keep the run's daemon and the
    test hub direct, and the trust root, as OpenSSL, httpx and requests read it, is the edge's
    test authority.
    """
    host, port = edge.address
    proxy = f"http://{host}:{port}"
    ca = str(edge.ca_path())
    loopback = ",".join(sorted(LOOPBACK_HOSTS))
    return {
        **dict.fromkeys(EDGE_PROXY_VARIABLES, proxy),
        **dict.fromkeys(EDGE_NO_PROXY_VARIABLES, loopback),
        **dict.fromkeys(EDGE_TRUST_VARIABLES, ca),
    }


def check_edge_hits(
    name: str, hits: Sequence[Mapping[str, Any]], child_hosts: frozenset[str]
) -> None:
    """Refuse the case ``name`` when any of ``hits`` is to a host no edge script answers and
    the CLI child itself asked for (``child_hosts``, its relay's log). A hit whose host only the
    run's daemon asked for while the child ran is the daemon's, never the child's."""
    scripted = scripted_edge_hosts()
    reached = {str(hit["host"]) for hit in hits} & child_hosts
    unscripted = sorted(reached - scripted)
    if unscripted:
        raise CliProviderEdgeError(
            f"{name}: the CLI child reached the provider host(s) {unscripted} through the run's "
            "provider edge, and no edge script answers them"
        )


@dataclass(frozen=True)
class CliSandbox:
    """One family's sealed CLI home, its cwd, and the daemon and database it is bound to."""

    root: Path
    home: Path
    cwd: Path
    daemon_url: str
    database_url: str = field(repr=False)
    credential: str = field(repr=False)
    websocket_port: int = 0
    ui_port: int = 0


@dataclass(frozen=True)
class CliRun:
    """One CLI run: its ``{exit, stdout, stderr}`` response and whether its timeout expired."""

    response: dict[str, Any]
    timed_out: bool = False


@dataclass
class ExternalArgvCapture:
    """One case's view of the stubs' argv captures, for the tools its side effect names.

    A cli case's send arms the view with the case's run text before its child starts
    (``send_cli_case``), and an armed view aliases the captured argv as the response is aliased.
    """

    root: Path
    tools: tuple[str, ...]
    offset: int = 0
    run: RunText | None = None

    def drain(self) -> list[dict[str, Any]]:
        """Each named tool's ``{"tool", "argv"}`` call since the view opened, in call order.

        An armed view aliases every call since it opened as one unit (``alias_external_argv``,
        with this account's uid) before it keeps the named tools' calls, so the aliases do not
        depend on which tools a case names.
        """
        capture = self.root / CAPTURE_FILE_NAME
        if not capture.is_file():
            return []
        with capture.open("rb") as handle:
            handle.seek(self.offset)
            lines = handle.read().decode("utf-8").splitlines()
        calls = [json.loads(line) for line in lines if line]
        if self.run is not None:
            calls = alias_external_argv(calls, self.run, account_uid=os.getuid())
        return [call for call in calls if call.get("tool") in self.tools]


# The capture views open under each sandbox root, which a cli case's send arms with its run text.
_OPEN_ARGV_CAPTURES: dict[Path, list[ExternalArgvCapture]] = {}


@contextmanager
def external_argv_capture(root: Path, tools: Sequence[str]) -> Iterator[ExternalArgvCapture]:
    """Open a capture view of the stubs under the family sandbox ``root`` for ``tools``.

    The view starts at the capture file's current end, so an earlier case's calls never reach it.
    While it is open, a cli case sent in that sandbox arms it with the case's run text.
    """
    capture = root / CAPTURE_FILE_NAME
    offset = capture.stat().st_size if capture.is_file() else 0
    view = ExternalArgvCapture(root=root, tools=tuple(tools), offset=offset)
    views = _OPEN_ARGV_CAPTURES.setdefault(root, [])
    views.append(view)
    try:
        yield view
    finally:
        views.remove(view)
        if not views:
            del _OPEN_ARGV_CAPTURES[root]


def cli_sandbox_root(scratch: Path, family: str) -> Path:
    """The resolved sandbox root of ``family``'s CLI cases under the run's ``scratch``."""
    return (scratch / CLI_ROOT_NAME / family).resolve()


def stub_dir(sandbox: CliSandbox) -> Path:
    """The sandbox's stub directory, first on the CLI child's PATH."""
    return sandbox.root / STUB_DIR_NAME


def _write_stubs(root: Path) -> None:
    """Write one argv-capturing stub per CLI_STUB_TOOLS entry into ``root``'s stub directory.

    Each stub runs ARGV_STUB under this interpreter in isolated mode, so the CLI child's env
    reaches neither the interpreter nor the capture.
    """
    stubs = root / STUB_DIR_NAME
    stubs.mkdir(parents=True, exist_ok=True)
    capture = root / CAPTURE_FILE_NAME
    for tool in CLI_STUB_TOOLS:
        command = shlex.join([sys.executable, "-I", str(ARGV_STUB), tool, str(capture)])
        staged = stubs / f".{tool}.staged"
        staged.write_text(f'#!/bin/sh\nexec {command} "$@"\n')
        staged.chmod(0o755)
        os.replace(staged, stubs / tool)


def _check_stubs(sandbox: CliSandbox, path: str) -> None:
    """Refuse a run when any stubbed tool resolves anywhere but the sandbox's stub directory."""
    stubs = stub_dir(sandbox)
    for tool in CLI_STUB_TOOLS:
        resolved = shutil.which(tool, path=path)
        if resolved != str(stubs / tool):
            raise CliSandboxError(
                f"the external tool {tool} resolves to {resolved}, not its stub under {stubs}"
            )


def _daemon_port(daemon_url: str) -> int:
    """The family daemon's port, once the URL is proven loopback and off the operator's ports."""
    parts = urlsplit(daemon_url)
    try:
        port = parts.port
    except ValueError as exc:
        raise CliSandboxError(f"the CLI daemon URL {daemon_url!r} has no valid port") from exc
    if parts.scheme != "http" or parts.hostname not in LOOPBACK_HOSTS:
        raise CliSandboxError(f"the CLI daemon URL {daemon_url!r} is not a loopback http URL")
    if port is None or port in OPERATOR_PORTS:
        raise CliSandboxError(f"the CLI daemon URL {daemon_url!r} names no family daemon port")
    return port


def _check_run_database(run: RunDatabase) -> None:
    """Admit only the run's own derived harness database on the isolated test hub.

    The redirect check reads an empty env: the CLI child's env is built from nothing, so no
    libpq variable of this process reaches it.
    """
    if HARNESS_DATABASE_PATTERN.fullmatch(run.name) is None:
        raise CliSandboxError(f"the CLI database {run.name!r} is not a per-run harness database")
    try:
        check_derived_url(run.url, run.name, env={})
    except HubGuardError as exc:
        raise CliSandboxError(f"the CLI database URL is not the run's own database: {exc}") from exc


def _write_private(path: Path, text: str | bytes) -> None:
    """Write ``path`` at mode 0600 through a sibling file, so no reader sees a partial file."""
    staged = path.with_name(f".{path.name}.staged")
    staged.unlink(missing_ok=True)
    descriptor = os.open(staged, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "wb") as handle:
        handle.write(text.encode("utf-8") if isinstance(text, str) else text)
    staged.chmod(0o600)
    os.replace(staged, path)


def _check_envelope_key(envelope_key: Path) -> None:
    """Refuse an envelope key file that is a link, lies under the account's real home, or is
    not a regular file. The refusal names the path, never the key.
    """
    if envelope_key.is_symlink():
        raise CliSandboxError(f"the envelope key {envelope_key} is a link, not a file of its own")
    resolved = envelope_key.resolve()
    if resolved.is_relative_to(real_home().resolve()):
        raise CliSandboxError(f"the envelope key {resolved} lies under the real home")
    if not resolved.is_file():
        raise CliSandboxError(f"the envelope key {resolved} is not a file")


def _check_run_dirs(root: Path, *directories: Path) -> None:
    """Refuse a sandbox home or cwd that is a link or leads out of the run ``root``, so nothing
    the sandbox writes or removes under it lands outside the root.
    """
    for path in directories:
        if path.is_symlink():
            raise CliSandboxError(
                f"the CLI sandbox's {path.name} is a link that may leave the run root"
            )
        if path.exists() and not path.resolve().is_relative_to(root):
            raise CliSandboxError(f"the CLI sandbox's {path.name} leaves the run root {root}")


def _check_bin_layout(root: Path, home: Path) -> None:
    """Refuse a home whose managed bin directories, ``bin`` (where the CLI's install check looks)
    or ``.gobby/bin`` (where its native binary resolver looks), or ``.gobby`` itself, is a link or
    leads out of the run ``root``, so no gdaemon is ever installed outside it.
    """
    for relative in (INSTALL_BIN_DIR, MANAGED_BIN_DIR.parent, MANAGED_BIN_DIR):
        path = home / relative
        if path.is_symlink():
            raise CliSandboxError(
                f"the CLI home's {relative} is a link that may leave the run root"
            )
        if path.exists() and not path.resolve().is_relative_to(root):
            raise CliSandboxError(f"the CLI home's {relative} leaves the run root {root}")


def _write_bootstrap(path: Path, values: Mapping[str, Any]) -> None:
    """Write the bootstrap ``values`` to ``path`` at mode 0600."""
    _write_private(path, yaml.safe_dump(dict(values), sort_keys=False))


def _check_sealed_bootstrap(values: Mapping[str, Any], placeholders: Mapping[str, str]) -> None:
    """Refuse bootstrap ``values`` that do not name each key the shared sealed bootstrap file
    pins, with its value once ``placeholders`` are expanded.

    The refusal names the key and the file's aliased value, never the expanded one, so no run
    database URL is printed.
    """
    shared = json.loads(SEALED_BOOTSTRAP_FILE.read_text(encoding="utf-8"))
    if not isinstance(shared, dict) or not shared:
        raise CliSandboxError(f"{SEALED_BOOTSTRAP_FILE.name} names no sealed bootstrap key")
    for key, aliased in shared.items():
        expected = str(aliased)
        for placeholder, value in placeholders.items():
            expected = expected.replace(placeholder, value)
        if key not in values:
            raise CliSandboxError(
                f"the sealed CLI bootstrap names no {key}, which {SEALED_BOOTSTRAP_FILE.name} pins"
            )
        if str(values[key]) != expected:
            raise CliSandboxError(
                f"the sealed CLI bootstrap's {key} is not {aliased!r}, the value "
                f"{SEALED_BOOTSTRAP_FILE.name} pins"
            )


def checkout_gdaemon() -> Path:
    """The gdaemon this checkout builds, the binary a CLI that opens the hub applies schema with."""
    return build_checkout_gdaemon(REPO_ROOT, os.environ, "gdaemon")


def _install_gdaemon(home: Path, gdaemon: Path) -> None:
    """Copy ``gdaemon`` to the home's managed bin directory through a sibling file, and hard-link
    that copy into the home's install bin directory, so the CLI's install check and its native
    binary resolver name one file.

    A copy whose size and modification time already match the source is kept, so reopening a
    family's home does not copy the binary again for every case.
    """
    bin_dir = home / MANAGED_BIN_DIR
    bin_dir.mkdir(parents=True, exist_ok=True)
    installed = bin_dir / "gdaemon"
    source = gdaemon.stat()
    current = installed.stat() if installed.is_file() and not installed.is_symlink() else None
    if current is None or (current.st_size, current.st_mtime_ns) != (
        source.st_size,
        source.st_mtime_ns,
    ):
        staged = bin_dir / ".gdaemon.staged"
        staged.unlink(missing_ok=True)
        shutil.copy2(gdaemon, staged)
        staged.chmod(0o755)
        os.replace(staged, installed)
    install_dir = home / INSTALL_BIN_DIR
    install_dir.mkdir(parents=True, exist_ok=True)
    checked = install_dir / "gdaemon"
    if checked.is_file() and not checked.is_symlink() and os.path.samefile(checked, installed):
        return
    linked = install_dir / ".gdaemon.staged"
    linked.unlink(missing_ok=True)
    os.link(installed, linked)
    os.replace(linked, checked)


def open_cli_sandbox(
    root: Path,
    *,
    run: RunDatabase,
    daemon_url: str,
    credential: str,
    websocket_port: int | None = None,
    gdaemon: Path | None = None,
    envelope_key: Path | None = None,
) -> CliSandbox:
    """Seal a CLI home under ``root`` bound to ``daemon_url``, ``run`` and ``credential``.

    Refuses a daemon URL that is not loopback or names an operator port, a database other than
    the run's own derived harness database, a root at or under the account's real home, and a
    bootstrap that does not name each key ``SEALED_BOOTSTRAP_FILE`` pins with its value, the
    file the Rust replay's sealed bootstrap is held to too, an envelope key that is a link, lies
    under the real home or is no file, a home or cwd that is a link or leads out of the run root,
    and a home whose ``bin``, ``.gobby`` or ``.gobby/bin`` is
    a link or leads out of the run root. The checks run before anything is
    written. Reopening a family's root rewrites its bootstrap.yaml
    for the daemon and database it is bound to now, its machine_id file with
    ``SANDBOX_MACHINE_ID`` and its envelope key; the home's other files are kept. The
    websocket and UI ports are the family daemon's or free ones, never an operator default.
    ``gdaemon`` is the binary the home's managed bin directory is to hold as its gdaemon, hard
    linked into the home's ``bin`` where the CLI's install check looks.
    ``envelope_key`` is the isolated daemon's envelope key file, which the home holds as its own
    ``.secret_kek`` copy at mode 0600, so the CLI unwraps the data key its daemon wrapped.
    """
    port = _daemon_port(daemon_url)
    _check_run_database(run)
    if not credential:
        raise CliSandboxError("a CLI sandbox needs a credential minted for this run")
    resolved = root.resolve()
    account = real_home().resolve()
    if resolved.is_relative_to(account):
        raise CliSandboxError(f"the CLI sandbox root {resolved} lies under the real home")
    home = resolved / "home"
    cwd = resolved / "cwd"
    files_home = home / "files"
    websocket = websocket_port or e2e.find_free_port()
    ui = e2e.find_free_port()
    bootstrap = {
        "datastore_mode": "local",
        "bind_host": "127.0.0.1",
        "daemon_port": port,
        "websocket_port": websocket,
        "ui_port": ui,
        "database_url": run.url,
        "files_home": str(files_home),
        "api_key": credential,
    }
    _check_sealed_bootstrap(
        bootstrap,
        {"@port:daemon@": str(port), "@run:database_url@": run.url, "@root:home@": str(home)},
    )
    if envelope_key is not None:
        _check_envelope_key(envelope_key)
    _check_run_dirs(resolved, home, cwd)
    _check_bin_layout(resolved, home)
    for directory in (files_home, cwd):
        directory.mkdir(parents=True, exist_ok=True)
    _write_stubs(resolved)
    if gdaemon is not None:
        _install_gdaemon(home, gdaemon)
    if envelope_key is not None:
        _write_private(home / KEK_NAME, envelope_key.read_bytes())
    _write_private(home / "machine_id", SANDBOX_MACHINE_ID)
    _write_bootstrap(home / "bootstrap.yaml", bootstrap)
    return CliSandbox(
        root=resolved,
        home=home,
        cwd=cwd,
        daemon_url=daemon_url,
        database_url=run.url,
        credential=credential,
        websocket_port=websocket,
        ui_port=ui,
    )


def uninstall_case_home(sandbox: CliSandbox, invocation: Mapping[str, Any]) -> None:
    """Remove the install a case's ``uninstalled_home`` key asks to remove from its sealed home.

    Only ``bootstrap.yaml`` and ``bin/gdaemon`` of ``sandbox.home`` are ever removed. The key's
    one admitted value is ``true``; any other value is refused, as is a removal through a link
    (the home itself, ``bin``, ``bootstrap.yaml`` or ``bin/gdaemon`` planted as one), before
    anything is removed.
    Reopening the family's home (``open_cli_sandbox``) writes both files back.
    """
    if UNINSTALLED_HOME_KEY not in invocation:
        return
    if invocation[UNINSTALLED_HOME_KEY] is not True:
        raise CliSandboxError(f"{UNINSTALLED_HOME_KEY} must be true; it names no path")
    home = sandbox.home
    _check_run_dirs(sandbox.root, home)
    for relative in (INSTALL_BIN_DIR, *UNINSTALLED_HOME_FILES):
        if (home / relative).is_symlink():
            raise CliSandboxError(
                f"the CLI home's {relative} is a link; {UNINSTALLED_HOME_KEY} removes nothing "
                "through one"
            )
    for relative in UNINSTALLED_HOME_FILES:
        (home / relative).unlink(missing_ok=True)


def cli_run_text(sandbox: CliSandbox, *, archive: Path | None = None) -> RunText:
    """What a CLI case's output may name that differs per run: the sandbox's roots and ports,
    and the run database's name and hub user, read from the sandbox's database URL.

    The roots are the sandbox root, its home and its cwd, plus the host paths a traceback or a
    usage line can print: the checkout, its venv and the interpreter's base prefix, and the
    ``archive`` cwd fixture's archive when the case runs beside one. The ports are the family
    daemon's and the websocket and UI ports its bootstrap.yaml names.
    """
    ports = {
        "daemon": _daemon_port(sandbox.daemon_url),
        "websocket": sandbox.websocket_port,
        "ui": sandbox.ui_port,
    }
    roots = {
        "sandbox": str(sandbox.root),
        "home": str(sandbox.home),
        "cwd": str(sandbox.cwd),
        "checkout": str(REPO_ROOT),
        "venv": str(CHECKOUT_VENV),
        "interpreter": venv_base_prefix(CHECKOUT_VENV),
    }
    if archive is not None:
        roots["archive"] = str(archive)
    run = run_text(roots, {name: port for name, port in ports.items() if port})
    return with_run_database(run, sandbox.database_url)


@functools.cache
def venv_base_prefix(venv: Path) -> str:
    """The ``sys.base_prefix`` of ``venv``'s interpreter, the one the CLI entry point runs under.

    The interpreter is asked, with an empty environment, rather than read from this process,
    because pytest may run under another interpreter. The Rust replay asks it the same way, so
    both alias the same prefix.
    """
    python = venv / "bin" / "python"
    try:
        result = subprocess.run(
            [str(python), "-I", "-c", "import sys; print(sys.base_prefix)"],
            env={},
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            check=False,
            timeout=CLI_TIMEOUT_SECONDS,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise CliSandboxError(f"the venv interpreter {python}: {exc}") from exc
    prefix = result.stdout.rstrip()
    if result.returncode != 0 or not prefix:
        raise CliSandboxError(f"the venv interpreter {python} reports no base prefix")
    return prefix


def cli_env(sandbox: CliSandbox, *, edge: CliProviderEdge | None = None) -> dict[str, str]:
    """The CLI child's whole environment, built from nothing for ``sandbox``.

    PATH leads with the sandbox's stub directory, then the checkout's venv, then the isolation
    module's system directories. The database URL and the credential reach the child only
    through the home's bootstrap.yaml. With the run's provider ``edge`` the child's provider
    calls go through it (``edge_env``) and loopback stays direct; with none it names no proxy.
    """
    path = [str(stub_dir(sandbox)), str(CLI_ENTRY_POINT.parent), *SYSTEM_PATH_DIRS]
    return {
        "PATH": os.pathsep.join(path),
        "HOME": str(sandbox.home),
        "GOBBY_HOME": str(sandbox.home),
        "GOBBY_TEST_PROTECT": "1",
        E2E_ISOLATED_HOME_ENV: str(sandbox.home),
        "GOBBY_DAEMON_URL": sandbox.daemon_url,
        "LANG": "C.UTF-8",
        "COLUMNS": "80",
        **(edge_env(edge) if edge is not None else {}),
    }


def invocation_timeout(invocation: Mapping[str, Any]) -> float:
    """The case's ``timeout_s`` (a positive number), or CLI_TIMEOUT_SECONDS when it gives none."""
    if "timeout_s" not in invocation:
        return CLI_TIMEOUT_SECONDS
    value = invocation["timeout_s"]
    if isinstance(value, bool) or not isinstance(value, int | float) or value <= 0:
        raise CorpusError(f"invocation timeout_s must be a positive number, not {value!r}")
    return float(value)


def run_cli(
    argv: Sequence[str],
    *,
    sandbox: CliSandbox,
    stdin: str | None,
    timeout_s: float,
    binary: Path | None = None,
    shown_argv: Sequence[str] | None = None,
    edge: CliProviderEdge | None = None,
) -> CliRun:
    """Run ``binary`` (the checkout's gobby entry point by default) in ``sandbox``.

    The child leads its own process group, so an expired timeout kills everything it started
    and its pipes close; the expiry is returned as a failed run, never raised. Its notice names
    ``shown_argv`` (by default ``argv``): a cli case passes its raw argv, so no run value a
    placeholder expands to, such as the run database URL, reaches the recorded stderr. A run is
    refused before its child starts when any stubbed external tool resolves outside the stub directory.
    With the run's provider ``edge`` the child's provider calls go through it.
    """
    command = [str(binary if binary is not None else CLI_ENTRY_POINT), *argv]
    env = cli_env(sandbox, edge=edge)
    _check_stubs(sandbox, env["PATH"])
    with subprocess.Popen(
        command,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        cwd=str(sandbox.cwd),
        encoding="utf-8",
        errors="replace",
        start_new_session=True,
    ) as child:
        try:
            stdout, stderr = child.communicate(input=stdin or "", timeout=timeout_s)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            stdout, stderr = child.communicate()
            shown = argv if shown_argv is None else shown_argv
            notice = f"gobby {' '.join(shown)} timed out after {timeout_s}s\n"
            exit_code = child.returncode or -int(signal.SIGKILL)
            response = {"exit": exit_code, "stdout": stdout, "stderr": stderr + notice}
            return CliRun(response=response, timed_out=True)
    return CliRun(response={"exit": child.returncode, "stdout": stdout, "stderr": stderr})


def send_cli_case(
    case: Mapping[str, Any],
    *,
    run: RunDatabase,
    daemon: RecorderDaemon,
    scratch: Path,
    cli_files: Sequence[CliFilesCapture] = (),
    edge: CliProviderEdge | None = None,
    seeded_checkout: Path | None = None,
) -> dict[str, Any]:
    """Run one cli case in its family's sealed home, bound to ``daemon`` and ``run``.

    The credential is the daemon's bootstrap key, minted when the run's daemon started. The
    child runs in the case's cwd fixture (``recorder_v3_cli_fixtures``), which can be the
    case's seeded checkout. Its stdout and stderr come back with the sandbox's roots (that
    cwd among them) and ports, and the ids, timestamps
    and SHAs they print, aliased (``cli_text_aliases``), so runs with different homes, ports and
    clocks compare equal. The CLI send policy (``cli_send_policy``) checks the case before its
    child starts and expands the run placeholders in its argv; a refused case runs nothing. Each
    ``cli_files`` capture is armed once the sandbox and the cwd are open, before the child starts,
    and so is each open external argv capture view of the sandbox, with the same run text the
    response is aliased with. A timeout notice names the case's raw argv, never the expanded one.
    With the run's provider ``edge`` the child's provider calls go through it, so a case's
    ``provider_edge`` capture holds them as an HTTP case's holds its daemon's. The child reaches
    the edge through its own relay (``cli_edge_relay``). A request the edge logged while the
    child ran, to a host no edge script answers and that the child's relay was asked for, fails
    the case closed (``CliProviderEdgeError``, naming the case and the host); one only the run's
    daemon sent meanwhile does not.
    """
    from tests.contracts.recorder_v3_cli_fixtures import (
        archive_path,
        arm_cli_files,
        open_case_cwd,
        reset_service_start,
        stage_aged_build_cache,
        stage_transcript_archive,
    )

    invocation = case["invocation"]
    opened = open_cli_sandbox(
        cli_sandbox_root(scratch, str(case["family"])),
        run=run,
        daemon_url=daemon.http_url,
        credential=daemon.operator_token(),
        websocket_port=daemon.ws_port,
        gdaemon=checkout_gdaemon(),
        envelope_key=getattr(daemon, "envelope_key", None),
    )
    project_dir = getattr(daemon, "project_dir", None)
    cwd = open_case_cwd(
        opened,
        case,
        project_dir=project_dir,
        seeded_checkout=seeded_checkout,
        run_root=daemon.home.parent if seeded_checkout is not None else None,
    )
    sandbox = replace(opened, cwd=cwd)
    sent = check_cli_send(
        case, home=sandbox.home, cwd=sandbox.cwd, database_url=sandbox.database_url
    )
    uninstall_case_home(sandbox, invocation)
    if invocation.get(RESET_SERVICE_START_KEY, False):
        reset_service_start(sandbox)
    stage_transcript_archive(sandbox, invocation)
    stage_aged_build_cache(sandbox, invocation)
    arm_cli_files(cli_files, sandbox)
    run_roots = cli_run_text(sandbox, archive=archive_path(case, sandbox.cwd))
    for view in _OPEN_ARGV_CAPTURES.get(sandbox.root, ()):
        view.run = run_roots
    # Read, never cleared: the case boundary owns the edge's generation and its capture views.
    earlier = len(edge.hits()) if edge is not None else 0
    with contextlib.ExitStack() as stack:
        # The child reaches the edge through a relay of its own, so the relay's log says which
        # of the edge's hits are the child's and which the run's daemon sent meanwhile.
        relay = stack.enter_context(ChildEdgeRelay(edge)) if edge is not None else None
        result = run_cli(
            sent.argv,
            sandbox=sandbox,
            stdin=invocation.get("stdin"),
            timeout_s=invocation_timeout(invocation),
            shown_argv=invocation["argv"],
            edge=relay,
        )
    if edge is not None and relay is not None:
        check_edge_hits(str(case["name"]), edge.hits()[earlier:], relay.hosts())
    return alias_cli_response(result.response, run_roots)
