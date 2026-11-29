"""Scripted fixture MCP servers for a recording family's daemon: launched, registered, stopped.

A family whose cases drive the external MCP pool (the mux family) declares an ``mcp_fixtures``
startup key in the manifest: a list of ``{"name", "transport", "script"}`` entries, where
``transport`` is ``stdio`` or ``http`` and ``script`` names a file in
``tests/contracts/fixtures/mcp/scripts/`` that serves a server of that ``name``.

``install_mcp_fixtures`` runs before the daemon starts. A stdio fixture gets a launcher of its
name in the run's ``path-bin``, the directory the isolated daemon's PATH starts with, so a
server row names the bare command and no committed case holds a host path. An http fixture is
started on a free loopback port, with its working directory under the run root, and its URL is
kept in the run's fixture directory. Every fixture is then registered as a global MCP server
row, so the daemon loads it at start and connects it on first use, as the pool does any lazy
server.

An entry may also name a ``template`` and its ``template_values``: a stdio instance of that
template, served by the fixture its script names. The launcher takes the script's server name,
so the instance's own name need not be the script's, and every instance of one template names
the same script. The template is written as a user-owned global row whose command is that
launcher and whose params are its instances' value names, and each instance row is expanded from
it as the daemon's start re-expands every instance, so the start launches the fixture. A value
that starts with ``@mcp_fixture_dir@/`` names a file in the fixture directory and is stored as
that file's path; the server listing shows no plain template value.

A case names an http fixture's URL with the send-time token ``@mcp_fixture_url:<name>@``;
``expand`` replaces it just before the request leaves, so the case bytes hold no port.
``stop_mcp_fixtures`` stops every http fixture the run started. The isolated daemon calls it
inside the daemon start's scope, before that scope exits and checks that no process of the run
is left, and again in its own teardown as a backstop.
"""

from __future__ import annotations

import json
import os
import re
import signal
import subprocess
import sys
import time
import uuid
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path, PurePosixPath
from typing import TYPE_CHECKING, Any

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.pilot_family import CONTRACTS_DIR
from tests.contracts.recorder_v3_isolation import PATH_BIN_NAME

if TYPE_CHECKING:
    from gobby.mcp_proxy.templates import MCPServerTemplate

MCP_FIXTURES_KEY = "mcp_fixtures"
FIXTURE_DIR = CONTRACTS_DIR / "fixtures" / "mcp"
STDIO_SERVER = FIXTURE_DIR / "stdio_server.py"
HTTP_SERVER = FIXTURE_DIR / "http_server.py"
SCRIPTS_DIR = FIXTURE_DIR / "scripts"
ENTRY_KEYS = frozenset({"name", "transport", "script"})
TEMPLATE_KEYS = frozenset({"template", "template_values"})
TRANSPORTS = ("stdio", "http")
FIXTURE_DIR_TOKEN = "@mcp_fixture_dir@/"
NAME = re.compile(r"[a-z][a-z0-9-]*")
# The run directory that holds the http fixtures' ready files, pids, logs and URLs.
RUN_FIXTURE_DIR = "mcp-fixtures"
URLS_FILE = "urls.json"
READY_CAP_SECONDS = 30.0
READY_POLL_SECONDS = 0.05
STOP_CAP_SECONDS = 10.0
TOKEN = re.compile(r"@mcp_fixture_url:([a-z][a-z0-9-]*)@")
FIXTURE_ID_NAMESPACE = uuid.UUID("6d75785f-6669-7874-7572-655f69643031")


class McpFixturesError(ValueError):
    """An mcp_fixtures block is malformed, or a fixture did not start."""


@dataclass(frozen=True)
class FixtureEntry:
    """One checked entry: a fixture server, or a template instance a stdio fixture serves."""

    name: str
    transport: str
    script: str
    served: str
    """The server name the script serves, which names the stdio launcher."""
    template: str | None = None
    values: Mapping[str, str] = field(default_factory=dict)


def _fixture_file(name: str, value: str) -> str:
    """``value`` with a leading fixture directory token replaced by that directory's path."""
    if not value.startswith(FIXTURE_DIR_TOKEN):
        return value
    file_name = value.removeprefix(FIXTURE_DIR_TOKEN)
    path = FIXTURE_DIR / file_name
    if len(PurePosixPath(file_name).parts) != 1 or not path.is_file():
        raise McpFixturesError(f"the fixture {name} value {value!r} names no fixture file")
    return str(path)


def _template_values(name: str, values: Any) -> dict[str, str]:
    if not isinstance(values, Mapping) or not values:
        raise McpFixturesError(f"the fixture {name} template_values must be a non-empty object")
    if not all(isinstance(key, str) and isinstance(item, str) for key, item in values.items()):
        raise McpFixturesError(f"the fixture {name} template_values must map names to strings")
    return {key: _fixture_file(name, item) for key, item in values.items()}


