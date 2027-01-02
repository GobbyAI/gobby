"""Tests for the `gobby hub-backup` orchestration command.

No real Docker, daemon, or datastore is touched. Every collaborator the command
orchestrates is replaced by a recording fake, so these tests pin the
orchestration contract — step order, cleanup guarantees, and manifest
contents — rather than any store-driver or verifier behaviour.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
from collections.abc import Iterator, Sequence
from contextlib import contextmanager
from io import BytesIO
from pathlib import Path
from types import SimpleNamespace
from typing import IO, Any, NamedTuple, cast
from unittest.mock import Mock

import click
import httpx
import psycopg
import pytest
from click.testing import CliRunner, Result
from qdrant_client import QdrantClient

from gobby.cli import cli as root_cli
from gobby.cli import daemon_preflight, service_preflight
from gobby.cli._daemon_protected_runs import clear_protected_runs as real_clear_protected_runs
from gobby.cli._daemon_services import ServiceStartResult
from gobby.cli.hub_backup import _stores as hub_stores
from gobby.cli.hub_backup import _verify as hub_verify
from gobby.cli.hub_backup import cli as hub_cli
from gobby.cli.hub_backup._content import archive_inventory
from gobby.cli.hub_backup._manifest import (
    MANIFEST_FORMAT,
    MANIFEST_NAME,
    MANIFEST_VERSION,
    ArtifactRecord,
    SourceIdentity,
    VerificationState,
    load_manifest,
)
from gobby.cli.hub_backup._stores import (
    FALKORDB_DUMP_RELPATH,
    GLOBALS_DUMP_RELPATH,
    HUB_VOLUMES,
    POSTGRES_DUMP_RELPATH,
    VOLUME_ARCHIVE_DIR,
)
from gobby.cli.hub_backup._verify import RoleExpectation
from gobby.cli.hub_backup.files_home import FILES_ARCHIVE_RELPATH
from gobby.cli.hub_backup.rehearsal import RehearsalProfile
from gobby.cli.installers.container_restart import FALKORDB_CONTAINER
from gobby.cli.runtime import CliRuntime
from gobby.config.app import DaemonConfig
from gobby.config.logging import RULE_ALLOW_AUDIT_LOG_FILENAME
from gobby.sessions.handoff_shutdown import HandoffShutdownBlocked
from gobby.storage import schema_divergence
from gobby.storage.config_repository import UnknownKeyPolicy, UnknownStoredConfigKeyError
from gobby.sync import integrity as bundled_integrity
from gobby.sync.integrity import IntegrityResult

pytestmark = pytest.mark.unit

_REAL_WHICH = shutil.which
DATABASE_PASSWORD = "n0t-a-real-password"
DATABASE_URL = f"postgresql://gobby:{DATABASE_PASSWORD}@localhost:60891/gobby"
QDRANT_URL = "http://localhost:6333"
QDRANT_API_KEY = "not-a-real-qdrant-api-key"
SYSTEM_IDENTIFIER = "7412345678901234567"
DATABASE_OID = 16401
STARTING_HEAD = 187

ROW_PROBES = {"tasks": 1204, "sessions": 88}
SCHEMA_OBJECTS = {"table": 22, "index": 37}
# postgres-dump, postgres-globals, one qdrant snapshot, falkordb-rdb, and files.
# The harness home has no machine identity and the runtime fixture points the
# logging dir at an empty tmp path, so identity and rule_allow_audit archives
# (d41adc20c, #19418) contribute nothing here.
NON_VOLUME_ARTIFACTS = 5
QDRANT_COLLECTION = "gobby_memories"
QDRANT_SNAPSHOT_RELPATH = f"qdrant/{QDRANT_COLLECTION}.snapshot"
QDRANT_POINTS = 4211
QDRANT_DIGEST = "c" * 64
FALKORDB_GRAPHS = ["gobby_kg"]
FALKORDB_INVENTORY = {"gobby_kg": {"nodes": 44, "edges": 31}}
VOLUME_INVENTORY = {"members": 9, "sha256": "d" * 64}
PROTECTED_RUN: dict[str, Any] = {
    "run_id": "run-1",
    "job_name": "fixture-cron-run",
    "elapsed_seconds": 60.0,
    "remaining_seconds": 600.0,
}

SOURCE_ROLES: list[dict[str, object]] = [
    {"rolname": "gobby", "rolsuper": False, "rolcanlogin": True},
    {"rolname": "gobby_ro", "rolsuper": False, "rolcanlogin": False},
]

CONTRACT_ORDER = [
    "resolve_database_url",
    "which:docker",
    "inspect:gobby-postgres",
    "inspect:services-qdrant-1",
    "inspect:services-falkordb-1",
    "disk_usage",
    "require_managed_docker_postgres",
    "daemon_is_running",
    "stop_daemon",
    "collect_postgres_identity",
    "collect_row_count_probes",
    "collect_schema_object_counts",
    "collect_source_roles",
    "dump_postgres",
    "snapshot_qdrant",
    "dump_falkordb",
    "services_stop",
    "tar_volumes",
    "services_start",
    "archive_files_home",
    "verify_postgres_restore",
    "verify_qdrant_restore",
    "verify_falkordb_restore",
    "verify_volume_archives",
    "verify_files_home_archive",
    "start_daemon",
]


class _DiskUsage(NamedTuple):
    total: int
    used: int
    free: int


class _StepFailure(click.ClickException):
    """Injected failure proving the command's cleanup paths still run."""


def _artifact(name: str, relpath: str, backup_root: Path) -> ArtifactRecord:
    content = f"artifact:{name}\n".encode()
    path = backup_root / relpath
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(content)
    return ArtifactRecord(
        name=name,
        path=relpath,
        sha256=hashlib.sha256(content).hexdigest(),
        size_bytes=len(content),
    )


def _verified(method: str) -> VerificationState:
    return VerificationState(
        verified=True,
        method=method,
        timestamp="2026-07-31T12:00:00+00:00",
    )


