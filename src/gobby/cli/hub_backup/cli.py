"""`gobby hub-backup`: stop-consistent hub backup with verified restore.

This module owns orchestration only. Artifacts are produced by the drivers in
`_stores`, proven restorable by the scratch restores in `_verify`, and recorded
in the schema-validated manifest from `_manifest`. What lives here is the order
those run in and the guarantees around them: the daemon is down for the whole
backup, the Docker services come back even when archiving fails, and nothing
secret reaches the manifest or stdout.
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess  # nosec B404 # fixed docker inspect argv, never shell=True
import sys
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from urllib.parse import urlparse

import click

from gobby.cli._daemon_handoffs import protect_pending_handoffs
from gobby.cli._daemon_protected_runs import clear_protected_runs, fetch_protected_runs
from gobby.cli.daemon import _services_start, _services_stop
from gobby.cli.daemon_preflight import restart_start_refusal, serviceless_start_refusal
from gobby.cli.hub_backup._integrity import (
    create_staging_directory,
    publish_staged_backup,
    remove_staging_directory,
    require_absent_output_path,
    verify_artifacts,
)
from gobby.cli.hub_backup._manifest import (
    MANIFEST_NAME,
    ArtifactRecord,
    HubBackupManifest,
    StoreRecord,
    VerificationState,
    load_manifest,
    write_manifest,
)
from gobby.cli.hub_backup._stores import (
    FALKORDB_DUMP_RELPATH,
    GLOBALS_DUMP_RELPATH,
    HUB_VOLUMES,
    POSTGRES_DUMP_RELPATH,
    VOLUME_ARCHIVE_DIR,
    archive_rule_allow_audit_logs,
    collect_postgres_identity,
    collect_row_count_probes,
    collect_schema_object_counts,
    collect_source_roles,
    dump_falkordb,
    dump_postgres,
    reconcile_restored_principals,
    restore_postgres_globals,
    snapshot_qdrant,
    tar_volumes,
)
from gobby.cli.hub_backup._verify import (
    RoleExpectation,
    verify_falkordb_restore,
    verify_postgres_restore,
    verify_qdrant_restore,
    verify_volume_archives,
)
from gobby.cli.hub_backup.files_home import (
    FILES_ARCHIVE_METHOD,
    FILES_ARCHIVE_RELPATH,
    FilesHomeArchiveError,
    archive_files_home_store,
    check_output_outside_sources,
    maintenance_claim,
    restore_hub_files,
    verify_files_home_archive,
)
from gobby.cli.hub_backup.rehearsal import (
    RehearsalProfile,
    control_rehearsal_services,
    load_rehearsal_profile,
)
from gobby.cli.installers.container_restart import (
    FALKORDB_CONTAINER,
    POSTGRES_CONTAINER,
    QDRANT_CONTAINER,
)
from gobby.cli.installers.docker_guard import ensure_docker_allowed
from gobby.cli.postgres_backup import (
    POSTGRES_TEST_CONTAINER,
    _managed_postgres_container,
    _process_output,
    _require_managed_docker_postgres,
    _resolve_database_url,
    restore_postgres_backup,
)
from gobby.cli.runtime import CliRuntime, get_cli_runtime
from gobby.cli.utils_shutdown import stop_daemon
from gobby.config.bootstrap import BootstrapConfigError, load_bootstrap
from gobby.config.logging import resolved_logs_dir
from gobby.paths import get_gobby_home
from gobby.sessions.handoff_shutdown import HandoffShutdownBlocked
from gobby.utils.durable_file import durable_replace, exclusive_file_lock
from gobby.utils.version import get_version

REQUIRED_CONTAINERS: tuple[str, ...] = (
    POSTGRES_CONTAINER,
    QDRANT_CONTAINER,
    FALKORDB_CONTAINER,
)
SCRATCH_QDRANT_CONTAINER = "gobby-qdrant-test-1"
SCRATCH_FALKORDB_CONTAINER = "gobby-falkordb-test-1"
SCRATCH_HUB_VOLUMES: tuple[str, ...] = (
    "gobby_test_postgres_data",
    "gobby_test_qdrant_data",
    "gobby_test_falkordb_data",
)

MIN_FREE_BYTES = 5 * 1024**3
DOCKER_INSPECT_TIMEOUT_SECONDS = 30
TIMESTAMP_FORMAT = "%Y%m%dT%H%M%SZ"

POSTGRES_ARCHIVE_METHOD = "pg-restore-list+sha256"
QDRANT_ARCHIVE_METHOD = "snapshot-download+sha256"
FALKORDB_ARCHIVE_METHOD = "bgsave-rdb-copy+sha256"
VOLUMES_ARCHIVE_METHOD = "tar-archive+sha256"


@dataclass(frozen=True)
class HubBackupTarget:
    """Managed containers and volumes selected by the bootstrap PostgreSQL DSN."""

    containers: tuple[str, ...]
    falkordb_container: str
    volumes: tuple[str, ...]
    qdrant_port: int | None = None
    rehearsal: RehearsalProfile | None = None


class _VerificationFailure(click.ClickException):
    def __init__(self, check: str, error: Exception, manifest: HubBackupManifest) -> None:
        self.check = check
        self.manifest = manifest
        detail = error.format_message() if isinstance(error, click.ClickException) else str(error)
        super().__init__(f"{check} verification failed: {detail}")


@contextmanager
def _verification_check(check: str, manifest: HubBackupManifest) -> Iterator[None]:
    try:
        yield
    except Exception as exc:
        raise _VerificationFailure(check, exc, manifest) from exc


def _configured_files_home(gobby_home: Path) -> Path | None:
    bootstrap = gobby_home / "bootstrap.yaml"
    if not bootstrap.is_file():
        return None
    try:
        config = load_bootstrap(str(bootstrap))
    except BootstrapConfigError:
        return None
    if config.datastore_mode == "remote" or not config.files_home:
        return None
    return Path(config.files_home)


def _hub_backup_target(database_url: str) -> HubBackupTarget:
    rehearsal = load_rehearsal_profile(database_url)
    if rehearsal is not None:
        return HubBackupTarget(
            containers=rehearsal.containers,
            falkordb_container=rehearsal.services["falkordb"].container_id,
            volumes=rehearsal.volumes,
            qdrant_port=rehearsal.services["qdrant"].port,
            rehearsal=rehearsal,
        )
    postgres_container = _managed_postgres_container(database_url)
    if postgres_container == POSTGRES_CONTAINER:
        return HubBackupTarget(
            containers=REQUIRED_CONTAINERS,
            falkordb_container=FALKORDB_CONTAINER,
            volumes=HUB_VOLUMES,
        )
    if postgres_container == POSTGRES_TEST_CONTAINER:
        return HubBackupTarget(
            containers=(
                POSTGRES_TEST_CONTAINER,
                SCRATCH_QDRANT_CONTAINER,
                SCRATCH_FALKORDB_CONTAINER,
            ),
            falkordb_container=SCRATCH_FALKORDB_CONTAINER,
            volumes=SCRATCH_HUB_VOLUMES,
            qdrant_port=60990,
        )
    raise click.ClickException(f"Unsupported managed PostgreSQL container: {postgres_container}")


@click.group("hub-backup", invoke_without_command=True)
@click.option(
    "--output",
    "output",
    type=click.Path(file_okay=False, path_type=Path),
    default=None,
    help="Backup directory (default: ~/.gobby/backups/hub/<UTC timestamp>).",
)
@click.option(
    "--json",
    "json_output",
    is_flag=True,
    help="Print the manifest path and a store summary as JSON.",
)
@click.option(
    "--force",
    "force",
    is_flag=True,
    help=(
        "Interrupt an active restart-protected cron run and bypass unresolved session handoffs "
        "(the run resumes after the next start)"
    ),
)
@click.option(
    "--wait",
    "wait",
    is_flag=True,
    help="Wait for protected cron runs and unresolved session handoffs before backing up",
)
@click.pass_context
def hub_backup(
    ctx: click.Context,
    output: Path | None,
    json_output: bool,
    force: bool,
    wait: bool,
) -> None:
    """Back up every hub datastore and prove each artifact restores."""
    if force and wait:
        raise click.UsageError("--force and --wait are mutually exclusive")
    if ctx.invoked_subcommand is not None:
        return

    gobby_home = get_gobby_home()
    backup_root = _resolve_output_dir(output)
    require_absent_output_path(backup_root)
    database_url = _resolve_database_url(gobby_home)
    target = _hub_backup_target(database_url)
    _preflight(backup_root, containers=target.containers)
    _require_managed_docker_postgres(database_url=database_url)
    qdrant_url, qdrant_api_key = (
        (target.rehearsal.qdrant_url, None)
        if target.rehearsal is not None
        else _qdrant_settings(ctx)
    )
    _require_safe_qdrant_target(target, qdrant_url)
    files_home = _configured_files_home(gobby_home)
    rehearsal_logs = None
    if target.rehearsal is not None:
        target.rehearsal.require_private_path(files_home, "files_home")
        rehearsal_logs = _backup_logs_dir(ctx)
        target.rehearsal.require_private_path(rehearsal_logs, "logs_dir")

    restart_daemon = _daemon_is_running()
    if restart_daemon and target.rehearsal is None:
        # Prove the start half before stopping: a start refused after the stop leaves the
        # daemon down, with no backup taken.
        if refusal := serviceless_start_refusal() or restart_start_refusal(get_cli_runtime(ctx)):
            raise click.ClickException(
                f"Refusing to back up: {refusal} The running daemon was left alone."
            )
        _require_stop_admitted(get_cli_runtime(ctx), force=force, wait=wait)
    staging_root = create_staging_directory(backup_root)
    manifest_path = backup_root / MANIFEST_NAME
    keep_staging = False
    try:
        if target.rehearsal is None:
            stop_daemon(
                quiet=json_output,
                shutdown_source="cli_hub_backup",
                shutdown_intent="restart" if restart_daemon else "stop",
            )
        if files_home is not None:
            try:
                check_output_outside_sources(backup_root, files_home)
            except FilesHomeArchiveError as exc:
                raise click.ClickException(str(exc)) from exc
        with maintenance_claim(gobby_home):
            manifest = _run_backup(
                backup_root=staging_root,
                gobby_home=gobby_home,
                logs_dir=rehearsal_logs if rehearsal_logs is not None else _backup_logs_dir(ctx),
                database_url=database_url,
                qdrant_url=qdrant_url,
                qdrant_api_key=qdrant_api_key,
                target=target,
                files_home=files_home,
            )
            with _verification_check("artifacts", manifest):
                verify_artifacts(staging_root, manifest.artifacts)
            write_manifest(manifest, staging_root / MANIFEST_NAME)
            publish_staged_backup(staging_root, backup_root)
    except _VerificationFailure as exc:
        keep_staging = True
        retained = _retain_unverified_backup(staging_root, backup_root, exc)
        click.echo(f"Unverified backup retained at {retained}", err=True)
        raise
    except FilesHomeArchiveError as exc:
        raise click.ClickException(str(exc)) from exc
    finally:
        try:
            if not keep_staging:
                remove_staging_directory(staging_root)
        finally:
            if restart_daemon:
                _start_daemon()

    _emit_result(manifest, manifest_path, json_output=json_output)


def _retain_unverified_backup(
    staging_root: Path, backup_root: Path, failure: _VerificationFailure
) -> Path:
    try:
        write_manifest(failure.manifest, staging_root / "manifest.unverified.json")
    except (OSError, ValueError, click.ClickException) as exc:
        click.echo(f"Could not write the unverified backup manifest: {exc}", err=True)

    suffix = staging_root.name.removeprefix(f".{backup_root.name}.").removesuffix(".tmp")
    retained = staging_root.with_name(f"{backup_root.name}.unverified-{failure.check}-{suffix}")
    try:
        publish_staged_backup(staging_root, retained)
    except (OSError, click.ClickException) as exc:
        click.echo(f"Could not durably rename the unverified backup: {exc}", err=True)
        if staging_root.exists():
            return staging_root
    return retained


@hub_backup.command("restore")
@click.argument(
    "backup_root",
    type=click.Path(exists=True, file_okay=False, path_type=Path),
)
@click.option(
    "--database-url",
    required=True,
    metavar="DSN",
    help="Explicit PostgreSQL DSN for the restored target.",
)
@click.option(
    "--clean",
    is_flag=True,
    help="Drop database objects before restoring the PostgreSQL artifact.",
)
@click.option("--yes", is_flag=True, help="Skip the destructive restore confirmation.")
def restore_hub_backup(
    backup_root: Path,
    database_url: str,
    clean: bool,
    yes: bool,
) -> None:
    """Restore PostgreSQL from a verified hub backup into an explicit target."""
    if _daemon_is_running():
        raise click.ClickException("Stop the daemon first: gobby stop")
    try:
        manifest = load_manifest(backup_root / MANIFEST_NAME)
    except (OSError, ValueError) as exc:
        raise click.ClickException(f"Invalid hub backup manifest: {exc}") from exc
    consumed_artifacts: dict[str, ArtifactRecord] = {}
    for path in (FILES_ARCHIVE_RELPATH, GLOBALS_DUMP_RELPATH, POSTGRES_DUMP_RELPATH):
        matches = [artifact for artifact in manifest.artifacts if artifact.path == path]
        if len(matches) != 1:
            raise click.ClickException(
                f"Hub backup must list exactly one artifact for {path}; found {len(matches)}"
            )
        consumed_artifacts[path] = matches[0]
    verify_artifacts(backup_root, manifest.artifacts)
    postgres_store = manifest.stores.get("postgres")
    if (
        postgres_store is None
        or not postgres_store.archive_verified.verified
        or not postgres_store.restore_verified.verified
    ):
        raise click.ClickException("Hub backup has no verified PostgreSQL restore artifact")
    if not yes and not click.confirm("Restore hub PostgreSQL data into the explicit target?"):
        click.echo("Aborted.")
        return

    try:
        with maintenance_claim(get_gobby_home()):
            restore_hub_files(
                backup_root,
                expected_sha256=consumed_artifacts[FILES_ARCHIVE_RELPATH].sha256,
            )
            restore_postgres_globals(
                database_url,
                backup_root / GLOBALS_DUMP_RELPATH,
                expected_sha256=consumed_artifacts[GLOBALS_DUMP_RELPATH].sha256,
            )
            result = restore_postgres_backup(
                backup_root / Path(POSTGRES_DUMP_RELPATH).parent,
                clean=clean,
                allow_unverified=True,
                gobby_home=get_gobby_home(),
                database_url=database_url,
                expected_sha256=consumed_artifacts[POSTGRES_DUMP_RELPATH].sha256,
            )
            reconcile_restored_principals(database_url)
    except FilesHomeArchiveError as exc:
        raise click.ClickException(str(exc)) from exc
    click.echo("Hub PostgreSQL restore completed.")
    if target := result.get("database_url"):
        click.echo(f"  Target: {target}")
    if epoch_id := result.get("released_epoch_id"):
        click.echo(f"  Maintenance epoch released by restore: {epoch_id}")


# ---------------------------------------------------------------------------
# Preflight
# ---------------------------------------------------------------------------


def _preflight(backup_root: Path, *, containers: tuple[str, ...] = REQUIRED_CONTAINERS) -> None:
    """Refuse to start unless Docker, the hub containers, and disk space are there."""
    if shutil.which("docker") is None:
        raise click.ClickException(
            "Docker CLI is unavailable; hub-backup needs Docker to reach the hub datastores"
        )
    for container in containers:
        if not _container_running(container):
            raise click.ClickException(
                f"Required container {container} is not running; "
                "start the hub with `gobby start` before backing it up"
            )
    free = _free_bytes(backup_root)
    if free < MIN_FREE_BYTES:
        raise click.ClickException(
            f"Insufficient free space for {backup_root}: {free} bytes available, "
            f"{MIN_FREE_BYTES} required"
        )


def _require_safe_qdrant_target(target: HubBackupTarget, qdrant_url: str | None) -> None:
    """Keep protected scratch backups on the loopback-only scratch Qdrant port."""
    if target.qdrant_port is None:
        return
    parsed = urlparse(qdrant_url or "")
    host = (parsed.hostname or "").lower()
    try:
        port = parsed.port
    except ValueError:
        port = None
    if host not in {"localhost", "127.0.0.1", "::1"} or port != target.qdrant_port:
        raise click.ClickException(
            f"Protected scratch hub backup requires Qdrant on loopback port {target.qdrant_port}"
        )


def _container_running(container: str) -> bool:
    ensure_docker_allowed("hub backup container inspection", runner=subprocess.run)
    try:
        result = subprocess.run(  # nosec B603 B607 # fixed docker CLI argv
            ["docker", "inspect", "-f", "{{.State.Running}}", container],
            capture_output=True,
            timeout=DOCKER_INSPECT_TIMEOUT_SECONDS,
        )
    except (OSError, subprocess.SubprocessError):
        return False
    if result.returncode != 0:
        return False
    return _process_output(result.stdout) == "true"


def _free_bytes(backup_root: Path) -> int:
    """Free bytes on the filesystem that will hold the backup, before it exists."""
    probe = backup_root
    while not probe.exists() and probe != probe.parent:
        probe = probe.parent
    return shutil.disk_usage(probe).free


# ---------------------------------------------------------------------------
# Output directory
# ---------------------------------------------------------------------------


def _resolve_output_dir(output: Path | None) -> Path:
    if output is not None:
        return output.expanduser()
    stamp = datetime.now(UTC).strftime(TIMESTAMP_FORMAT)
    return get_gobby_home() / "backups" / "hub" / stamp


# ---------------------------------------------------------------------------
# Orchestration
# ---------------------------------------------------------------------------


def _run_backup(
    *,
    backup_root: Path,
    gobby_home: Path,
    logs_dir: Path,
    database_url: str,
    qdrant_url: str | None,
    qdrant_api_key: str | None,
    target: HubBackupTarget,
    files_home: Path | None = None,
) -> HubBackupManifest:
    """Collect source facts, archive every store, verify each one, and describe it."""
    identity, starting_head = collect_postgres_identity(database_url)
    probes = collect_row_count_probes(database_url)
    schema_objects = collect_schema_object_counts(database_url)
    roles = collect_source_roles(database_url)

    artifacts: list[ArtifactRecord] = []
    postgres_artifacts, postgres_details = dump_postgres(database_url, backup_root)
    postgres_details["schema_object_counts"] = schema_objects
    artifacts.extend(postgres_artifacts)
    qdrant_artifacts, qdrant_details = snapshot_qdrant(
        qdrant_url, qdrant_api_key, backup_root, database_url=database_url
    )
    artifacts.extend(qdrant_artifacts)
    falkordb_artifacts, falkordb_details = dump_falkordb(
        backup_root,
        container=target.falkordb_container,
    )
    artifacts.extend(falkordb_artifacts)
    volume_artifacts, volume_details = _archive_volumes(
        gobby_home,
        backup_root,
        volumes=target.volumes,
        rehearsal=target.rehearsal,
    )
    artifacts.extend(volume_artifacts)
    files_artifacts, files_details = archive_files_home_store(backup_root, files_home)
    artifacts.extend(files_artifacts)
    artifacts.extend(archive_rule_allow_audit_logs(logs_dir, backup_root))
    identity_artifact = _archive_machine_identity(gobby_home, backup_root)
    if identity_artifact is not None:
        artifacts.append(identity_artifact)

    manifest = HubBackupManifest(
        created_at=datetime.now(UTC).isoformat(),
        gobby_version=get_version(),
        source_identity=identity,
        backup_starting_head=starting_head,
        row_count_probes=probes,
        artifacts=artifacts,
        stores={
            "postgres": _store_record(POSTGRES_ARCHIVE_METHOD, postgres_details),
            "qdrant": _store_record(QDRANT_ARCHIVE_METHOD, qdrant_details),
            "falkordb": _store_record(FALKORDB_ARCHIVE_METHOD, falkordb_details),
            "volumes": _store_record(VOLUMES_ARCHIVE_METHOD, volume_details),
            "files": _store_record(FILES_ARCHIVE_METHOD, files_details),
        },
    )
    _verify_stores(
        manifest,
        backup_root=backup_root,
        qdrant_url=qdrant_url,
        qdrant_api_key=qdrant_api_key,
        schema_objects=schema_objects,
        roles=roles,
        postgres_diagnostics_dir=gobby_home if target.rehearsal is not None else None,
    )
    return manifest


def _archive_machine_identity(gobby_home: Path, backup_root: Path) -> ArtifactRecord | None:
    """Archive the pre-cutover identity inside the verified backup manifest."""
    source = gobby_home / "machine_id"
    if not source.is_file():
        return None
    with exclusive_file_lock(source):
        content = source.read_bytes()
    relative_path = "identity/machine_id"
    destination = backup_root / relative_path
    durable_replace(destination, content)
    return ArtifactRecord(
        name="machine_identity",
        path=relative_path,
        sha256=hashlib.sha256(content).hexdigest(),
        size_bytes=len(content),
    )


def _archive_volumes(
    gobby_home: Path,
    backup_root: Path,
    *,
    volumes: tuple[str, ...] = HUB_VOLUMES,
    rehearsal: RehearsalProfile | None = None,
) -> tuple[list[ArtifactRecord], dict[str, object]]:
    """Archive the hub volumes cold, and bring the services back either way."""
    if rehearsal is not None and volumes != rehearsal.volumes:
        raise click.ClickException("Rehearsal volume inventory changed")
    archive_error: BaseException | None = None
    try:
        if rehearsal is not None:
            control_rehearsal_services(rehearsal, "stop")
        elif not _services_stop(gobby_home):
            raise click.ClickException(
                "Could not stop the managed Docker services; refusing to archive live volumes"
            )
        return tar_volumes(backup_root, volumes)
    except BaseException as exc:
        archive_error = exc
        raise
    finally:
        try:
            if rehearsal is not None:
                control_rehearsal_services(rehearsal, "start")
            else:
                restart = _services_start(gobby_home)
                if restart.outcome != "success":
                    raise click.ClickException(
                        f"Docker services did not restart after archiving volumes: {restart.detail}"
                    )
        except Exception as exc:
            if archive_error is not None:
                if isinstance(archive_error, KeyboardInterrupt):
                    archive_detail = "Volume archive interrupted (KeyboardInterrupt)"
                    if str(archive_error):
                        archive_detail += f": {archive_error}"
                else:
                    archive_detail = f"Volume archive failed: {archive_error}"
                raise click.ClickException(
                    f"{archive_detail}; Service restart also failed: {exc}"
                ) from archive_error
            raise


# ---------------------------------------------------------------------------
# Verification
# ---------------------------------------------------------------------------


def _verify_stores(
    manifest: HubBackupManifest,
    *,
    backup_root: Path,
    qdrant_url: str | None,
    qdrant_api_key: str | None,
    schema_objects: dict[str, int],
    roles: list[dict[str, object]],
    postgres_diagnostics_dir: Path | None,
) -> None:
    """Prove each store restores and fold the proof into its manifest record."""
    with _verification_check("postgres", manifest):
        store = manifest.stores["postgres"]
        store.restore_verified, proof = verify_postgres_restore(
            backup_root / POSTGRES_DUMP_RELPATH,
            backup_root / GLOBALS_DUMP_RELPATH,
            expected_probes=manifest.row_count_probes,
            expected_roles=_role_expectations(roles),
            expected_schema_objects=schema_objects,
            diagnostics_dir=postgres_diagnostics_dir,
        )
        store.details.update(proof)
    with _verification_check("qdrant", manifest):
        store = manifest.stores["qdrant"]
        snapshots, expected_points, expected_digests = _qdrant_expectations(
            store.details, backup_root
        )
        store.restore_verified, proof = verify_qdrant_restore(
            qdrant_url, qdrant_api_key, snapshots, expected_points, expected_digests
        )
        store.details.update(proof)
    with _verification_check("falkordb", manifest):
        store = manifest.stores["falkordb"]
        store.restore_verified, proof = verify_falkordb_restore(
            backup_root / FALKORDB_DUMP_RELPATH,
            _expected_graph_inventory(store.details),
        )
        store.details.update(proof)
    with _verification_check("volumes", manifest):
        store = manifest.stores["volumes"]
        store.restore_verified, proof = verify_volume_archives(
            _volume_archives(backup_root, store.details),
            _expected_volume_inventories(store.details),
        )
        store.details.update(proof)
    with _verification_check("files", manifest):
        store = manifest.stores["files"]
        store.restore_verified, proof = verify_files_home_archive(
            backup_root / FILES_ARCHIVE_RELPATH
        )
        store.details.update(proof)


def _store_record(archive_method: str, details: dict[str, object]) -> StoreRecord:
    return StoreRecord(
        archive_verified=_archive_verified(archive_method),
        restore_verified=VerificationState(verified=False, method=None, timestamp=None),
        details=details,
    )


def _archive_verified(method: str) -> VerificationState:
    """Every driver hashes what it wrote, so the archive is proven on arrival."""
    return VerificationState(
        verified=True,
        method=method,
        timestamp=datetime.now(UTC).isoformat(),
    )


def _role_expectations(roles: list[dict[str, object]]) -> list[RoleExpectation]:
    return [
        RoleExpectation(
            rolname=str(role["rolname"]),
            rolsuper=bool(role["rolsuper"]),
            rolcanlogin=bool(role["rolcanlogin"]),
        )
        for role in roles
    ]


def _qdrant_expectations(
    details: dict[str, object],
    backup_root: Path,
) -> tuple[dict[str, Path], dict[str, int], dict[str, str]]:
    collections = details.get("collections")
    if not isinstance(collections, dict):
        raise click.ClickException("Qdrant snapshot driver reported no collections to verify")
    snapshots: dict[str, Path] = {}
    expected_points: dict[str, int] = {}
    expected_digests: dict[str, str] = {}
    for name, record in collections.items():
        if (
            not isinstance(record, dict)
            or "snapshot" not in record
            or "points" not in record
            or "content_sha256" not in record
        ):
            raise click.ClickException(f"Qdrant snapshot record for {name} is incomplete")
        snapshots[str(name)] = backup_root / str(record["snapshot"])
        expected_points[str(name)] = int(record["points"])
        expected_digests[str(name)] = str(record["content_sha256"])
    return snapshots, expected_points, expected_digests


def _expected_graph_inventory(details: dict[str, object]) -> dict[str, dict[str, int]]:
    inventory = details.get("graph_inventory")
    if not isinstance(inventory, dict):
        raise click.ClickException("FalkorDB dump driver reported no graph inventory to verify")
    result: dict[str, dict[str, int]] = {}
    for graph, record in inventory.items():
        if not isinstance(record, dict) or "nodes" not in record or "edges" not in record:
            raise click.ClickException(f"FalkorDB graph inventory for {graph} is incomplete")
        result[str(graph)] = {"nodes": int(record["nodes"]), "edges": int(record["edges"])}
    return result


def _expected_volume_inventories(
    details: dict[str, object],
) -> dict[str, dict[str, object]]:
    inventories = details.get("source_inventories")
    if not isinstance(inventories, dict):
        raise click.ClickException("Volume archive driver reported no source inventories")
    result: dict[str, dict[str, object]] = {}
    for volume, record in inventories.items():
        if not isinstance(record, dict):
            raise click.ClickException(f"Volume source inventory for {volume} is incomplete")
        result[str(volume)] = dict(record)
    return result


def _volume_archives(
    backup_root: Path,
    details: dict[str, object],
) -> dict[str, Path]:
    inventories = _expected_volume_inventories(details)
    return {volume: backup_root / VOLUME_ARCHIVE_DIR / f"{volume}.tar.gz" for volume in inventories}


# ---------------------------------------------------------------------------
# Daemon lifecycle
# ---------------------------------------------------------------------------


def _admission_report(message: str, *, error: bool = False) -> None:
    # Progress goes to stderr so a --json run keeps stdout parseable.
    click.echo(message, err=True)


def _require_stop_admitted(runtime: CliRuntime, *, force: bool, wait: bool) -> None:
    """Apply the stop-time admissions that cutover's stop runs, before anything is written."""
    # The bootstrap owns the daemon port. Reading it here, not through the stored config,
    # keeps the admission from adding a stored-config read ahead of the backup's own reads.
    port = load_bootstrap(runtime.config_file).daemon_port
    if not clear_protected_runs(
        port, force=force, wait=wait, step=_admission_report, fetch=fetch_protected_runs
    ):
        raise click.ClickException(
            "Refusing to back up: the stop is blocked by a restart-protected cron run or an "
            "unknown protected-run answer (see above). The running daemon was left alone."
        )
    try:
        with protect_pending_handoffs(runtime, force=force, wait=wait, report=_admission_report):
            pass
    except HandoffShutdownBlocked as exc:
        raise click.ClickException(
            f"Refusing to back up: {exc}. The running daemon was left alone."
        ) from exc


