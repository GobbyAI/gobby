"""Component registry and runners for ``gobby install`` / ``gobby uninstall``.

A component is one independently (re)installable piece of a Gobby install. Bare
``gobby install`` runs the full install; ``gobby install <component>...`` runs only
the named components against an existing install.
"""

from __future__ import annotations

import logging
import os
import tomllib
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from functools import partial
from pathlib import Path
from typing import Any

import click
import psycopg
from psycopg_pool import PoolTimeout

from gobby.config.bootstrap import BootstrapConfigError
from gobby.config.bootstrap_io import bootstrap_path
from gobby.install.bin_freshness_promotion import BinaryStampsNotSettledError
from gobby.install.bin_generations import promotion_guard
from gobby.install.bin_release_identity import BinaryReleaseVersionError
from gobby.install.bin_set_coherence import BinarySetCoherenceError
from gobby.paths import get_gobby_home
from gobby.storage.hub.protocol import HubDatabase

from ._install_prompts import (
    _run_embedding_install,
    _run_git_hooks_install,
    _run_standard_cli_install,
    _run_standard_cli_uninstall,
    _run_voice_install,
)
from .install_setup import configure_ide_terminals, provision_impeccable
from .install_setup_gmcp import daemon_start_argv, write_daemon_start_command
from .install_setup_impeccable import remove_impeccable_runtime
from .install_setup_ocr import OcrInstallError, install_ocr_cli
from .install_setup_rtk import (
    RtkInstallStatus,
    disable_rule_if_present,
    reconcile_rtk,
    remove_managed_rtk,
)
from .install_setup_srt import restage_srt_runner
from .installers import (
    install_agy,
    install_claude,
    install_codex,
    install_droid,
    install_embedding,
    install_git_hooks,
    install_grok,
    uninstall_agy,
    uninstall_claude,
    uninstall_codex,
    uninstall_droid,
    uninstall_grok,
)
from .installers.git_hooks import uninstall_git_hooks
from .runtime import CliRuntime

logger = logging.getLogger(__name__)

COMPONENTS: tuple[str, ...] = (
    "claude",
    "codex",
    "grok",
    "droid",
    "agy",
    "git-hooks",
    "rtk",
    "impeccable",
    "voice",
    "embedding",
    "ide-settings",
    "gclient",
    "gmcp",
    "gterm",
    "srt",
    "ocr",
)
CLI_COMPONENTS: frozenset[str] = frozenset({"claude", "codex", "grok", "droid", "agy"})
# Components that leave something behind to remove. voice, embedding, and
# ide-settings only write configuration, and gclient, gmcp, gterm, and srt install
# Gobby's own runtime under ~/.gobby; none of them has an uninstall.
UNINSTALLABLE_COMPONENTS: tuple[str, ...] = (
    "claude",
    "codex",
    "grok",
    "droid",
    "agy",
    "git-hooks",
    "rtk",
    "impeccable",
)

COMPONENT_LABELS: dict[str, str] = {
    "claude": "Claude Code",
    "codex": "Codex",
    "grok": "Grok CLI",
    "droid": "Droid CLI",
    "agy": "Antigravity CLI",
    "git-hooks": "Git hooks",
    "rtk": "RTK",
    "impeccable": "Impeccable",
    "voice": "Voice",
    "embedding": "Embedding",
    "ide-settings": "IDE settings",
    "gclient": "gclient",
    "gmcp": "gmcp",
    "gterm": "gterm",
    "srt": "SRT runner",
    "ocr": "OCR CLI",
}

_CLI_INSTALLERS: dict[str, Callable[..., dict[str, Any]]] = {
    "agy": install_agy,
    "claude": install_claude,
    "grok": install_grok,
    "codex": install_codex,
    "droid": install_droid,
}
_CLI_UNINSTALLERS: dict[str, Callable[..., dict[str, Any]]] = {
    "agy": uninstall_agy,
    "claude": uninstall_claude,
    "grok": uninstall_grok,
    "codex": uninstall_codex,
    "droid": uninstall_droid,
}
# Uninstallers whose signature still carries the worktree ``mode`` parameter.
_MODE_UNINSTALLERS: frozenset[str] = frozenset({"droid"})


@dataclass(frozen=True)
class EmbeddingOverrides:
    """Explicit ``--embedding-*`` values for the embedding component."""

    url: str | None = None
    provider: str | None = None
    model: str | None = None
    dim: int | None = None

    @property
    def any_set(self) -> bool:
        return any(value is not None for value in (self.url, self.provider, self.model, self.dim))