class _Harness:
    """Recording stand-in for every collaborator `hub-backup` orchestrates."""

    def __init__(self, tmp_path: Path) -> None:
        self.tmp_path = tmp_path
        self.gobby_home = tmp_path / "gobby-home"
        self.database_url = DATABASE_URL
        self.calls: list[str] = []
        self.running: list[str] = list(hub_cli.REQUIRED_CONTAINERS)
        self.docker_path: str | None = "/usr/local/bin/docker"
        self.free_bytes: int = 500 * 1024**3
        self.daemon_running: bool = True
        self.fail_at: str | None = None
        self.services_stop_result: bool = True
        self.services_start_outcome: str = "success"
        self.clear_result: bool = True
        self.handoff_block: str | None = None
        # Stop admissions are recorded apart from `calls`, which pins the store steps only.
        self.admission_events: list[str] = []
        self.clear_seen: dict[str, object] | None = None
        self.handoff_seen: dict[str, object] | None = None

        self.gobby_home_seen: Path | None = None
        self.managed_url_seen: str | None = None
        self.dump_url_seen: str | None = None
        self.backup_root_seen: Path | None = None
        self.qdrant_snapshot_settings: tuple[str | None, str | None] | None = None
        self.qdrant_verify_settings: tuple[str | None, str | None] | None = None
        self.shutdown_source_seen: str | None = None
        self.shutdown_intent_seen: str | None = None
        self.stop_quiet_seen: bool | None = None
        self.postgres_paths_seen: tuple[Path, Path] | None = None
        self.probes_seen: dict[str, int] | None = None
        self.schema_objects_seen: dict[str, int] | None = None
        self.roles_seen: list[RoleExpectation] | None = None
        self.snapshots_seen: dict[str, Path] | None = None
        self.point_counts_seen: dict[str, int] | None = None
        self.point_digests_seen: dict[str, str] | None = None
        self.rdb_path_seen: Path | None = None
        self.falkordb_container_seen: str | None = None
        self.graph_inventory_seen: dict[str, dict[str, int]] | None = None
        self.archives_seen: dict[str, Path] | None = None
        self.volume_inventories_seen: dict[str, dict[str, object]] | None = None
        self._real_subprocess_run = subprocess.run

    # -- recording --------------------------------------------------------

    def _step(self, name: str) -> None:
        self.calls.append(name)
        if self.fail_at == name:
            raise _StepFailure(f"injected failure at {name}")

    # -- preflight --------------------------------------------------------

    def which(
        self, name: str, mode: int = os.F_OK | os.X_OK, path: str | None = None
    ) -> str | None:
        # Only the docker preflight is faked; spawn resolves other tools for real.
        if name != "docker":
            return _REAL_WHICH(name, mode, path)
        self._step(f"which:{name}")
        return self.docker_path

    def disk_usage(self, path: Any) -> _DiskUsage:
        self._step("disk_usage")
        return _DiskUsage(total=self.free_bytes * 2, used=self.free_bytes, free=self.free_bytes)

    def subprocess_run(self, args: list[str], **kwargs: Any) -> subprocess.CompletedProcess[bytes]:
        if args[:2] != ["docker", "inspect"]:
            return self._real_subprocess_run(args, **kwargs)
        assert kwargs.get("timeout"), f"missing subprocess timeout: {args}"
        container = args[-1]
        self._step(f"inspect:{container}")
        running = container in self.running
        return subprocess.CompletedProcess(
            args,
            0 if running else 1,
            b"true\n" if running else b"",
            b"" if running else b"No such object",
        )

    # -- database resolution ----------------------------------------------

    def resolve_database_url(self, gobby_home: Path) -> str:
        self._step("resolve_database_url")
        self.gobby_home_seen = gobby_home
        return self.database_url

    def require_managed_docker_postgres(self, *, database_url: str) -> None:
        self._step("require_managed_docker_postgres")
        self.managed_url_seen = database_url

    # -- daemon lifecycle --------------------------------------------------

    def daemon_is_running(self) -> bool:
        self._step("daemon_is_running")
        return self.daemon_running

    def stop_daemon(
        self,
        quiet: bool = False,
        *,
        shutdown_intent: str = "stop",
        shutdown_source: str = "cli_stop",
    ) -> bool:
        self._step("stop_daemon")
        self.shutdown_source_seen = shutdown_source
        self.shutdown_intent_seen = shutdown_intent
        self.stop_quiet_seen = quiet
        return True

    def start_daemon(self) -> None:
        self._step("start_daemon")

    def start_refusal(self, _runtime: object) -> None:
        return None

    # -- source facts ------------------------------------------------------

    def collect_postgres_identity(self, database_url: str) -> tuple[SourceIdentity, int]:
        self._step("collect_postgres_identity")
        identity = SourceIdentity(
            pg_system_identifier=SYSTEM_IDENTIFIER,
            database_name="gobby",
            database_oid=DATABASE_OID,
        )
        return identity, STARTING_HEAD

    def collect_row_count_probes(self, database_url: str) -> dict[str, int]:
        self._step("collect_row_count_probes")
        return dict(ROW_PROBES)

    def collect_schema_object_counts(self, database_url: str) -> dict[str, int]:
        self._step("collect_schema_object_counts")
        return dict(SCHEMA_OBJECTS)

    def collect_source_roles(self, database_url: str) -> list[dict[str, object]]:
        self._step("collect_source_roles")
        return [dict(role) for role in SOURCE_ROLES]

    # -- store drivers -----------------------------------------------------

    def dump_postgres(
        self, database_url: str, backup_root: Path
    ) -> tuple[list[ArtifactRecord], dict[str, object]]:
        self._step("dump_postgres")
        self.dump_url_seen = database_url
        self.backup_root_seen = backup_root
        artifacts = [
            _artifact("postgres-dump", POSTGRES_DUMP_RELPATH, backup_root),
            _artifact("postgres-globals", GLOBALS_DUMP_RELPATH, backup_root),
        ]
        return artifacts, {"postgres_version": "16.4", "archive_list_checked": True}

    def snapshot_qdrant(
        self, url: str | None, api_key: str | None, backup_root: Path, *, database_url: str
    ) -> tuple[list[ArtifactRecord], dict[str, object]]:
        assert database_url == self.database_url
        self._step("snapshot_qdrant")
        self.qdrant_snapshot_settings = (url, api_key)
        artifacts = [_artifact(f"qdrant-{QDRANT_COLLECTION}", QDRANT_SNAPSHOT_RELPATH, backup_root)]
        details: dict[str, object] = {
            "collections": {
                QDRANT_COLLECTION: {
                    "points": QDRANT_POINTS,
                    "snapshot": QDRANT_SNAPSHOT_RELPATH,
                    "content_sha256": QDRANT_DIGEST,
                }
            }
        }
        return artifacts, details

    def dump_falkordb(
        self,
        backup_root: Path,
        *,
        container: str = FALKORDB_CONTAINER,
    ) -> tuple[list[ArtifactRecord], dict[str, object]]:
        self._step("dump_falkordb")
        self.falkordb_container_seen = container
        artifacts = [_artifact("falkordb-rdb", FALKORDB_DUMP_RELPATH, backup_root)]
        return artifacts, {
            "graphs": list(FALKORDB_GRAPHS),
            "graph_inventory": FALKORDB_INVENTORY,
            "dbsize": 12,
        }

    def services_stop(self, gobby_home: Path) -> bool:
        self._step("services_stop")
        return self.services_stop_result

    def services_start(self, gobby_home: Path) -> ServiceStartResult:
        self._step("services_start")
        detail = "" if self.services_start_outcome == "success" else "compose up failed"
        if self.services_start_outcome == "success":
            return ServiceStartResult("success", detail)
        if self.services_start_outcome == "skipped":
            return ServiceStartResult("skipped", detail)
        return ServiceStartResult("failed", detail)

    def tar_volumes(
        self, backup_root: Path, volumes: Any = HUB_VOLUMES
    ) -> tuple[list[ArtifactRecord], dict[str, object]]:
        self._step("tar_volumes")
        names = list(volumes)
        artifacts = [
            _artifact(
                f"volume-{name}",
                f"{VOLUME_ARCHIVE_DIR}/{name}.tar.gz",
                backup_root,
            )
            for name in names
        ]
        return artifacts, {
            "volumes": names,
            "source_inventories": {name: dict(VOLUME_INVENTORY) for name in names},
        }

    def archive_files_home_store(
        self, backup_root: Path, files_home: Path | None = None
    ) -> tuple[list[ArtifactRecord], dict[str, object]]:
        del files_home
        self._step("archive_files_home")
        return [_artifact("files-home", FILES_ARCHIVE_RELPATH, backup_root)], {"members": 3}

    # -- verifiers ---------------------------------------------------------

    def verify_postgres_restore(
        self,
        dump_path: Path,
        globals_path: Path,
        *,
        expected_probes: dict[str, int],
        expected_roles: list[RoleExpectation],
        expected_schema_objects: dict[str, int],
        diagnostics_dir: Path | None = None,
    ) -> tuple[VerificationState, dict[str, object]]:
        self._step("verify_postgres_restore")
        self.postgres_paths_seen = (dump_path, globals_path)
        self.probes_seen = dict(expected_probes)
        self.roles_seen = list(expected_roles)
        self.schema_objects_seen = dict(expected_schema_objects)
        return _verified("pg-scratch-restore"), {"tables_checked": len(expected_probes)}

    def verify_qdrant_restore(
        self,
        url: str | None,
        api_key: str | None,
        snapshots: dict[str, Path],
        expected_counts: dict[str, int],
        expected_digests: dict[str, str],
    ) -> tuple[VerificationState, dict[str, object]]:
        self._step("verify_qdrant_restore")
        self.qdrant_verify_settings = (url, api_key)
        self.snapshots_seen = dict(snapshots)
        self.point_counts_seen = dict(expected_counts)
        self.point_digests_seen = dict(expected_digests)
        return _verified("qdrant-snapshot-recover"), {"collections_checked": len(snapshots)}

    def verify_falkordb_restore(
        self, rdb_path: Path, expected_inventory: dict[str, dict[str, int]]
    ) -> tuple[VerificationState, dict[str, object]]:
        self._step("verify_falkordb_restore")
        self.rdb_path_seen = rdb_path
        self.graph_inventory_seen = dict(expected_inventory)
        return _verified("falkordb-scratch-load"), {"graphs_verified": len(expected_inventory)}

    def verify_volume_archives(
        self,
        archives: dict[str, Path],
        expected_inventories: dict[str, dict[str, object]],
    ) -> tuple[VerificationState, dict[str, object]]:
        self._step("verify_volume_archives")
        self.archives_seen = dict(archives)
        self.volume_inventories_seen = dict(expected_inventories)
        counts = dict.fromkeys(archives, 9)
        return _verified("tar-extract"), {"archives": counts}

    def verify_files_home_archive(
        self, archive: Path
    ) -> tuple[VerificationState, dict[str, object]]:
        self._step("verify_files_home_archive")
        del archive
        return _verified("files-home-scratch"), {"members": 3}

    # -- stop admissions --------------------------------------------------

    def clear_protected_runs(self, http_port: int, **kwargs: object) -> bool:
        self.admission_events.append("clear_protected_runs")
        self.clear_seen = {
            "port": http_port,
            "force": kwargs.get("force"),
            "wait": kwargs.get("wait"),
        }
        return self.clear_result

    def fetch_protected_runs(self, http_port: int) -> list[dict[str, Any]]:
        del http_port
        return []

    @contextmanager
    def protect_pending_handoffs(self, _runtime: object, **kwargs: object) -> Iterator[None]:
        self.admission_events.append("protect_pending_handoffs")
        self.handoff_seen = dict(kwargs)
        if self.handoff_block is not None:
            raise HandoffShutdownBlocked(self.handoff_block)
        yield

    # -- wiring ------------------------------------------------------------

    def install(self, monkeypatch: pytest.MonkeyPatch) -> None:
        self._real_subprocess_run = subprocess.run
        monkeypatch.setattr(shutil, "which", self.which)
        monkeypatch.setattr(shutil, "disk_usage", self.disk_usage)
        monkeypatch.setattr(subprocess, "run", self.subprocess_run)
        monkeypatch.setattr(hub_cli, "get_gobby_home", lambda: self.gobby_home)
        replacements: dict[str, object] = {
            "_resolve_database_url": self.resolve_database_url,
            "_require_managed_docker_postgres": self.require_managed_docker_postgres,
            "_daemon_is_running": self.daemon_is_running,
            "stop_daemon": self.stop_daemon,
            "_start_daemon": self.start_daemon,
            "restart_start_refusal": self.start_refusal,
            "collect_postgres_identity": self.collect_postgres_identity,
            "collect_row_count_probes": self.collect_row_count_probes,
            "collect_schema_object_counts": self.collect_schema_object_counts,
            "collect_source_roles": self.collect_source_roles,
            "dump_postgres": self.dump_postgres,
            "snapshot_qdrant": self.snapshot_qdrant,
            "dump_falkordb": self.dump_falkordb,
            "_services_stop": self.services_stop,
            "_services_start": self.services_start,
            "tar_volumes": self.tar_volumes,
            "archive_files_home_store": self.archive_files_home_store,
            "verify_postgres_restore": self.verify_postgres_restore,
            "verify_qdrant_restore": self.verify_qdrant_restore,
            "verify_falkordb_restore": self.verify_falkordb_restore,
            "verify_volume_archives": self.verify_volume_archives,
            "verify_files_home_archive": self.verify_files_home_archive,
        }
        for name, replacement in replacements.items():
            monkeypatch.setattr(hub_cli, name, replacement)
        # Passing admissions by default: the stop path refuses only when a test says so.
        admissions: dict[str, object] = {
            "clear_protected_runs": self.clear_protected_runs,
            "fetch_protected_runs": self.fetch_protected_runs,
            "protect_pending_handoffs": self.protect_pending_handoffs,
        }
        for name, replacement in admissions.items():
            monkeypatch.setattr(hub_cli, name, replacement, raising=False)


