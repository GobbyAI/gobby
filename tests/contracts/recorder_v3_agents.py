"""Scripted fake agents on the isolated daemon's PATH for a recording family.

A family whose cases start agent sessions (the WS chat family) declares a ``fake_agents``
startup key in the manifest: a map from an agent wire client's binary name (``claude``,
``codex`` or ``grok``, see ``tests.contracts.agent_wire.loader.CLIENTS``) to that agent's session
script, a path relative to the v3 corpus directory. ``install_family_agents`` installs the agent
wire launcher for each named binary in the run's own PATH directory (the ``path-bin`` directory
the isolated daemon's PATH starts with) and copies each script beside its launcher as
``<binary>.script.json``, where the fake agent reads it. The daemon's own binary lookups then find
the fake by name, so nothing in the daemon is patched and no real agent CLI is reached.

A binary the agent wire family does not know, or a script that does not exist, is refused with
``FakeAgentsError`` before anything is written.

``apply_run_startup`` is the daemon start's applier for one startup entry: it installs the
entry's fake agents, then applies the rest through the engine startup when the entry declares
``engines`` and through the family startup otherwise.
"""

from __future__ import annotations

import json
import shutil
import time
from collections.abc import Mapping
from pathlib import Path, PurePosixPath
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.agent_wire import loader
from tests.contracts.pilot_family import V3_DIR
from tests.contracts.recorder_v3_isolation import PATH_BIN_NAME

FAKE_AGENTS_KEY = "fake_agents"
SCRIPT_SUFFIX = ".script.json"
# The engine switches that need the loopback LLM edge, which apply_run_startup starts none of.
EDGE_SWITCHES = ("memory", "code_index")
# The daemon log line that follows the back notice of a start (gobby.sessions.daemon_notices).
BACK_NOTICE_LINE = "Daemon notice sent:"
BACK_NOTICE_CAP_SECONDS = 120.0
BACK_NOTICE_POLL_SECONDS = 0.25


class FakeAgentsError(ValueError):
    """A fake_agents block names an unknown binary or a missing script."""


def _scripts(block: Mapping[str, Any], root: Path) -> dict[str, Path]:
    agents = block.get(FAKE_AGENTS_KEY)
    if not isinstance(agents, Mapping) or not agents:
        raise FakeAgentsError(f"{FAKE_AGENTS_KEY} must map agent binaries to script paths")
    scripts: dict[str, Path] = {}
    for binary, relative in agents.items():
        if binary not in loader.CLIENTS:
            raise FakeAgentsError(
                f"{FAKE_AGENTS_KEY} names {binary!r}, which is not one of {loader.CLIENTS}"
            )
        path = PurePosixPath(str(relative))
        if path.is_absolute() or ".." in path.parts or path.suffix != ".json":
            raise FakeAgentsError(f"the {binary} script {relative!r} is not a relative .json path")
        script = root / path
        if not script.is_file():
            raise FakeAgentsError(f"the {binary} script {relative!r} does not exist")
        scripts[str(binary)] = script
    return scripts


class FamilyAgentLaunchers(dict[str, Path]):
    """Launchers keyed by binary, with every file installed on the run PATH."""

    path_bin_entries: set[str]


def install_family_agents(
    block: Mapping[str, Any], path_bin: Path, *, root: Path = V3_DIR
) -> FamilyAgentLaunchers:
    """Install the named fake agents and report their launchers and PATH files.

    Every script is checked before the first write. The agent wire installer writes a launcher
    for each of its clients, and the launchers of binaries the block does not name are removed
    again. Beside the launchers each fake finds its script and an empty baseline (a fake refuses
    to start without one); the recording reads the daemon's WS frames, never a fake's capture.
    """
    scripts = _scripts(block, root)
    launchers = FamilyAgentLaunchers(loader.install_fakes(path_bin))
    for binary in [name for name in launchers if name not in scripts]:
        for unnamed in (path_bin / binary, path_bin / f"{binary}.cmd"):
            unnamed.unlink(missing_ok=True)
        del launchers[binary]
    written = {loader.BASELINE_FILE}
    for binary, script in scripts.items():
        script_name = f"{binary}{SCRIPT_SUFFIX}"
        shutil.copyfile(script, path_bin / script_name)
        # On Windows the loader returns the .cmd wrapper beside the bare launcher.
        written.update((binary, launchers[binary].name, script_name))
    (path_bin / loader.BASELINE_FILE).write_text(json.dumps({}) + "\n", encoding="utf-8")
    launchers.path_bin_entries = written
    return launchers