def _daemon_is_running() -> bool:
    """Check the daemon PID file the same way `gobby pack` does."""
    pid_file = get_gobby_home() / "gobby.pid"
    if not pid_file.exists():
        return False
    try:
        pid = int(pid_file.read_text().strip())
        os.kill(pid, 0)
    except (OSError, ValueError):
        return False
    return True


def _start_daemon() -> None:
    """Start the daemon via the service manager, or with `gobby start` when none is installed."""
    if load_rehearsal_profile() is not None:
        return
    from gobby.cli.installers.service import get_service_status, service_start

    if get_service_status().get("installed"):
        started = service_start()
        if started.get("success"):
            return
        failure = f"the service start failed: {started.get('error', 'no error given')}"
    else:
        try:
            returncode = subprocess.run(  # nosec B603 # sys.executable launches a fixed module
                [sys.executable, "-m", "gobby.cli", "start"],
                stdin=subprocess.DEVNULL,
                stdout=2,  # stderr, so a --json run keeps stdout parseable
                check=False,
            ).returncode
        except OSError as exc:
            failure = str(exc)
        else:
            if returncode == 0:
                return
            failure = f"`gobby start` exited with code {returncode}"
    click.echo(
        f"Warning: the Gobby daemon is down or not ready: {failure}. Run `gobby start`.", err=True
    )