@pytest.fixture
def harness(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> _Harness:
    instance = _Harness(tmp_path)
    instance.gobby_home.mkdir(parents=True)
    monkeypatch.setenv("GOBBY_HOME", str(instance.gobby_home))
    instance.install(monkeypatch)
    return instance


@pytest.fixture
def runtime(tmp_path: Path) -> CliRuntime:
    config = DaemonConfig()
    config.databases.qdrant.url = QDRANT_URL
    config.databases.qdrant.api_key = QDRANT_API_KEY
    # Isolate from the real ~/.gobby/logs so machine-local rule_allow_audit
    # rotations cannot leak artifacts into backup manifests.
    config.logging.dir = str(tmp_path / "isolated-logs")
    return CliRuntime(config_file=None, config=config)


def _invoke(runtime: CliRuntime, *args: str) -> Result:
    return CliRunner().invoke(hub_cli.hub_backup, list(args), obj=runtime)


def _run_ok(runtime: CliRuntime, backup_root: Path, *extra: str) -> Result:
    result = _invoke(runtime, "--output", str(backup_root), *extra)
    assert result.exit_code == 0, result.output
    return result


def test_backup_reads_config_before_retired_key_migration(
    harness: _Harness,
    runtime: CliRuntime,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    require_config = CliRuntime.require_config
    reads: list[tuple[bool, UnknownKeyPolicy]] = []

    def pending_migration_config(
        self: CliRuntime, *, apply_migrations: bool = True, unknown_keys: UnknownKeyPolicy = "raise"
    ) -> DaemonConfig:
        reads.append((apply_migrations, unknown_keys))
        assert apply_migrations is False, "backup must preserve the source schema"
        if unknown_keys == "raise":
            raise UnknownStoredConfigKeyError("gobby-tasks.validation.criteria_system_prompt")
        return require_config(self, apply_migrations=apply_migrations, unknown_keys=unknown_keys)

    monkeypatch.setattr(CliRuntime, "require_config", pending_migration_config)
    _run_ok(runtime, tmp_path / "backup-before-migration")
    assert reads == [(False, "skip"), (False, "skip")]


class TestRegistration:
    def test_hub_backup_is_registered_on_the_root_cli(self) -> None:
        assert "hub-backup" in root_cli.commands
        assert root_cli.commands["hub-backup"] is hub_cli.hub_backup

    def test_retired_maintenance_surface_is_gone(self, runtime: CliRuntime) -> None:
        assert root_cli.get_command(click.Context(root_cli), "hub-maintenance") is None
        result = _invoke(runtime, "--epoch", "e1")
        assert result.exit_code == 2
        assert "No such option '--epoch'" in result.output


class TestRestore:
    def test_restore_uses_explicit_target_and_verified_hub_artifact_with_worktree_skip(
        self,
        harness: _Harness,
        runtime: CliRuntime,
        monkeypatch: pytest.MonkeyPatch,
        tmp_path: Path,
    ) -> None:
        from gobby.code_index.eligibility import code_index_id_for_root

        backup_root = tmp_path / "backup"
        worktree = tmp_path / "registered-worktree"
        main_id = "10000000-0000-4000-8000-000000000001"
        main = f"code_symbols_{main_id}"
        overlay = f"code_symbols_{code_index_id_for_root(worktree)}"
        unknown = "code_symbols_20000000-0000-4000-8000-000000000002"
        retained = {main, unknown, "memories"}
        source_points = {
            name: [{"id": 1, "payload": {"collection": name}, "vector": [1.0]}]
            for name in sorted(retained | {overlay})
        }

        def execute_registry_query(sql: str) -> SimpleNamespace:
            if "FROM public.worktrees" in sql:
                return SimpleNamespace(fetchall=lambda: [(str(worktree),)])
            assert "FROM public.projects" in sql
            return SimpleNamespace(fetchall=lambda: [(main_id,)])

        @contextmanager
        def connect(database_url: str, *, connect_timeout: int) -> Iterator[SimpleNamespace]:
            assert database_url == harness.database_url
            assert connect_timeout > 0
            yield SimpleNamespace(execute=execute_registry_query)

        qdrant = Mock(spec=QdrantClient)
        qdrant.get_collections.return_value = SimpleNamespace(
            collections=[SimpleNamespace(name=name) for name in source_points]
        )
        qdrant.count.return_value = SimpleNamespace(count=1)
        qdrant.scroll.side_effect = lambda name, **_kwargs: (source_points[name], None)
        qdrant.create_snapshot.return_value = SimpleNamespace(name="server.snapshot")

        @contextmanager
        def snapshot_response(
            _method: str, url: str, **_kwargs: object
        ) -> Iterator[SimpleNamespace]:
            name = url.rsplit("/", 3)[1]
            payload = json.dumps(source_points[name]).encode()
            yield SimpleNamespace(raise_for_status=lambda: None, iter_bytes=lambda: iter([payload]))

        def tar_cold_volumes(
            backup_root: Path, volumes: Sequence[str]
        ) -> tuple[list[ArtifactRecord], dict[str, object]]:
            artifacts: list[ArtifactRecord] = []
            inventories: dict[str, object] = {}
            (backup_root / VOLUME_ARCHIVE_DIR).mkdir()
            for volume in volumes:
                relpath = f"{VOLUME_ARCHIVE_DIR}/{volume}.tar.gz"
                path = backup_root / relpath
                data = json.dumps(source_points) if "qdrant" in volume else volume
                content = BytesIO(data.encode())
                member = tarfile.TarInfo("store.json")
                member.size = content.getbuffer().nbytes
                with tarfile.open(path, "w:gz") as archive:
                    archive.addfile(member, content)
                artifacts.append(
                    hub_stores._artifact_record(f"volume-{volume}", backup_root, relpath)
                )
                inventories[volume] = archive_inventory(path, label=volume).to_dict()
            return artifacts, {"volumes": list(volumes), "source_inventories": inventories}

        monkeypatch.setattr(psycopg, "connect", connect)
        monkeypatch.setattr(hub_stores, "QdrantClient", lambda **_kwargs: qdrant)
        monkeypatch.setattr(httpx, "stream", snapshot_response)
        monkeypatch.setattr(hub_cli, "snapshot_qdrant", hub_stores.snapshot_qdrant)
        monkeypatch.setattr(hub_cli, "tar_volumes", tar_cold_volumes)
        _run_ok(runtime, backup_root)

        assert {
            call.kwargs["collection_name"] for call in qdrant.create_snapshot.call_args_list
        } == retained
        assert harness.snapshots_seen is not None
        assert harness.snapshots_seen.keys() == retained
        manifest = load_manifest(backup_root / MANIFEST_NAME)
        details = manifest.stores["qdrant"].details
        assert details["skipped_collections"] == {overlay: "registered worktree code index"}
        assert details["unresolved_code_collections"] == [unknown]
        assert not (backup_root / "qdrant" / f"{overlay}.snapshot").exists()

        recovered_points: dict[str, list[dict[str, object]]] = {}
        uploaded: set[str] = set()

        def recover_snapshot(*, collection_name: str, snapshot: IO[bytes], wait: bool) -> None:
            assert wait
            recovered_points[collection_name] = json.load(snapshot)
            uploaded.add(Path(snapshot.name).stem)

        scratch_qdrant = Mock(spec=QdrantClient)
        scratch_qdrant.http = SimpleNamespace(
            snapshots_api=SimpleNamespace(recover_from_uploaded_snapshot=recover_snapshot)
        )
        scratch_qdrant.count.side_effect = lambda name, **_kw: SimpleNamespace(
            count=len(recovered_points[name])
        )
        scratch_qdrant.scroll.side_effect = lambda name, **_kw: (recovered_points[name], None)
        scratch_qdrant.list_snapshots.return_value = []
        scratch_qdrant.delete_collection.side_effect = recovered_points.pop
        monkeypatch.setattr(hub_verify, "QdrantClient", lambda **_kwargs: scratch_qdrant)

        snapshots, counts, digests = hub_cli._qdrant_expectations(details, backup_root)
        qdrant_state, proof = hub_verify.verify_qdrant_restore(
            QDRANT_URL, QDRANT_API_KEY, snapshots, counts, digests
        )
        assert uploaded == retained
        assert qdrant_state.verified
        assert proof["points_verified"] == dict.fromkeys(retained, 1)
        assert proof["content_digests_verified"] == digests
        assert recovered_points == {}

        volume_details = manifest.stores["volumes"].details
        volume_state, volume_proof = hub_verify.verify_volume_archives(
            hub_cli._volume_archives(backup_root, volume_details),
            hub_cli._expected_volume_inventories(volume_details),
        )
        assert volume_state.verified
        assert volume_proof["archives"] == dict.fromkeys(HUB_VOLUMES, 1)
        assert volume_proof["source_inventories_verified"] == volume_details["source_inventories"]

        calls: list[tuple[Path, dict[str, object]]] = []
        restore_steps: list[str] = []

        def restore_globals(
            _database_url: str, globals_path: Path, *, expected_sha256: str
        ) -> None:
            assert expected_sha256 == hashlib.sha256(globals_path.read_bytes()).hexdigest()
            restore_steps.append("globals")

        def reconcile_principals(_database_url: str) -> int:
            restore_steps.append("reconcile")
            return 1

        def restore_postgres(source: Path, **kwargs: object) -> dict[str, object]:
            restore_steps.append("data")
            calls.append((source, kwargs))
            return {
                "database_url": "postgresql://gobby:****@target:5432/gobby",
                "released_epoch_id": "11111111-1111-1111-1111-111111111111",
            }

        monkeypatch.setattr(hub_cli, "restore_postgres_globals", restore_globals, raising=False)
        monkeypatch.setattr(
            hub_cli,
            "reconcile_restored_principals",
            reconcile_principals,
            raising=False,
        )
        monkeypatch.setattr(hub_cli, "restore_postgres_backup", restore_postgres)
        monkeypatch.setattr(hub_cli, "restore_hub_files", lambda *_a, **_k: None)
        monkeypatch.setattr(hub_cli, "_daemon_is_running", lambda: False)
        monkeypatch.setattr(
            hub_cli,
            "_resolve_database_url",
            lambda _home: pytest.fail("restore must not resolve the origin database"),
        )

        result = _invoke(
            runtime,
            "restore",
            str(backup_root),
            "--database-url",
            "postgresql://gobby:secret@target:5432/gobby",
            "--yes",
        )

        assert result.exit_code == 0, result.output
        assert restore_steps == ["globals", "data", "reconcile"]
        assert calls == [
            (
                backup_root / "postgres",
                {
                    "clean": False,
                    "allow_unverified": True,
                    "gobby_home": harness.gobby_home,
                    "database_url": "postgresql://gobby:secret@target:5432/gobby",
                    "expected_sha256": hashlib.sha256(
                        (backup_root / "postgres" / "gobby.dump").read_bytes()
                    ).hexdigest(),
                },
            )
        ]
        assert "Maintenance epoch released by restore" in result.output

    def test_6_2_17_snapshot_holds_maintenance_claim(
        self,
        harness: _Harness,
        runtime: CliRuntime,
        tmp_path: Path,
        monkeypatch: pytest.MonkeyPatch,
    ) -> None:
        from gobby.cli.hub_backup import files_home as files_home_mod
        from gobby.cli.hub_backup.files_home import FilesHomeArchiveHooks
        from gobby.runner_pid_file import claim_pid_file

        seen: list[bool] = []

        def _on_claimed(claim: object) -> None:
            del claim
            blocked = claim_pid_file(harness.gobby_home / "gobby.pid", role="daemon")
            seen.append(blocked is None)
            if blocked is not None:
                blocked.release()

        monkeypatch.setattr(
            files_home_mod,
            "_active_hooks",
            FilesHomeArchiveHooks(on_claimed=_on_claimed),
        )
        _run_ok(runtime, tmp_path / "backup")
        assert seen == [True]

    def test_6_2_28_injected_files_store_failure_preserves_dest(
        self,
        harness: _Harness,
        runtime: CliRuntime,
        tmp_path: Path,
        monkeypatch: pytest.MonkeyPatch,
    ) -> None:
        from gobby.cli.hub_backup.files_home import FilesHomeArchiveError

        dest = tmp_path / "backup"
        dest.mkdir()
        (dest / "prior.txt").write_text("keep", encoding="utf-8")

        def _fail(
            backup_root: Path, files_home: Path | None = None
        ) -> tuple[list[ArtifactRecord], dict[str, object]]:
            del backup_root, files_home
            harness.calls.append("archive_files_home")
            raise FilesHomeArchiveError("temp_write", "injected temp write failure")

        monkeypatch.setattr(hub_cli, "archive_files_home_store", _fail)
        result = _invoke(runtime, "--output", str(dest))
        assert result.exit_code != 0
        assert (dest / "prior.txt").read_text(encoding="utf-8") == "keep"


class TestOrchestration:
    def test_full_success_follows_the_contract_order(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        _run_ok(runtime, tmp_path / "backup")

        assert harness.calls == CONTRACT_ORDER

    def test_resolved_dsn_flows_into_the_managed_check_and_the_dump(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        _run_ok(runtime, tmp_path / "backup")

        assert harness.gobby_home_seen == harness.gobby_home
        assert harness.managed_url_seen == DATABASE_URL
        assert harness.dump_url_seen == DATABASE_URL
        assert harness.shutdown_source_seen == "cli_hub_backup"

    def test_qdrant_settings_come_from_the_cli_runtime_config(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        _run_ok(runtime, tmp_path / "backup")

        assert harness.qdrant_snapshot_settings == (QDRANT_URL, QDRANT_API_KEY)
        assert harness.qdrant_verify_settings == (QDRANT_URL, QDRANT_API_KEY)

    def test_protected_scratch_backup_routes_all_docker_state_to_scratch(
        self,
        harness: _Harness,
        runtime: CliRuntime,
        tmp_path: Path,
    ) -> None:
        harness.database_url = "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test"
        harness.running = [
            "gobby-postgres-test-1",
            "gobby-qdrant-test-1",
            "gobby-falkordb-test-1",
        ]
        runtime.config.databases.qdrant.url = "http://127.0.0.1:60990"

        _run_ok(runtime, tmp_path / "scratch-backup")

        assert harness.falkordb_container_seen == "gobby-falkordb-test-1"
        assert harness.volume_inventories_seen == dict.fromkeys(
            hub_cli.SCRATCH_HUB_VOLUMES,
            VOLUME_INVENTORY,
        )
        assert not set(harness.volume_inventories_seen) & set(HUB_VOLUMES)

    def test_protected_scratch_backup_refuses_non_scratch_qdrant(
        self,
        harness: _Harness,
        runtime: CliRuntime,
        tmp_path: Path,
    ) -> None:
        harness.database_url = "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test"
        harness.running = [
            "gobby-postgres-test-1",
            "gobby-qdrant-test-1",
            "gobby-falkordb-test-1",
        ]

        result = _invoke(runtime, "--output", str(tmp_path / "scratch-backup"))

        assert result.exit_code != 0
        assert "loopback port 60990" in result.output
        assert "stop_daemon" not in harness.calls

    def test_verifiers_receive_driver_derived_expectations(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        backup_root = tmp_path / "backup"
        _run_ok(runtime, backup_root)

        assert harness.backup_root_seen is not None
        assert harness.postgres_paths_seen is not None
        assert tuple(
            path.relative_to(harness.backup_root_seen) for path in harness.postgres_paths_seen
        ) == (
            Path(POSTGRES_DUMP_RELPATH),
            Path(GLOBALS_DUMP_RELPATH),
        )
        assert harness.probes_seen == ROW_PROBES
        assert harness.schema_objects_seen == SCHEMA_OBJECTS
        assert harness.roles_seen == [
            RoleExpectation(rolname="gobby", rolsuper=False, rolcanlogin=True),
            RoleExpectation(rolname="gobby_ro", rolsuper=False, rolcanlogin=False),
        ]
        assert harness.snapshots_seen is not None
        assert {
            name: path.relative_to(harness.backup_root_seen)
            for name, path in harness.snapshots_seen.items()
        } == {QDRANT_COLLECTION: Path(QDRANT_SNAPSHOT_RELPATH)}
        assert harness.point_counts_seen == {QDRANT_COLLECTION: QDRANT_POINTS}
        assert harness.point_digests_seen == {QDRANT_COLLECTION: QDRANT_DIGEST}
        assert harness.rdb_path_seen is not None
        assert harness.rdb_path_seen.relative_to(harness.backup_root_seen) == Path(
            FALKORDB_DUMP_RELPATH
        )
        assert harness.graph_inventory_seen == FALKORDB_INVENTORY
        assert harness.archives_seen is not None
        assert {
            volume: path.relative_to(harness.backup_root_seen)
            for volume, path in harness.archives_seen.items()
        } == {volume: Path(VOLUME_ARCHIVE_DIR) / f"{volume}.tar.gz" for volume in HUB_VOLUMES}
        assert harness.volume_inventories_seen == dict.fromkeys(HUB_VOLUMES, VOLUME_INVENTORY)


class TestManifest:
    def test_machine_identity_is_manifest_artifact_with_checksum(self, tmp_path: Path) -> None:
        gobby_home = tmp_path / ".gobby"
        backup_root = tmp_path / "backup"
        gobby_home.mkdir()
        backup_root.mkdir()
        identity = b"8fa1247f-e924-4bd7-a54e-b9dd5704304a"
        (gobby_home / "machine_id").write_bytes(identity)

        artifact = hub_cli._archive_machine_identity(gobby_home, backup_root)

        assert artifact is not None
        assert artifact.name == "machine_identity"
        assert artifact.path == "identity/machine_id"
        assert artifact.sha256 == hashlib.sha256(identity).hexdigest()
        assert (backup_root / artifact.path).read_bytes() == identity

    def test_manifest_is_written_schema_valid_and_owner_only(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        backup_root = tmp_path / "backup"
        _run_ok(runtime, backup_root)

        manifest_path = backup_root / MANIFEST_NAME
        assert manifest_path.is_file()
        assert manifest_path.stat().st_mode & 0o777 == 0o600

        manifest = load_manifest(manifest_path)
        assert manifest.manifest_format == MANIFEST_FORMAT
        assert manifest.manifest_version == MANIFEST_VERSION
        assert manifest.backup_starting_head == STARTING_HEAD
        assert manifest.row_count_probes == ROW_PROBES
        assert manifest.source_identity.pg_system_identifier == SYSTEM_IDENTIFIER
        assert set(manifest.stores) == {"postgres", "qdrant", "falkordb", "volumes", "files"}
        assert len(manifest.artifacts) == NON_VOLUME_ARTIFACTS + len(HUB_VOLUMES)

    def test_manifest_includes_allow_audit_logs_with_checksums(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        logs_dir = harness.gobby_home / "logs"
        logs_dir.mkdir(parents=True)
        runtime.config.logging.dir = str(logs_dir)
        source_lines = {
            RULE_ALLOW_AUDIT_LOG_FILENAME: b'{"result":"allow"}\n',
            f"{RULE_ALLOW_AUDIT_LOG_FILENAME}.1": b'{"result":"allow","rotated":true}\n',
        }
        for filename, content in source_lines.items():
            (logs_dir / filename).write_bytes(content)

        backup_root = tmp_path / "backup"
        _run_ok(runtime, backup_root)

        manifest = load_manifest(backup_root / MANIFEST_NAME)
        records = {
            artifact.path: artifact
            for artifact in manifest.artifacts
            if artifact.path.startswith("logs/")
        }
        assert set(records) == {f"logs/{filename}" for filename in source_lines}
        for filename, content in source_lines.items():
            record = records[f"logs/{filename}"]
            assert record.sha256 == hashlib.sha256(content).hexdigest()
            assert (backup_root / record.path).read_bytes() == content

    def test_every_store_records_archive_and_restore_verification(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        backup_root = tmp_path / "backup"
        _run_ok(runtime, backup_root)

        manifest = load_manifest(backup_root / MANIFEST_NAME)
        methods = {key: store.archive_verified.method for key, store in manifest.stores.items()}
        assert methods == {
            "postgres": "pg-restore-list+sha256",
            "qdrant": "snapshot-download+sha256",
            "falkordb": "bgsave-rdb-copy+sha256",
            "volumes": "tar-archive+sha256",
            "files": "files-home-prewalk+sha256",
        }
        for store in manifest.stores.values():
            assert store.archive_verified.verified is True
            assert store.archive_verified.timestamp
            assert store.restore_verified.verified is True

    def test_manifest_carries_driver_reported_details(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        backup_root = tmp_path / "backup"
        _run_ok(runtime, backup_root)

        manifest = load_manifest(backup_root / MANIFEST_NAME)
        assert manifest.stores["postgres"].details["postgres_version"] == "16.4"
        assert manifest.stores["falkordb"].details["graphs"] == FALKORDB_GRAPHS
        assert manifest.stores["volumes"].details["volumes"] == list(HUB_VOLUMES)

    def test_manifest_never_contains_the_dsn_or_password(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        backup_root = tmp_path / "backup"
        _run_ok(runtime, backup_root)

        payload = (backup_root / MANIFEST_NAME).read_text(encoding="utf-8")
        assert DATABASE_PASSWORD not in payload
        assert "postgresql://" not in payload
        assert QDRANT_API_KEY not in payload
        assert "api_key" not in payload
        assert "password" not in payload


class TestOutputDirectory:
    def test_explicit_output_directory_is_created_owner_only(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        backup_root = tmp_path / "nested" / "backup"
        _run_ok(runtime, backup_root)

        assert backup_root.is_dir()
        assert backup_root.stat().st_mode & 0o777 == 0o700

    def test_refuses_pre_existing_output_without_touching_old_manifest(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        backup_root = tmp_path / "backup"
        backup_root.mkdir()
        old_manifest = backup_root / MANIFEST_NAME
        old_manifest.write_text("old-complete-backup\n")

        result = _invoke(runtime, "--output", str(backup_root))

        assert result.exit_code != 0
        assert str(backup_root) in result.output
        assert old_manifest.read_text() == "old-complete-backup\n"
        assert "stop_daemon" not in harness.calls

    def test_refuses_symlinked_output_root_and_names_it(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        target = tmp_path / "target"
        target.mkdir()
        backup_root = tmp_path / "backup-link"
        backup_root.symlink_to(target, target_is_directory=True)

        result = _invoke(runtime, "--output", str(backup_root))

        assert result.exit_code != 0
        assert "symlink" in result.output.lower()
        assert str(backup_root) in result.output
        assert list(target.iterdir()) == []
        assert "stop_daemon" not in harness.calls

    def test_default_output_directory_is_timestamped_under_gobby_home(
        self, harness: _Harness, runtime: CliRuntime
    ) -> None:
        result = _invoke(runtime)
        assert result.exit_code == 0, result.output

        hub_dir = harness.gobby_home / "backups" / "hub"
        created = sorted(hub_dir.iterdir())
        assert len(created) == 1
        assert re.fullmatch(r"\d{8}T\d{6}Z", created[0].name)
        assert created[0].stat().st_mode & 0o777 == 0o700
        assert hub_dir.stat().st_mode & 0o777 == 0o700
        assert (created[0] / MANIFEST_NAME).is_file()


class TestCleanup:
    def test_late_verifier_failure_preserves_stores_and_allows_a_clean_retry(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        harness.fail_at = "verify_falkordb_restore"
        backup_root = tmp_path / "backup"

        result = _invoke(runtime, "--output", str(backup_root))

        assert result.exit_code == 1
        assert "injected failure at verify_falkordb_restore" in result.output
        assert harness.calls[-1] == "start_daemon"
        assert not backup_root.exists()
        retained = list(tmp_path.glob("backup.unverified-falkordb-*/"))
        assert len(retained) == 1
        unverified = retained[0]
        assert str(unverified) in result.output
        assert not _staging_dirs(tmp_path, backup_root)
        assert not (unverified / MANIFEST_NAME).exists()
        assert (unverified / POSTGRES_DUMP_RELPATH).read_bytes() == b"artifact:postgres-dump\n"
        assert (unverified / QDRANT_SNAPSHOT_RELPATH).is_file()
        assert (unverified / FALKORDB_DUMP_RELPATH).is_file()
        assert (unverified / FILES_ARCHIVE_RELPATH).is_file()
        report = load_manifest(unverified / "manifest.unverified.json")
        assert report.stores["postgres"].restore_verified.verified
        assert report.stores["qdrant"].restore_verified.verified
        assert not report.stores["falkordb"].restore_verified.verified

        harness.fail_at = None
        _run_ok(runtime, backup_root)
        manifest = load_manifest(backup_root / MANIFEST_NAME)
        assert manifest.stores["falkordb"].restore_verified.verified
        assert (unverified / POSTGRES_DUMP_RELPATH).is_file()

    def test_daemon_is_stopped_before_any_dump_and_restarted_after_a_failure(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        harness.fail_at = "dump_postgres"

        backup_root = tmp_path / "backup"
        result = _invoke(runtime, "--output", str(backup_root))

        assert result.exit_code != 0
        assert harness.calls.index("stop_daemon") < harness.calls.index("dump_postgres")
        assert harness.calls[-1] == "start_daemon"
        assert "snapshot_qdrant" not in harness.calls
        assert not backup_root.exists()
        assert not list(tmp_path.glob(f"*/{MANIFEST_NAME}"))

    def test_corrupted_artifact_is_refused_before_manifest_publication(
        self,
        harness: _Harness,
        runtime: CliRuntime,
        monkeypatch: pytest.MonkeyPatch,
        tmp_path: Path,
    ) -> None:
        original = hub_cli._run_backup

        def corrupt_after_recording(**kwargs: Any) -> object:
            manifest = original(**kwargs)
            artifact = manifest.artifacts[0]
            (kwargs["backup_root"] / artifact.path).write_bytes(b"write-time-corruption")
            return manifest

        monkeypatch.setattr(hub_cli, "_run_backup", corrupt_after_recording)
        backup_root = tmp_path / "backup"

        result = _invoke(runtime, "--output", str(backup_root))

        assert result.exit_code != 0
        assert "artifact" in result.output.lower()
        assert "sha256" in result.output.lower()
        assert not (backup_root / MANIFEST_NAME).exists()

    def test_services_are_restarted_when_tar_volumes_fails(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        harness.fail_at = "tar_volumes"

        result = _invoke(runtime, "--output", str(tmp_path / "backup"))

        assert result.exit_code != 0
        assert harness.calls.index("services_stop") < harness.calls.index("tar_volumes")
        assert harness.calls.index("tar_volumes") < harness.calls.index("services_start")
        assert "verify_postgres_restore" not in harness.calls
        assert harness.calls[-1] == "start_daemon"

    def test_failed_service_restart_after_a_clean_archive_is_fatal(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        harness.services_start_outcome = "failed"

        result = _invoke(runtime, "--output", str(tmp_path / "backup"))

        assert result.exit_code != 0
        assert "verify_postgres_restore" not in harness.calls
        assert harness.calls[-1] == "start_daemon"

    def test_refuses_to_archive_volumes_while_services_are_still_up(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        harness.services_stop_result = False

        result = _invoke(runtime, "--output", str(tmp_path / "backup"))

        assert result.exit_code != 0
        assert "tar_volumes" not in harness.calls

    def test_daemon_is_not_restarted_when_it_was_not_running(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        harness.daemon_running = False

        _run_ok(runtime, tmp_path / "backup")

        assert "start_daemon" not in harness.calls


class TestPreflight:
    def test_missing_container_aborts_before_stopping_the_daemon(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        harness.running = ["gobby-postgres", "services-qdrant-1"]
        backup_root = tmp_path / "backup"

        result = _invoke(runtime, "--output", str(backup_root))

        assert result.exit_code != 0
        assert "services-falkordb-1" in result.output
        assert "stop_daemon" not in harness.calls
        assert harness.calls[0] == "resolve_database_url"
        assert not backup_root.exists()

    def test_the_postgres_test_container_is_not_required(self, harness: _Harness) -> None:
        assert "gobby-postgres-test-1" not in hub_cli.REQUIRED_CONTAINERS

    def test_protected_scratch_dsn_selects_only_scratch_containers_and_volumes(self) -> None:
        target = hub_cli._hub_backup_target(
            "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test"
        )

        assert target.containers == (
            "gobby-postgres-test-1",
            "gobby-qdrant-test-1",
            "gobby-falkordb-test-1",
        )
        assert target.falkordb_container == "gobby-falkordb-test-1"
        assert target.volumes == hub_cli.SCRATCH_HUB_VOLUMES
        assert not set(target.containers) & set(hub_cli.REQUIRED_CONTAINERS)
        assert not set(target.volumes) & set(HUB_VOLUMES)

    def test_missing_docker_cli_aborts(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        harness.docker_path = None

        result = _invoke(runtime, "--output", str(tmp_path / "backup"))

        assert result.exit_code != 0
        assert "Docker" in result.output
        assert harness.calls == ["resolve_database_url", "which:docker"]

    def test_insufficient_free_space_aborts(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        harness.free_bytes = hub_cli.MIN_FREE_BYTES - 1

        result = _invoke(runtime, "--output", str(tmp_path / "backup"))

        assert result.exit_code != 0
        assert "space" in result.output.lower()
        assert "stop_daemon" not in harness.calls


class TestJsonOutput:
    def test_json_output_stops_daemon_quietly(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        _run_ok(runtime, tmp_path / "backup", "--json")

        assert harness.stop_quiet_seen is True

    def test_json_output_reports_the_manifest_path_and_summary(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        backup_root = tmp_path / "backup"
        result = _run_ok(runtime, backup_root, "--json")

        payload = json.loads(result.output)
        assert payload["manifest"] == str(backup_root / MANIFEST_NAME)
        assert payload["backup_root"] == str(backup_root)
        assert "epoch_id" not in payload
        assert payload["artifacts"] == NON_VOLUME_ARTIFACTS + len(HUB_VOLUMES)
        assert sorted(payload["stores"]) == ["falkordb", "files", "postgres", "qdrant", "volumes"]

    def test_json_output_never_leaks_the_dsn(
        self, harness: _Harness, runtime: CliRuntime, tmp_path: Path
    ) -> None:
        result = _run_ok(runtime, tmp_path / "backup", "--json")

        assert DATABASE_PASSWORD not in result.output
        assert "postgresql://" not in result.output


_DIRTY_BUNDLED_PATH = "src/gobby/install/shared/skills/gobby/references/code-index/overview.md"


def _run_real_start_preflight(monkeypatch: pytest.MonkeyPatch, integrity: IntegrityResult) -> None:
    """Run the real start-half preflight, stubbing only the host-bound gates."""
    monkeypatch.setattr(service_preflight, "managed_services_refusal", lambda: None)
    monkeypatch.setattr(hub_cli, "restart_start_refusal", daemon_preflight.restart_start_refusal)
    config = DaemonConfig()
    config.agent_sandbox.enabled = False
    config.web_chat_sandbox.enabled = False
    monkeypatch.setattr(CliRuntime, "read_only_operational_config", lambda _runtime: config)
    monkeypatch.setattr(daemon_preflight, "worktree_daemon_refusal", lambda: None)
    monkeypatch.setattr(
        daemon_preflight,
        "load_bootstrap",
        lambda: SimpleNamespace(datastore_mode="local", database_url=DATABASE_URL),
    )
    monkeypatch.setattr(daemon_preflight, "open_preflight_hub", lambda _runtime: None)
    monkeypatch.setattr(daemon_preflight, "plan_schema", lambda *_a, **_k: "")
    # DATABASE_URL is the live hub's coordinates; the guard refuses any real dial to them.
    monkeypatch.setattr(daemon_preflight, "preflight_schema", lambda *_a, **_k: "")
    monkeypatch.setattr(schema_divergence, "binary_set_apply_refusal", lambda *_a, **_k: None)
    monkeypatch.setattr(schema_divergence, "schema_apply_refusal", lambda _database: None)
    monkeypatch.setattr(
        bundled_integrity, "verify_bundled_integrity", lambda _install_dir: integrity
    )


def test_backup_refuses_dirty_bundled_content_before_stopping_the_daemon(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv("GOBBY_ALLOW_DIRTY_BUNDLED_CONTENT", raising=False)
    _run_real_start_preflight(
        monkeypatch, IntegrityResult(checked=True, source="git", dirty_files=[_DIRTY_BUNDLED_PATH])
    )

    result = _invoke(runtime, "--output", str(tmp_path / "backup"))

    assert result.exit_code == 1, result.output
    assert _DIRTY_BUNDLED_PATH in result.output
    assert "GOBBY_ALLOW_DIRTY_BUNDLED_CONTENT=1" in result.output
    assert "The running daemon was left alone." in result.output
    assert "stop_daemon" not in harness.calls
    assert "start_daemon" not in harness.calls


def test_backup_proceeds_over_dirty_bundled_content_under_the_override(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("GOBBY_ALLOW_DIRTY_BUNDLED_CONTENT", "1")
    _run_real_start_preflight(
        monkeypatch, IntegrityResult(checked=True, source="git", dirty_files=[_DIRTY_BUNDLED_PATH])
    )

    _run_ok(runtime, tmp_path / "backup")

    assert "stop_daemon" in harness.calls
    assert "start_daemon" in harness.calls


def test_backup_proceeds_over_clean_bundled_content(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv("GOBBY_ALLOW_DIRTY_BUNDLED_CONTENT", raising=False)
    _run_real_start_preflight(monkeypatch, IntegrityResult(checked=True, source="git"))

    _run_ok(runtime, tmp_path / "backup")

    assert "stop_daemon" in harness.calls
    assert "start_daemon" in harness.calls


# ---------------------------------------------------------------------------
# Stop admissions: the protected-run gate and the handoff guard before the stop
# ---------------------------------------------------------------------------


def _staging_dirs(tmp_path: Path, backup_root: Path) -> list[Path]:
    return sorted(tmp_path.glob(f".{backup_root.name}.*.tmp"))


def _protected_run_seam(monkeypatch: pytest.MonkeyPatch) -> None:
    """Run the real protected-run gate against one active run that the daemon reports."""
    monkeypatch.setattr(hub_cli, "clear_protected_runs", real_clear_protected_runs)
    monkeypatch.setattr(hub_cli, "fetch_protected_runs", lambda _port: [dict(PROTECTED_RUN)])


def test_the_protected_run_gate_is_asked_about_the_running_daemon_port(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path
) -> None:
    _run_ok(runtime, tmp_path / "backup")

    assert harness.clear_seen is not None
    assert harness.clear_seen["port"] == runtime.read_only_operational_config().daemon_port


def test_wait_is_passed_to_the_protected_run_gate_without_force(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path
) -> None:
    _run_ok(runtime, tmp_path / "backup", "--wait")

    assert harness.clear_seen is not None
    assert harness.clear_seen["wait"] is True
    assert harness.clear_seen["force"] is False


def test_wait_is_passed_to_the_handoff_guard(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path
) -> None:
    _run_ok(runtime, tmp_path / "backup", "--wait")

    assert harness.handoff_seen is not None
    assert harness.handoff_seen.get("wait") is True


def test_a_protected_run_refuses_the_backup_before_the_stop_or_any_write(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _protected_run_seam(monkeypatch)
    backup_root = tmp_path / "backup"

    result = _invoke(runtime, "--output", str(backup_root))

    assert result.exit_code != 0
    assert "Refusing to back up: " in result.output
    assert "The running daemon was left alone." in result.output
    assert "stop_daemon" not in harness.calls
    assert "start_daemon" not in harness.calls
    assert not backup_root.exists()
    assert _staging_dirs(tmp_path, backup_root) == []


def test_force_interrupts_a_protected_run_as_gobby_stop_force_does(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _protected_run_seam(monkeypatch)

    _run_ok(runtime, tmp_path / "backup", "--force")

    assert "stop_daemon" in harness.calls


def test_an_unresolved_handoff_refuses_the_backup_before_the_stop_or_any_write(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path
) -> None:
    harness.handoff_block = "a session handoff is still in flight"
    backup_root = tmp_path / "backup"

    result = _invoke(runtime, "--output", str(backup_root))

    assert result.exit_code != 0
    assert "Refusing to back up: " in result.output
    assert "The running daemon was left alone." in result.output
    assert "stop_daemon" not in harness.calls
    assert not backup_root.exists()
    assert _staging_dirs(tmp_path, backup_root) == []


def test_wait_and_force_together_are_a_usage_error_that_stops_and_writes_nothing(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path
) -> None:
    backup_root = tmp_path / "backup"

    result = _invoke(runtime, "--output", str(backup_root), "--wait", "--force")

    assert result.exit_code == 2
    assert "--force and --wait are mutually exclusive" in result.output
    assert harness.admission_events == []
    assert "stop_daemon" not in harness.calls
    assert not backup_root.exists()
    assert _staging_dirs(tmp_path, backup_root) == []


def test_the_backup_stop_writes_restart_intent(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path
) -> None:
    _run_ok(runtime, tmp_path / "backup")

    assert harness.shutdown_intent_seen == "restart"


def test_a_rehearsal_target_takes_no_admission_and_no_stop(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    rehearsal = cast(
        RehearsalProfile,
        Mock(spec=RehearsalProfile, volumes=HUB_VOLUMES, qdrant_url=QDRANT_URL),
    )
    target = hub_cli.HubBackupTarget(
        containers=hub_cli.REQUIRED_CONTAINERS,
        falkordb_container=FALKORDB_CONTAINER,
        volumes=HUB_VOLUMES,
        rehearsal=rehearsal,
    )
    monkeypatch.setattr(hub_cli, "_hub_backup_target", lambda _database_url: target)
    monkeypatch.setattr(hub_cli, "control_rehearsal_services", Mock())
    harness.clear_result = False

    _run_ok(runtime, tmp_path / "rehearsal-backup")

    assert harness.admission_events == []
    assert "stop_daemon" not in harness.calls


def test_no_running_daemon_takes_no_admission(
    harness: _Harness, runtime: CliRuntime, tmp_path: Path
) -> None:
    harness.daemon_running = False
    harness.clear_result = False
    harness.handoff_block = "a session handoff is still in flight"

    _run_ok(runtime, tmp_path / "backup")

    assert harness.admission_events == []


@pytest.mark.parametrize("installed", [False, True])
def test_a_spawned_caller_is_refused_before_the_stop_when_no_service_restarts_the_daemon(
    harness: _Harness,
    runtime: CliRuntime,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    installed: bool,
) -> None:
    monkeypatch.setenv("GOBBY_AGENT_RUN_ID", "run-1")
    monkeypatch.setattr(
        "gobby.cli.installers.service.get_service_status", lambda: {"installed": installed}
    )

    result = _invoke(runtime, "--output", str(tmp_path / "backup"))

    assert (result.exit_code == 0) is installed, result.output
    assert ("stop_daemon" in harness.calls) is installed
    assert ("spawned agents may not stop or start the daemon" in result.output) is not installed
    assert ("The running daemon was left alone." in result.output) is not installed


@pytest.mark.parametrize("exit_code", [0, 3])
def test_a_restart_without_a_service_runs_gobby_start_and_reports_a_failure(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capfd: pytest.CaptureFixture[str],
    exit_code: int,
) -> None:
    stub = tmp_path / "python"
    stub.write_text(f"#!/bin/sh\necho start-progress\nexit {exit_code}\n")
    stub.chmod(0o755)
    spawned: list[subprocess.Popen[Any]] = []

    class _RecordedPopen(subprocess.Popen[Any]):
        def __init__(self, *args: Any, **kwargs: Any) -> None:
            super().__init__(*args, **kwargs)
            spawned.append(self)

    monkeypatch.setattr(sys, "executable", str(stub))
    monkeypatch.setattr(subprocess, "Popen", _RecordedPopen)
    monkeypatch.setattr(hub_cli, "load_rehearsal_profile", lambda: None)
    monkeypatch.setattr(
        "gobby.cli.installers.service.get_service_status", lambda: {"installed": False}
    )

    hub_cli._start_daemon()

    for process in spawned:
        process.wait()
    assert [process.args for process in spawned] == [[str(stub), "-m", "gobby.cli", "start"]]
    captured = capfd.readouterr()
    assert captured.out == "", "a --json backup keeps stdout for its result"
    assert "start-progress" in captured.err
    assert ("exited with code 3" in captured.err) is (exit_code == 3)
    assert ("Run `gobby start`" in captured.err) is (exit_code == 3)


@pytest.mark.parametrize("started", [True, False])
def test_a_restart_through_the_service_reports_a_service_start_that_failed(
    monkeypatch: pytest.MonkeyPatch,
    capfd: pytest.CaptureFixture[str],
    started: bool,
) -> None:
    """An installed service's start answer is read, never dropped."""
    answer: dict[str, object] = (
        {"success": True} if started else {"success": False, "error": "bootstrap refused"}
    )
    calls: list[str] = []

    def service_start() -> dict[str, object]:
        calls.append("service_start")
        return answer

    monkeypatch.setattr(hub_cli, "load_rehearsal_profile", lambda: None)
    monkeypatch.setattr(
        "gobby.cli.installers.service.get_service_status", lambda: {"installed": True}
    )
    monkeypatch.setattr("gobby.cli.installers.service.service_start", service_start)

    hub_cli._start_daemon()

    captured = capfd.readouterr()
    assert calls == ["service_start"]
    assert captured.out == "", "a --json backup keeps stdout for its result"
    assert ("bootstrap refused" in captured.err) is not started
    assert ("Run `gobby start`" in captured.err) is not started