def _entry(entry: Any, names: set[str]) -> FixtureEntry:
    keys = set(entry) if isinstance(entry, Mapping) else set()
    if not isinstance(entry, Mapping) or keys not in (ENTRY_KEYS, ENTRY_KEYS | TEMPLATE_KEYS):
        raise McpFixturesError(
            f"a fixture entry takes exactly {sorted(ENTRY_KEYS)}, with both or neither of "
            f"{sorted(TEMPLATE_KEYS)}: {entry}"
        )
    name, transport, script = (str(entry[key]) for key in ("name", "transport", "script"))
    if not NAME.fullmatch(name) or name in names:
        raise McpFixturesError(f"the fixture name {name!r} is malformed or repeated")
    if transport not in TRANSPORTS:
        raise McpFixturesError(f"the fixture {name} transport {transport!r} is not stdio/http")
    path = PurePosixPath(script)
    if len(path.parts) != 1 or path.suffix != ".json" or not (SCRIPTS_DIR / script).is_file():
        raise McpFixturesError(f"the fixture {name} script {script!r} is not a scripts file")
    served = str(
        (json.loads((SCRIPTS_DIR / script).read_text(encoding="utf-8")).get("server") or {}).get(
            "name"
        )
    )
    if "template" not in entry:
        if served != name:
            raise McpFixturesError(f"the script {script} does not serve a server named {name}")
        return FixtureEntry(name, transport, script, served)
    template = entry["template"]
    if not isinstance(template, str) or not template:
        raise McpFixturesError(f"the fixture {name} template must be a non-empty string")
    if transport != "stdio" or not NAME.fullmatch(served):
        raise McpFixturesError(f"the template instance {name} needs a stdio script, not {script}")
    values = _template_values(name, entry["template_values"])
    return FixtureEntry(name, transport, script, served, template, values)


def _entries(block: Any) -> list[FixtureEntry]:
    if not isinstance(block, list) or not block:
        raise McpFixturesError(f"{MCP_FIXTURES_KEY} must list fixture servers")
    entries: list[FixtureEntry] = []
    names: set[str] = set()
    for raw in block:
        entry = _entry(raw, names)
        names.add(entry.name)
        entries.append(entry)
    # One launcher per served name and one command per template: each names a single script.
    for label, key in (("launcher", "served"), ("template", "template")):
        scripts: dict[str, set[str]] = {}
        for entry in entries:
            owner = getattr(entry, key)
            if owner is not None and entry.transport == "stdio":
                scripts.setdefault(owner, set()).add(entry.script)
        shared = sorted(owner for owner, found in scripts.items() if len(found) > 1)
        if shared:
            raise McpFixturesError(f"each {label} must name one script: {shared}")
    return entries


def _launcher_source(script: Path) -> str:
    """A launcher that runs the stdio fixture server on ``script`` with this interpreter."""
    argv = [sys.executable, "-I", str(STDIO_SERVER), str(script)]
    return (
        f"#!{sys.executable}\n"
        '"""Fixture MCP server launcher: the scripted stdio server under this command name."""\n'
        "import os\n"
        "import sys\n\n"
        f"os.execv({sys.executable!r}, [*{argv!r}, *sys.argv[1:]])\n"
    )


def _install_launcher(path_bin: Path, name: str, script: Path) -> tuple[str, ...]:
    launcher = path_bin / name
    launcher.write_text(_launcher_source(script), encoding="utf-8")
    launcher.chmod(0o755)
    if os.name == "nt":
        # Windows resolves a bare name through PATHEXT, so the name needs a .cmd beside it.
        command = path_bin / f"{name}.cmd"
        command.write_text(f'@"{sys.executable}" "{launcher}" %*\r\n', encoding="utf-8")
        return name, command.name
    return (name,)


def _start_http(run_dir: Path, name: str, script: Path) -> str:
    ready = run_dir / f"{name}.ready"
    log = run_dir / f"{name}.log"
    command = [sys.executable, "-I", str(HTTP_SERVER), "--script", str(script)]
    command += ["--port", "0", "--ready-file", str(ready)]
    with log.open("w", encoding="utf-8") as output:
        process = subprocess.Popen(
            command, cwd=run_dir, stdin=subprocess.DEVNULL, stdout=output, stderr=output
        )
    (run_dir / f"{name}.pid").write_text(str(process.pid), encoding="utf-8")
    deadline = time.monotonic() + READY_CAP_SECONDS
    while time.monotonic() < deadline and process.poll() is None:
        if ready.is_file():
            return ready.read_text(encoding="utf-8").strip()
        time.sleep(READY_POLL_SECONDS)
    raise McpFixturesError(
        f"the http fixture {name} wrote no URL within {READY_CAP_SECONDS}s "
        f"(exit {process.poll()}): {log.read_text(encoding='utf-8', errors='replace')[-2000:]}"
    )