def require_installed() -> None:
    """Component runs need an existing install (bootstrap plus managed gdaemon).

    A bootstrap this process cannot stat or open, or cannot see beside the
    managed gdaemon, is usually a sandbox boundary rather than a missing install.
    The open is closed unread.
    """
    bootstrap = bootstrap_path()
    gdaemon_exists = (get_gobby_home() / "bin" / "gdaemon").exists()
    not_installed = "Gobby is not installed; run `gobby install` first."
    unreadable = (
        f"This process cannot read {bootstrap}. Run from an unsandboxed host shell; "
        "if the file is truly gone, run `gobby install` to restore it."
    )
    try:
        bootstrap.stat()
        os.close(os.open(bootstrap, os.O_RDONLY))
    except PermissionError:
        raise click.UsageError(unreadable) from None
    except (FileNotFoundError, NotADirectoryError):
        raise click.UsageError(unreadable if gdaemon_exists else not_installed) from None
    if not gdaemon_exists:
        raise click.UsageError(not_installed)


def reconcile_rtk_step(
    db: HubDatabase,
    rtk_flag: bool | None,
    *,
    no_interactive: bool,
) -> RtkInstallStatus:
    """Reconcile RTK for the install and report its status on stdout."""
    try:
        rtk_status = reconcile_rtk(
            db,
            rtk_flag,
            no_interactive=no_interactive,
            confirm=click.confirm,
        )
    except (OSError, RuntimeError, ValueError) as exc:
        if rtk_flag is not None or not no_interactive:
            raise click.ClickException(f"RTK reconciliation failed: {exc}") from exc
        logger.warning("RTK state unavailable during noninteractive install: %s", exc)
        rtk_status = RtkInstallStatus(
            binary_path=None,
            version=None,
            rule_enabled=False,
            direct_artifact_conflicts=(),
            health="disabled",
            managed_binary=False,
        )
    click.echo(
        "RTK: "
        f"{rtk_status.health}; rule="
        f"{'enabled' if rtk_status.rule_enabled else 'disabled'}; "
        f"binary={rtk_status.binary_path or 'unavailable'}; "
        f"version={rtk_status.version or 'unknown'}"
    )
    for conflict in rtk_status.direct_artifact_conflicts:
        click.echo(f"Warning: {conflict}", err=True)
    return rtk_status


def _workspace_client_version(name: str) -> str:
    crate_dir = {"gclient": "gclient", "gmcp": "gmcp", "gterm": "gterminal"}[name]
    for root in Path(__file__).resolve().parents:
        manifest = root / "crates" / crate_dir / "Cargo.toml"
        if (root / "Cargo.toml").is_file() and manifest.is_file():
            with manifest.open("rb") as source:
                version = tomllib.load(source)["package"]["version"]
            if isinstance(version, str) and version:
                return version
            raise ValueError(f"Invalid {name} version in {manifest}")
    raise FileNotFoundError(f"No local {name} crate manifest found")


def promote_client_binary(name: str, bin_dir: Path) -> dict[str, Any]:
    """Install one client binary without claiming the daemon singleton.

    ``install_gclient_from_submodule`` and its gterm twin take the native-bin
    lock, replace the binary through a new inode, and ad-hoc sign it. A running
    process keeps its old inode.
    """
    from gobby.cli import install_setup

    bin_dir.mkdir(parents=True, exist_ok=True)
    installer = {
        "gclient": install_setup._install_gclient_from_submodule,
        "gmcp": install_setup._install_gmcp_from_submodule,
        "gterm": install_setup._install_gterm_from_submodule,
    }[name]
    write_stamp = {
        "gclient": install_setup._write_gclient_version_stamp,
        "gmcp": install_setup._write_gmcp_version_stamp,
        "gterm": install_setup._write_gterm_version_stamp,
    }[name]

    def settle() -> None:
        # The stamp is written under the store lock, in the same hold as the swap.
        write_stamp(bin_dir, _workspace_client_version(name))

    try:
        outcome = installer(bin_dir, after_swap=settle)
    except (BinarySetCoherenceError, BinaryReleaseVersionError) as exc:
        raise click.ClickException(str(exc)) from exc
    except BinaryStampsNotSettledError as exc:
        # The binary was replaced but its stamps were not; the message tells the operator to
        # rerun, which settles them through the current-binary path.
        message = str(exc)
        click.echo(f"Failed: {message}", err=True)
        return {"success": False, "outcome": None, "error": message}
    if outcome == "current":
        # No swap happened, so the stamp takes the store lock itself.
        with promotion_guard(bin_dir, []):
            write_stamp(bin_dir, _workspace_client_version(name))
    if name == "gmcp" and outcome == "promoted":
        write_daemon_start_command(get_gobby_home(), daemon_start_argv())
    return {"success": bool(outcome), "outcome": outcome}