def await_back_notice(home: Path, *, cap_seconds: float = BACK_NOTICE_CAP_SECONDS) -> None:
    """Wait until the started daemon has sent its back notice, which its log line marks.

    A healthy start announces itself to every live session once its subsystems are up, as a
    wake turn. A family whose cases start agent sessions waits for that announcement before its
    first case, so no session a case starts receives it in one recording order and not the
    other. The line is written whether or not the notice found a recipient.
    """
    log = home / "logs" / "daemon.log"
    deadline = time.monotonic() + cap_seconds
    while time.monotonic() < deadline:
        if log.is_file() and BACK_NOTICE_LINE in log.read_text(errors="replace"):
            return
        time.sleep(BACK_NOTICE_POLL_SECONDS)
    raise FakeAgentsError(f"the daemon sent no back notice within {cap_seconds}s")


def apply_run_startup(
    entry: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    project_root: Path,
    machine_id: str,
    signer_secrets: Mapping[str, str] | None = None,
) -> tuple[str, ...]:
    """Apply one daemon's startup entry and return the files installed on its run PATH.

    The fake agents go into the run root's ``path-bin``; the fixture MCP servers are installed,
    started and registered by ``recorder_v3_mcp_fixtures``. An entry with ``engines`` is applied
    through the engine startup with run-unique stores, issued for removal at exit. A switch that
    needs the LLM edge is refused, so no embedding value is written without an edge to serve it.
    """
    from tests.contracts import recorder_v3_stores as stores
    from tests.contracts.recorder_v3_engines import issue_stores
    from tests.contracts.recorder_v3_mcp_fixtures import MCP_FIXTURES_KEY, install_mcp_fixtures
    from tests.contracts.recorder_v3_startup import apply_family_startup

    written: set[str] = set()
    run_keys = (FAKE_AGENTS_KEY, MCP_FIXTURES_KEY)
    family = {key: value for key, value in entry.items() if key not in run_keys}
    if FAKE_AGENTS_KEY in entry:
        path_bin = project_root / PATH_BIN_NAME
        path_bin.mkdir(parents=True, exist_ok=True)
        written.update(install_family_agents(entry, path_bin).path_bin_entries)
    if MCP_FIXTURES_KEY in entry:
        written.update(
            install_mcp_fixtures(
                entry[MCP_FIXTURES_KEY], database=database, project_root=project_root
            )
        )
    if stores.ENGINES_KEY not in family:
        apply_family_startup(
            family,
            database=database,
            home=home,
            project_root=project_root,
            machine_id=machine_id,
            signer_secrets=signer_secrets,
        )
        return tuple(sorted(written))
    switches = family[stores.ENGINES_KEY]
    edged = [name for name in EDGE_SWITCHES if isinstance(switches, Mapping) and switches.get(name)]
    if edged:
        raise stores.EngineStartupError(
            f"the {edged[0]} engine switch needs the LLM edge, and this daemon start has none"
        )
    # With no edge switch on, the entry builder reads neither the edge URL nor the dimension.
    run_entry = stores.engine_startup_entry(
        family, stores=issue_stores(), edge_base_url="", embedding_dim=0
    )
    stores.apply_engine_startup(
        run_entry,
        database=database,
        home=home,
        project_root=project_root,
        machine_id=machine_id,
        signer_secrets=signer_secrets,
    )
    return tuple(sorted(written))