def _template(name: str, entries: list[FixtureEntry]) -> MCPServerTemplate:
    """The template the instances named ``name`` share: their launcher and their value names."""
    from gobby.mcp_proxy.templates import MCPServerTemplate

    instances = [entry for entry in entries if entry.template == name]
    params = sorted({key for entry in instances for key in entry.values})
    return MCPServerTemplate.from_definition(
        {
            "name": name,
            "description": f"Fixture MCP server template served by {instances[0].served}",
            "version": 1,
            "transport": "stdio",
            "command": instances[0].served,
            "args": [],
            "params": [{"name": param} for param in params],
        }
    )


def _register_templates(
    database: PostgresHubDatabase, entries: list[FixtureEntry]
) -> dict[str, tuple[str, MCPServerTemplate]]:
    """Write each template the entries name as a user-owned global row; its id and model."""
    from gobby.storage.mcp import LocalMCPManager
    from gobby.storage.projects import GLOBAL_PROJECT_ID

    written: dict[str, tuple[str, MCPServerTemplate]] = {}
    for entry in entries:
        if entry.template is None or entry.template in written:
            continue
        template = _template(entry.template, entries)
        row = LocalMCPManager(database).upsert_template(
            name=template.name,
            project_id=GLOBAL_PROJECT_ID,
            owner="user",
            definition=template.to_definition(),
        )
        written[entry.template] = (row.id, template)
    return written


def _register(
    database: PostgresHubDatabase,
    entry: FixtureEntry,
    url: str | None,
    templates: Mapping[str, tuple[str, MCPServerTemplate]],
) -> None:
    from gobby.mcp_proxy.templates import expand_template
    from gobby.storage.mcp import LocalMCPManager
    from gobby.storage.projects import GLOBAL_PROJECT_ID

    stdio = entry.transport == "stdio"
    fields: dict[str, Any] = {
        "url": None if stdio else url,
        "command": entry.served if stdio else None,
        "args": [] if stdio else None,
    }
    if entry.template is not None:
        template_id, template = templates[entry.template]
        expanded = expand_template(
            template,
            name=entry.name,
            project_id=GLOBAL_PROJECT_ID,
            values=entry.values,
            description=None,
            secret_exists=lambda _name: False,
        ).config
        fields = {
            "command": expanded.command,
            "args": expanded.args,
            "connect_timeout": expanded.connect_timeout,
            "description": expanded.description,
            "template_id": template_id,
            "template_values": expanded.template_values,
        }
    row = LocalMCPManager(database).insert_server(
        name=entry.name,
        transport=entry.transport,
        project_id=GLOBAL_PROJECT_ID,
        enabled=True,
        **fields,
    )
    if row is None:
        raise McpFixturesError(f"the fixture server {entry.name} is already registered")
    # The row id is fixed by the fixture's name, so a case that names it records it as it is.
    with database.transaction() as connection:
        connection.execute(
            "UPDATE mcp_servers SET id = %s WHERE id = %s",
            (fixture_server_id(entry.name), row.id),
        )


def fixture_server_id(name: str) -> str:
    """The fixed id of the fixture server row named ``name``."""
    return str(uuid.uuid5(FIXTURE_ID_NAMESPACE, name))


def install_mcp_fixtures(
    block: Any, *, database: PostgresHubDatabase, project_root: Path
) -> set[str]:
    """Install, start and register the fixtures, returning the files installed on the run PATH.

    Every entry is checked before the first write or start.
    """
    entries = _entries(block)
    path_bin = project_root / PATH_BIN_NAME
    path_bin.mkdir(parents=True, exist_ok=True)
    run_dir = project_root / RUN_FIXTURE_DIR
    run_dir.mkdir(parents=True, exist_ok=True)
    urls: dict[str, str] = {}
    written: set[str] = set()
    for entry in entries:
        script = SCRIPTS_DIR / entry.script
        if entry.transport == "stdio":
            written.update(_install_launcher(path_bin, entry.served, script))
        else:
            urls[entry.name] = _start_http(run_dir, entry.name, script)
            (run_dir / URLS_FILE).write_text(json.dumps(urls, sort_keys=True), encoding="utf-8")
    templates = _register_templates(database, entries)
    for entry in entries:
        _register(database, entry, urls.get(entry.name), templates)
    return written


