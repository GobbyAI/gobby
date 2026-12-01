"""Maintenance launch issuance and revoke-on-cleanup."""

from __future__ import annotations

import json
import os
import subprocess
import time
from pathlib import Path
from typing import Any, cast
from uuid import UUID, uuid4

import pytest
from falkordb import FalkorDB

from gobby.runtime_grants import DeploymentGrantContext, GrantBundle, GrantService
from gobby.runtime_grants.handshake import HandshakeService
from gobby.runtime_grants.launch import ManagedLaunch, merge_child_env
from gobby.runtime_grants.maintenance import HandshakeMaintenanceLaunchFactory
from gobby.runtime_grants.schema import FalkorNamespaceListing, GrantPrincipal, PostgresDirect
from gobby.runtime_grants.signing import signature_matches
from gobby.storage.managed_credentials import ManagedCredentialManager
from gobby.storage.schema_contract import expected_schema_identity
from gobby.utils.local_token import read_managed_api_token
from tests._timing import drain_asyncio_tasks
from tests.runtime_grants.support import (
    DEPLOYMENT_TOKEN,
    FENCING_EPOCH,
    GOLDEN_SECRET,
    StaticRuntime,
    config_snapshot,
    daemon_config,
)

pytestmark = pytest.mark.unit


@pytest.fixture(autouse=True)
def _maintenance_bootstrap(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    from gobby.utils import local_token

    bootstrap = tmp_path / "daemon-bootstrap.yaml"
    bootstrap.write_text("api_key: maintenance-test-key\n")
    monkeypatch.setattr(local_token, "_daemon_bootstrap", None)
    local_token.bind_daemon_bootstrap(bootstrap)


_GOLDEN = Path(__file__).resolve().parent / "golden" / "direct_datastores.json"


def test_maintenance_launch_exports_its_envelope_owner(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("GOBBY_AGENT_RUN_ID", "ambient-run")
    monkeypatch.setenv("GOBBY_SESSION_ID", "ambient-session")
    monkeypatch.setenv("GOBBY_PROJECT_ID", "ambient-project")
    handshake = _Handshake()
    credentials = _RecordingCredentials()
    with _factory(handshake, credentials).open("orphan-project", timeout_seconds=30) as launch:
        grant = GrantBundle.model_validate_json(launch.grant_path.read_bytes())
        child_env = merge_child_env(launch.env)
        assert child_env is not None
        assert child_env.get("GOBBY_MANAGED_EXECUTION_ID") == grant.principal.execution_id
        assert child_env.get("GOBBY_PROJECT_ID") == "orphan-project"
        assert "GOBBY_AGENT_RUN_ID" not in child_env
        assert "GOBBY_SESSION_ID" not in child_env
        assert "GOBBY_AGENT_API_TOKEN" not in child_env
        assert read_managed_api_token(child_env) == grant.managed_api_token


def test_launch_signs_with_current_capability_key(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Each launch signs with the capability key on disk now, never the machine bearer."""
    from unittest.mock import MagicMock

    from starlette.requests import Request

    from gobby.runtime_grants.handshake import HandshakeRejection
    from gobby.servers.auth_service import AuthService
    from gobby.storage.hub.protocol import HubDatabase
    from gobby.utils import local_token
    from gobby.utils.capability_signing_key import CAPABILITY_SIGNING_KEY_FILENAME

    bootstrap = tmp_path / "bootstrap.yaml"
    signing_key = tmp_path / CAPABILITY_SIGNING_KEY_FILENAME
    bootstrap.write_text("api_key: first-key\n")
    monkeypatch.setattr(local_token, "_daemon_bootstrap", None)
    local_token.bind_daemon_bootstrap(bootstrap)
    handshake = _Handshake()
    credentials = _RecordingCredentials()
    factory = HandshakeMaintenanceLaunchFactory(
        handshake=cast(HandshakeService, handshake),
        credentials=cast(ManagedCredentialManager, credentials),
        machine_id="machine-1",
    )
    database = MagicMock(spec=HubDatabase)
    database.fetchone.return_value = {"login_capable": True}
    monkeypatch.setattr("gobby.servers.auth_service.resolve_auth_schema", lambda _: "auth")
    service = AuthService(
        lambda: database, bootstrap_file=bootstrap, break_glass_file=tmp_path / "absent-break-glass"
    )
    tokens: list[str] = []
    for key in (b"\x01" * 32, b"\x02" * 32):
        replacement = tmp_path / "replacement-key"
        replacement.write_bytes(key)
        replacement.chmod(0o600)
        replacement.replace(signing_key)
        with factory.open("project-1", timeout_seconds=30) as launch:
            assert "GOBBY_AGENT_API_TOKEN" not in launch.env
            token = read_managed_api_token(launch.env)
            assert token is not None
            tokens.append(token)
            request = Request(
                {
                    "type": "http",
                    "method": "GET",
                    "path": "/api/providers/models",
                    "headers": [(b"authorization", f"Bearer {token}".encode())],
                    "query_string": b"",
                }
            )
            assert service.authenticate(request).allowed
    assert tokens[0] != tokens[1]
    assert local_token.verify_agent_api_token(tokens[0], service.managed_signing_key()) is None
    # An unsafe key file fails closed rather than being replaced under live grants.
    signing_key.chmod(0o644)
    with pytest.raises(HandshakeRejection, match="signing_key_unavailable") as error:
        with factory.open("project-1", timeout_seconds=30):
            pytest.fail("an unsafe key admitted a maintenance launch")
    assert error.value.code == "signing_key_unavailable"
    assert handshake.calls == 2


class _RecordingCredentials:
    def __init__(self, *, fail: bool = False) -> None:
        self.revoked: list[tuple[UUID, str]] = []
        self._fail = fail

    def revoke(self, execution_id: UUID, reason: str) -> None:
        self.revoked.append((execution_id, reason))
        if self._fail:
            raise RuntimeError("revoke failed")


class _Handshake:
    def __init__(self, *, error: Exception | None = None) -> None:
        self.error = error
        self.calls = 0
        self.issued_kwargs: list[dict[str, Any]] = []

    def issue_for_maintenance(self, **kwargs: Any) -> GrantBundle:
        self.calls += 1
        self.issued_kwargs.append(kwargs)
        if self.error is not None:
            raise self.error
        grant = GrantBundle.model_validate_json(_GOLDEN.read_bytes())
        principal = grant.principal.model_copy(
            update={
                "kind": "maintenance",
                "session_id": None,
                "execution_id": kwargs["execution_id"],
                "machine_id": kwargs["machine_id"],
                "project_id": kwargs["project_id"],
            }
        )
        return grant.model_copy(update={"principal": principal})


def _factory(
    handshake: _Handshake,
    credentials: _RecordingCredentials,
) -> HandshakeMaintenanceLaunchFactory:
    return HandshakeMaintenanceLaunchFactory(
        handshake=cast(HandshakeService, handshake),
        credentials=cast(ManagedCredentialManager, credentials),
        machine_id="machine-1",
    )


@pytest.mark.integration
def test_namespace_listing_launch_issues_only_ids_to_gcode(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    host = os.environ.get("GOBBY_TEST_FALKOR_HOST")
    port = os.environ.get("GOBBY_TEST_FALKOR_PORT")
    password = os.environ.get("GOBBY_TEST_FALKOR_PASSWORD")
    if host != "127.0.0.1" or port != "26379" or not password:
        pytest.skip("requires the isolated FalkorDB test store")
    binary = Path(__file__).resolve().parents[2] / "target/debug/gcode"
    if not binary.is_file():
        pytest.skip("requires the checkout gcode binary")
    machine_id = str(uuid4())
    monkeypatch.setenv("GOBBY_HOME", str(tmp_path))
    (tmp_path / "machine_id").write_text(machine_id)
    monkeypatch.setattr(
        "gobby.runtime_grants.service.installed_schema_identity", expected_schema_identity
    )
    config = daemon_config(falkor_host=host, falkor_port=int(port), falkor_password=password)
    service = GrantService(
        StaticRuntime(config_snapshot(config, revision=1)),
        DeploymentGrantContext(DEPLOYMENT_TOKEN, FENCING_EPOCH, GOLDEN_SECRET),
    )

    def issue_postgres(_principal: GrantPrincipal) -> PostgresDirect:
        pytest.fail("the listing must not issue a PostgreSQL credential")

    credentials = _RecordingCredentials()
    factory = HandshakeMaintenanceLaunchFactory(
        handshake=HandshakeService(
            grants=service,
            local_machine_id=machine_id,
            issue_postgres=issue_postgres,
            admitted_projects=frozenset(),
            clock=lambda: int(time.time()),
        ),
        credentials=cast(ManagedCredentialManager, credentials),
        machine_id=machine_id,
    )
    store = FalkorDB(host=host, port=int(port), password=password, socket_timeout=5)
    graph = store.select_graph("gobby_code")
    project_id = str(uuid4())
    try:
        graph.query(
            "CREATE (:CodeFile {project: $id, file_path: 'private-file-content'})",
            {"id": project_id},
        )
        with factory.open("", timeout_seconds=60) as launch:
            raw = launch.grant_path.read_bytes()
            grant = GrantBundle.model_validate_json(raw)
            assert signature_matches(grant, GOLDEN_SECRET)
            assert grant.principal.kind == "maintenance"
            assert grant.principal.project_id == ""
            assert (
                grant.capabilities.postgres.mode == grant.capabilities.qdrant.mode == "unavailable"
            )
            assert grant.capabilities.broker_operations == ()
            assert isinstance(grant.capabilities.falkordb, FalkorNamespaceListing)
            assert project_id in grant.capabilities.falkordb.project_ids
            assert b"private-file-content" not in raw
            assert b"managed_api_token" not in raw
            assert "GOBBY_PROJECT_ID" not in launch.env
            list_result = subprocess.run(
                [str(binary), "--format", "json", "graph", "projects"],
                env=merge_child_env(launch.env),
                cwd=tmp_path,
                capture_output=True,
                timeout=10,
                check=True,
            )
            assert json.loads(list_result.stdout) == {
                "project_ids": list(grant.capabilities.falkordb.project_ids)
            }
            for command in (
                ["contract"],
                ["graph", "clear"],
                ["--project", str(tmp_path), "graph", "projects"],
                ["graph", "projects", "--project-id", project_id],
            ):
                refused = subprocess.run(
                    [str(binary), *command],
                    env=merge_child_env(launch.env),
                    cwd=tmp_path,
                    capture_output=True,
                    timeout=10,
                    check=False,
                )
                assert refused.returncode != 0
                assert json.loads(refused.stderr)["error"] == "unauthorized"
        assert not launch.grant_path.exists()
        assert credentials.revoked == []
    finally:
        try:
            graph.query("MATCH (n:CodeFile {project: $id}) DELETE n", {"id": project_id})
        finally:
            store.close()


def test_open_does_not_revoke_when_issue_fails() -> None:
    handshake = _Handshake(error=RuntimeError("issue failed"))
    credentials = _RecordingCredentials()
    factory = _factory(handshake, credentials)

    with (
        pytest.raises(RuntimeError, match="issue failed"),
        factory.open("project-1", timeout_seconds=1),
    ):
        raise AssertionError("unreachable")

    assert handshake.calls == 1
    assert credentials.revoked == []


def test_open_revokes_only_after_issue(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    handshake = _Handshake()
    credentials = _RecordingCredentials()
    factory = _factory(handshake, credentials)
    launch = ManagedLaunch(grant_path=tmp_path / "grant.json", env={})

    def _return_launch(*_args: object, **_kwargs: object) -> ManagedLaunch:
        return launch

    monkeypatch.setattr(
        "gobby.runtime_grants.maintenance.materialize_managed_launch",
        _return_launch,
    )

    with factory.open("project-1", timeout_seconds=1) as opened:
        assert opened is launch

    assert len(credentials.revoked) == 1
    assert credentials.revoked[0][1] == "maintenance-complete"


def test_open_forwards_overlay_claim(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    handshake = _Handshake()
    credentials = _RecordingCredentials()
    factory = _factory(handshake, credentials)
    launch = ManagedLaunch(grant_path=tmp_path / "grant.json", env={})

    monkeypatch.setattr(
        "gobby.runtime_grants.maintenance.materialize_managed_launch",
        lambda *_args, **_kwargs: launch,
    )

    overlay = "0d1a4ce8-6f21-5d59-8abc-9d2f5b2b8a7a"
    with factory.open("project-1", timeout_seconds=1, code_overlay_project_id=overlay):
        pass
    with factory.open("project-1", timeout_seconds=1):
        pass

    claims = [kwargs["code_overlay_project_id"] for kwargs in handshake.issued_kwargs]
    assert claims == [overlay, None]


def test_open_preserves_body_error_when_revoke_fails(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    handshake = _Handshake()
    credentials = _RecordingCredentials(fail=True)
    factory = _factory(handshake, credentials)
    launch = ManagedLaunch(grant_path=tmp_path / "grant.json", env={})

    def _return_launch(*_args: object, **_kwargs: object) -> ManagedLaunch:
        return launch

    monkeypatch.setattr(
        "gobby.runtime_grants.maintenance.materialize_managed_launch",
        _return_launch,
    )

    with (
        pytest.raises(ValueError, match="body failed"),
        factory.open("project-1", timeout_seconds=1),
    ):
        raise ValueError("body failed")

    assert len(credentials.revoked) == 1


@pytest.mark.asyncio
async def test_open_async_yields_launch(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    handshake = _Handshake()
    credentials = _RecordingCredentials()
    factory = _factory(handshake, credentials)
    launch = ManagedLaunch(grant_path=tmp_path / "grant.json", env={})

    def _return_launch(*_args: object, **_kwargs: object) -> ManagedLaunch:
        return launch

    monkeypatch.setattr(
        "gobby.runtime_grants.maintenance.materialize_managed_launch",
        _return_launch,
    )

    async with factory.open_async("project-1", timeout_seconds=1) as opened:
        assert opened is launch

    assert len(credentials.revoked) == 1


@pytest.mark.asyncio
async def test_open_async_double_cancel_during_entry_still_exits(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    import asyncio

    handshake = _Handshake()
    credentials = _RecordingCredentials()
    factory = _factory(handshake, credentials)
    launch = ManagedLaunch(grant_path=tmp_path / "grant.json", env={})
    monkeypatch.setattr(
        "gobby.runtime_grants.maintenance.materialize_managed_launch",
        lambda *_args, **_kwargs: launch,
    )
    real_to_thread = asyncio.to_thread
    entered = asyncio.Event()

    async def slow_to_thread(func: Any, *args: Any, **kwargs: Any) -> Any:
        if getattr(func, "__name__", "") == "__enter__":
            entered.set()
            await drain_asyncio_tasks(cycles=5)
        return await real_to_thread(func, *args, **kwargs)

    monkeypatch.setattr("gobby.runtime_grants.maintenance.asyncio.to_thread", slow_to_thread)

    async def _run() -> None:
        async with factory.open_async("project-1", timeout_seconds=1):
            pass

    task = asyncio.create_task(_run())
    await drain_asyncio_tasks(cycles=8)
    assert entered.is_set() or task.done()
    task.cancel()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert len(credentials.revoked) == 1