# ---------------------------------------------------------------------------
# Configuration and reporting
# ---------------------------------------------------------------------------


def _qdrant_settings(ctx: click.Context) -> tuple[str | None, str | None]:
    qdrant = get_cli_runtime(ctx).read_only_operational_config().databases.qdrant
    return qdrant.url, qdrant.api_key


def _backup_logs_dir(ctx: click.Context) -> Path:
    return resolved_logs_dir(get_cli_runtime(ctx).read_only_operational_config().logging)


def _emit_result(
    manifest: HubBackupManifest,
    manifest_path: Path,
    *,
    json_output: bool,
) -> None:
    """Report the backup. The DSN and Qdrant key never appear here."""
    if json_output:
        payload = {
            "manifest": str(manifest_path),
            "backup_root": str(manifest_path.parent),
            "created_at": manifest.created_at,
            "artifacts": len(manifest.artifacts),
            "stores": {
                key: {
                    "archive_verified": store.archive_verified.verified,
                    "restore_verified": store.restore_verified.verified,
                }
                for key, store in manifest.stores.items()
            },
        }
        click.echo(json.dumps(payload, indent=2, sort_keys=True))
        return

    click.echo(f"Hub backup complete: {manifest_path.parent}")
    click.echo(f"Manifest:  {manifest_path}")
    click.echo(f"Artifacts: {len(manifest.artifacts)}")
    for key in sorted(manifest.stores):
        store = manifest.stores[key]
        click.echo(
            f"  {key}: archive={store.archive_verified.method} "
            f"restore={store.restore_verified.method}"
        )