def run_install_components(
    components: Iterable[str],
    *,
    project_path: Path,
    no_interactive: bool,
    embedding: EmbeddingOverrides | None,
    runtime: CliRuntime,
    bin_dir: Path | None = None,
) -> dict[str, dict[str, Any]]:
    """Install the named components, in order, against an existing install."""
    results: dict[str, dict[str, Any]] = {}
    overrides = embedding or EmbeddingOverrides()
    for name in components:
        if name in CLI_COMPONENTS:
            hooks_config = runtime.require_config().hooks
            installer = _CLI_INSTALLERS[name]
            if name == "agy":
                installer = partial(
                    installer,
                    hold_answer_margin_seconds=hooks_config.hold_answer_margin_seconds,
                )
            _run_standard_cli_install(
                name,
                installer,
                project_path,
                results,
                hook_timeout_seconds=hooks_config.provider_timeout,
            )
        elif name == "git-hooks":
            if not (project_path / ".git").exists():
                raise click.UsageError(f"{project_path} is not a git repository")
            _run_git_hooks_install(install_git_hooks, project_path, results)
        elif name == "rtk":
            status = reconcile_rtk_step(
                runtime.require_database(), True, no_interactive=no_interactive
            )
            results["rtk"] = {
                "success": True,
                "health": status.health,
                "rule_enabled": status.rule_enabled,
                "binary_path": str(status.binary_path) if status.binary_path else None,
            }
        elif name == "impeccable":
            impeccable = provision_impeccable(project_path)
            results["impeccable"] = {
                "success": True,
                "path": str(impeccable.path),
                "version": impeccable.version,
            }
        elif name == "voice":
            _run_voice_install(
                results,
                voice_flag=True,
                no_interactive=no_interactive,
                db=runtime.require_database(),
            )
        elif name == "embedding":
            _run_embedding_install(
                install_embedding,
                results,
                no_interactive=no_interactive,
                api_base_override=overrides.url,
                model_override=overrides.model,
                dim_override=overrides.dim,
                provider_override=overrides.provider,
            )
        elif name == "ide-settings":
            configure_ide_terminals()
            results["ide-settings"] = {"success": True}
        elif name in {"gclient", "gmcp", "gterm"}:
            target = bin_dir if bin_dir is not None else get_gobby_home() / "bin"
            results[name] = promote_client_binary(name, target)
        elif name == "srt":
            srt = restage_srt_runner()
            results["srt"] = {
                "success": True,
                "path": str(srt.path),
                "version": srt.version,
                "installed": srt.installed,
            }
        elif name == "ocr":
            try:
                ocr = install_ocr_cli()
            except OcrInstallError as exc:
                raise click.ClickException(f"Failed to install OCR CLI: {exc}") from exc
            results["ocr"] = {
                "success": True,
                "path": str(ocr.path),
                "version": ocr.version,
                "installed": ocr.installed,
            }
        else:
            raise click.UsageError(f"Unknown component: {name}")
    return results


def _echo_cleanup(removed: Iterable[Path], warnings: Iterable[str]) -> None:
    for path in removed:
        click.echo(f"Removed managed artifact: {path}")
    for warning in warnings:
        click.echo(f"Warning: {warning}", err=True)


def run_uninstall_components(
    components: Iterable[str],
    *,
    project_path: Path,
    runtime: CliRuntime,
) -> dict[str, dict[str, Any]]:
    """Uninstall the named components, in order. Never touches Docker or data."""
    results: dict[str, dict[str, Any]] = {}
    for name in components:
        if name in CLI_COMPONENTS:
            kwargs: dict[str, Any] = {"mode": "global"} if name in _MODE_UNINSTALLERS else {}
            _run_standard_cli_uninstall(
                name, _CLI_UNINSTALLERS[name], Path.home(), results, **kwargs
            )
        elif name == "git-hooks":
            result = uninstall_git_hooks(project_path)
            results["git-hooks"] = result
            if result["success"]:
                for hook in result.get("removed", ()):
                    click.echo(f"Removed git hook section: {hook}")
            else:
                click.echo(f"Failed: {result['error']}", err=True)
        elif name == "rtk":
            # Binary cleanup must not depend on the hub being reachable: an
            # uninstall after `gobby stop --docker` has no database to talk to.
            try:
                rule_disabled = disable_rule_if_present(runtime.require_database())
            except (
                BootstrapConfigError,
                RuntimeError,
                psycopg.OperationalError,
                PoolTimeout,
            ) as exc:
                click.echo(f"Warning: RTK rule left unchanged (hub unavailable): {exc}", err=True)
                rule_disabled = False
            cleanup = remove_managed_rtk()
            _echo_cleanup(cleanup.removed, cleanup.conflicts)
            results["rtk"] = {
                "success": True,
                "rule_disabled": rule_disabled,
                "removed": [str(path) for path in cleanup.removed],
                "conflicts": list(cleanup.conflicts),
            }
        elif name == "impeccable":
            removal = remove_impeccable_runtime()
            _echo_cleanup(removal.removed, removal.skipped)
            results["impeccable"] = {
                "success": True,
                "removed": [str(path) for path in removal.removed],
                "skipped": list(removal.skipped),
            }
        else:
            raise click.UsageError(f"Component cannot be uninstalled: {name}")
    return results