def fixture_urls(run_root: Path) -> dict[str, str]:
    """The URLs of the http fixtures the run started, by name; empty when it started none."""
    path = run_root / RUN_FIXTURE_DIR / URLS_FILE
    if not path.is_file():
        return {}
    urls: dict[str, str] = json.loads(path.read_text(encoding="utf-8"))
    return urls


def _map_texts(value: Any, change: Any) -> Any:
    if isinstance(value, str):
        return change(value)
    if isinstance(value, Mapping):
        return {key: _map_texts(item, change) for key, item in value.items()}
    if isinstance(value, list | tuple):
        return [_map_texts(item, change) for item in value]
    return value


def expand(case: Any, *, daemon: Any) -> Any:
    """A copy of ``case`` with every fixture URL token replaced by the run's URL.

    The run root is the parent of the ``daemon``'s home, read only when the case holds a token,
    so a send with no daemon and no token is left alone. A token naming a fixture the run did
    not start is refused, so a case never sends the token itself.
    """
    if not TOKEN.search(json.dumps(case)):
        return case
    if daemon is None:
        raise McpFixturesError("a fixture URL token needs the run's daemon to resolve it")
    urls = fixture_urls(Path(daemon.home).parent)

    def replace(hit: re.Match[str]) -> str:
        url = urls.get(hit[1])
        if url is None:
            raise McpFixturesError(f"the run started no http fixture named {hit[1]}")
        return url

    return _map_texts(case, lambda text: TOKEN.sub(replace, text))


def stop_mcp_fixtures(run_root: Path) -> None:
    """Stop every http fixture the run started: a terminate, then a kill after the cap."""
    run_dir = run_root / RUN_FIXTURE_DIR
    if not run_dir.is_dir():
        return
    for pid_file in sorted(run_dir.glob("*.pid")):
        pid = int(pid_file.read_text(encoding="utf-8"))
        if not _is_fixture(pid, run_dir / f"{pid_file.stem}.ready"):
            # The fixture is gone and its pid may name another process now: nothing to stop.
            pid_file.unlink()
            continue
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pid_file.unlink()
            continue
        deadline = time.monotonic() + STOP_CAP_SECONDS
        while time.monotonic() < deadline and _alive(pid):
            time.sleep(READY_POLL_SECONDS)
        if _alive(pid):
            os.kill(pid, signal.SIGKILL)
        pid_file.unlink()


def _is_fixture(pid: int, ready: Path) -> bool:
    """Whether ``pid`` is still the http fixture this run started with the ``ready`` file."""
    import psutil

    try:
        argv = psutil.Process(pid).cmdline()
    except psutil.ZombieProcess:
        _alive(pid)  # an exited child of this process: reaped here
        return False
    except (psutil.NoSuchProcess, psutil.AccessDenied):
        return False
    return str(HTTP_SERVER) in argv and str(ready) in argv


def _alive(pid: int) -> bool:
    try:
        finished, _status = os.waitpid(pid, os.WNOHANG)
    except ChildProcessError:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return False
        return True
    return finished == 0


def caller_project(context: Any) -> dict[str, str]:
    """The caller project header for the project a case seeded, under its recipe context."""
    from tests.contracts.recorder_v3_credentials import CALLER_PROJECT_HEADER

    return {CALLER_PROJECT_HEADER: str(context.project_id)}


@contextmanager
def bound_cli_session(home: Path, headers: Mapping[str, str] | None) -> Iterator[str | None]:
    """Bind a session credential to this process, as a CLI's SessionStart hook binds it.

    The stdio wrapper runs as this process's child, so it reads the owner-only record keyed by
    this pid under ``home``. ``headers`` are a session recipe's bearer, session and caller
    project headers; with none nothing is bound. A recipe whose headers name no bearer or no
    session is refused, since the record names both. Yields the bound session's project, or
    None. The record is removed when the send ends.
    """
    if headers is None:
        yield None
        return
    from gobby.utils.session_credential_record import cli_pid_key, record_path
    from tests.contracts.recorder_v3_credentials import (
        AUTHORIZATION,
        CALLER_PROJECT_HEADER,
        SESSION_HEADER,
    )

    missing = [name for name in (AUTHORIZATION, SESSION_HEADER) if not headers.get(name)]
    if missing:
        raise McpFixturesError(
            f"a stdio case binds a session credential only; its recipe sends no {missing}"
        )

    record = {
        "token": headers[AUTHORIZATION].removeprefix("Bearer ").strip(),
        "session_id": headers[SESSION_HEADER],
        "project_id": headers.get(CALLER_PROJECT_HEADER, ""),
    }
    path = record_path(home, cli_pid_key(os.getpid()))
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    path.touch(mode=0o600)
    path.write_text(json.dumps(record), encoding="utf-8")
    try:
        yield record["project_id"] or None
    finally:
        path.unlink(missing_ok=True)
