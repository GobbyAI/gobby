"""Prove the start half of a restart before anything is stopped or promoted.

``gobby restart`` and ``gobby cutover`` are stop-then-start with no way back:
``gobby stop`` runs ``launchctl bootout``, so launchd cannot revive the daemon, and
after a cutover the checkout pin matches the new binaries, so rolling the binaries
back is not available either. Both commands therefore run this preflight first and
leave the running daemon alone on refusal.
"""

from __future__ import annotations

import contextlib
import logging
from collections.abc import Callable
from pathlib import Path
from typing import TYPE_CHECKING

from gobby.cli import service_preflight
from gobby.config.agent_build import validate_build_root
from gobby.config.bootstrap import BootstrapConfigError, load_bootstrap, node_daemon_refusal
from gobby.install.bin_set_coherence import BinarySetCoherenceError, probe_set_member_identity
from gobby.paths import get_install_dir
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.schema_contract import (
    SchemaContractError,
    expected_schema_identity,
    plan_schema,
    preflight_schema,
    verify_catalog_test_cluster,
)
from gobby.sync.integrity import dirty_bundled_content_refusal
from gobby.utils.dev import worktree_daemon_refusal

if TYPE_CHECKING:
    from gobby.cli.runtime import CliRuntime

logger = logging.getLogger(__name__)


def serviceless_start_refusal() -> str | None:
    """Name why `gobby start` would refuse this caller, when no service restarts the daemon.

    ``hub-backup``, ``pack`` and ``unpack`` restart through an installed service, which asks
    nothing of the caller, and otherwise through `gobby start`, which does.
    """
    from gobby.cli.installers.service import get_service_status
    from gobby.releases.activation import agent_activation_refusal

    refusal = agent_activation_refusal("start")
    if refusal is None or get_service_status().get("installed"):
        return None
    return f"{refusal}."


def restart_start_refusal(
    runtime: CliRuntime,
    gdaemon: Path | None = None,
    *,
    expected_identity: dict[str, int | str] | None = None,
    warn_unhealthy_services: Callable[[str], object] | None = None,
) -> str | None:
    """Name the reason the start half would fail, or None.

    An unhealthy managed service refuses, because the start half waits on Compose health.
    A caller whose start half never runs Compose, or that restarts the containers itself,
    passes ``warn_unhealthy_services``; it receives the text and the proof passes.

    ``runtime`` is the invocation's CLI runtime, passed explicitly so ``pack`` and
    ``unpack``, which stop the daemon outside a restart, can prove the same start
    half. Its config and hub are read only after the node and worktree refusals, so a
    node never opens the hub to prove a start.

    ``gdaemon=None`` proves the installed set, which is what ``restart`` will start.
    A candidate path proves an unpromoted build, which is what ``cutover`` is about to
    promote. An unreadable hub URL refuses the operation because data migrations
    cannot be proven without the hub.
    Candidate mode also proves the isolated test cluster is reachable before
    cutover runs catalog freshness, and refuses an unreadable hub URL.
    """
    from gobby.storage.schema_divergence import binary_set_apply_refusal, schema_apply_refusal

    # An unreadable bootstrap is not a refusal here; _hub_url reads it the same way.
    with contextlib.suppress(BootstrapConfigError):
        if refusal := node_daemon_refusal(load_bootstrap()):
            return refusal
    if refusal := worktree_daemon_refusal():
        return refusal

    database: HubDatabase | None = None
    if gdaemon is None:
        if refusal := binary_set_apply_refusal():
            return refusal
        database = open_preflight_hub(runtime)
        refusal = (
            schema_apply_refusal(database)
            if expected_identity is None
            else schema_apply_refusal(database, expected_identity=expected_identity)
        )
        if refusal:
            return refusal
    elif refusal := _candidate_identity_refusal(gdaemon, expected_identity=expected_identity):
        return refusal

    if refusal := dirty_bundled_content_refusal(get_install_dir(), database=database):
        return refusal

    config = runtime.read_only_operational_config()
    # The runtime value is what the next start loads, so it is what gets proven here.
    try:
        validate_build_root(config.agent_build.build_root)
    except ValueError as exc:
        return f"agent_build.build_root is invalid: {exc}"
    if config.agent_sandbox.enabled or config.web_chat_sandbox.enabled:
        from gobby.agents.srt_runtime import SrtRuntimeError, verify_srt_installation
        from gobby.cli.install_setup_srt import restage_srt_runner

        try:
            # A landed runner pin changes the checkout before the running
            # daemon restarts. Stage its verified assets before proving start,
            # while the old daemon is still available if installation fails.
            restage_srt_runner()
            verify_srt_installation()
        except SrtRuntimeError as exc:
            return f"Managed SRT sandbox preflight failed: {exc}"

    url = _hub_url(database)
    if url is None:
        if gdaemon is not None:
            return "Candidate catalog preflight requires a readable hub URL; refusing cutover"
        return "Schema data preflight requires a readable hub URL; refusing restart"
    try:
        plan_schema(url, gdaemon=gdaemon)
        preflight_schema(url, gdaemon=gdaemon)
        if gdaemon is not None:
            verify_catalog_test_cluster(url)
    except SchemaContractError as exc:
        return str(exc)

    services = service_preflight.managed_services_refusal()
    if services is not None and warn_unhealthy_services is not None:
        warn_unhealthy_services(services)
        return None
    return services


def _candidate_identity_refusal(
    gdaemon: Path,
    *,
    expected_identity: dict[str, int | str] | None = None,
) -> str | None:
    """Fail closed: anything the probe or expected pin cannot read is a refusal."""
    try:
        candidate = probe_set_member_identity(gdaemon, "gdaemon")
        expected = (
            expected_identity if expected_identity is not None else expected_schema_identity()
        )
    except (BinarySetCoherenceError, SchemaContractError) as exc:
        return f"candidate gdaemon cannot be verified: {exc}"
    if candidate != expected:
        return (
            f"candidate gdaemon identity {_render_identity(candidate)} does not match "
            f"the checkout pin {_render_identity(expected)}"
        )
    return None


def _render_identity(identity: dict[str, int | str]) -> str:
    return f"v{identity['latest_version']} ({str(identity['latest_checksum'])[:12]})"


def open_preflight_hub(runtime: CliRuntime) -> HubDatabase | None:
    """Open the hub for the start proof without applying migrations, or None."""
    try:
        return runtime.require_database(apply_migrations=False)
    except Exception:
        logger.debug("Restart preflight could not open the hub", exc_info=True)
        return None


def _hub_url(database: HubDatabase | None) -> str | None:
    """Resolve the URL the started daemon will use, or None when none is readable.

    The opened hub's ``conninfo`` is the string the daemon itself uses. Candidate mode
    never opens the hub, so it resolves the bootstrap ``database_url`` instead, which
    is the URL gdaemon's own ``resolve_database_url`` picks for the daemon to come.
    """
    if database is not None:
        conninfo = getattr(database, "conninfo", None)
        if isinstance(conninfo, str) and conninfo.strip():
            return conninfo
    try:
        return load_bootstrap().database_url or None
    except (BootstrapConfigError, OSError) as exc:
        logger.debug("Restart preflight could not read the bootstrap database_url: %s", exc)
        return None
