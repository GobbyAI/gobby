"""An unhealthy service container refuses the stop when the start half runs Compose."""

from __future__ import annotations

import functools
import importlib
import subprocess
from collections.abc import Callable
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock

import pytest
from click.testing import CliRunner

from gobby.cli import cli, cutover, daemon_preflight, service_preflight
from gobby.cli.installers.docker_guard import DockerTestProtectError
from gobby.cli.runtime import CliRuntime
from gobby.config.app import DaemonConfig
from gobby.servers.routes.admin import _lifecycle
from gobby.storage import schema_divergence

pytestmark = pytest.mark.unit

daemon_lifecycle = importlib.import_module("gobby.cli.daemon_lifecycle")

_CANDIDATE = Path("/workspace/target/release/gdaemon")
_HEALTHY = {
    "postgres": ("running", "Up 2 days (healthy)"),
    "qdrant": ("running", "Up 2 days (healthy)"),
    "falkordb": ("running", "Up 2 days (healthy)"),
}
_HUNG_GRAPH = {**_HEALTHY, "falkordb": ("running", "Up 2 days (unhealthy)")}

DockerStub = Callable[[dict[str, tuple[str, str]]], Mock]


@pytest.fixture
def docker(monkeypatch: pytest.MonkeyPatch) -> DockerStub:
    """Answer the container query with the given service states; no real process runs."""

    def answer(containers: dict[str, tuple[str, str]]) -> Mock:
        lines = [f"{name}\t{state}\t{status}" for name, (state, status) in containers.items()]
        run = Mock(return_value=subprocess.CompletedProcess(["docker"], 0, "\n".join(lines), ""))
        monkeypatch.setattr(subprocess, "run", run)
        return run

    return answer


@pytest.fixture
def local_start_half(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """Pass every other start-half gate, so only the service check can refuse."""
    monkeypatch.setenv("GOBBY_HOME", str(tmp_path))
    config = DaemonConfig()
    config.agent_sandbox.enabled = False
    config.web_chat_sandbox.enabled = False
    monkeypatch.setattr(CliRuntime, "read_only_operational_config", lambda _runtime: config)
    bootstrap = SimpleNamespace(
        datastore_mode="local", database_url="postgresql://bootstrap.example/gobby"
    )
    monkeypatch.setattr(daemon_preflight, "load_bootstrap", lambda: bootstrap)
    monkeypatch.setattr(schema_divergence, "binary_set_apply_refusal", lambda *_a, **_k: None)
    monkeypatch.setattr(schema_divergence, "schema_apply_refusal", lambda *_a, **_k: None)
    for gate in (
        "worktree_daemon_refusal",
        "dirty_bundled_content_refusal",
        "open_preflight_hub",
        "_candidate_identity_refusal",
        "plan_schema",
        "preflight_schema",
        "verify_catalog_test_cluster",
    ):
        monkeypatch.setattr(daemon_preflight, gate, lambda *_a, **_k: None)


def test_all_services_healthy_is_no_refusal(docker: DockerStub) -> None:
    run = docker(_HEALTHY)

    assert service_preflight.managed_services_refusal() is None
    assert run.call_count == 1, "the containers were queried"


@pytest.mark.parametrize("service", ["postgres", "qdrant", "falkordb"])
@pytest.mark.parametrize(
    "container",
    [
        pytest.param(("running", "Up 10 hours (unhealthy)"), id="unhealthy"),
        pytest.param(("running", "Up 2 seconds (health: starting)"), id="starting"),
        pytest.param(("running", "Up 2 hours"), id="no-health-report"),
        pytest.param(("exited", "Exited (137) 3 minutes ago"), id="stopped"),
        pytest.param(("paused", "Up 2 hours (Paused)"), id="paused"),
    ],
)
def test_a_service_that_is_not_healthy_is_named_with_its_status(
    docker: DockerStub, service: str, container: tuple[str, str]
) -> None:
    docker({**_HEALTHY, service: container})

    refusal = service_preflight.managed_services_refusal()

    assert refusal is not None
    assert f"{service} ({container[1]})" in refusal
    assert "gobby restart --docker" in refusal
    for healthy in _HEALTHY.keys() - {service}:
        assert healthy not in refusal


def test_a_missing_container_is_named(docker: DockerStub) -> None:
    docker({name: state for name, state in _HEALTHY.items() if name != "qdrant"})

    refusal = service_preflight.managed_services_refusal()

    assert refusal is not None
    assert "qdrant (no container)" in refusal


@pytest.mark.parametrize(
    ("failure", "expected"),
    [
        (FileNotFoundError("docker"), "docker"),
        (subprocess.TimeoutExpired(["docker"], 10), "timed out"),
    ],
)
def test_a_docker_query_that_cannot_answer_refuses(
    monkeypatch: pytest.MonkeyPatch, failure: Exception, expected: str
) -> None:
    monkeypatch.setattr(subprocess, "run", Mock(side_effect=failure))

    refusal = service_preflight.managed_services_refusal()

    assert refusal is not None
    assert expected in refusal


_DOCKER_TEXT = "synthetic-credential"


@pytest.mark.parametrize(
    ("outcome", "expected"),
    [
        pytest.param(
            subprocess.CompletedProcess(["docker"], 125, "", f"error: {_DOCKER_TEXT}"),
            "exit status 125",
            id="failed",
        ),
        pytest.param(OSError(_DOCKER_TEXT), "could not run: OSError", id="not-started"),
        pytest.param(
            subprocess.CompletedProcess(["docker"], 0, f"{_DOCKER_TEXT}\n", ""),
            "unreadable",
            id="unreadable-line",
        ),
        pytest.param(
            subprocess.CompletedProcess(
                ["docker"], 0, "".join(f"{_DOCKER_TEXT}\trunning\tUp\n" for _ in range(2)), ""
            ),
            "postgres (no container)",
            id="unknown-service",
        ),
    ],
)
def test_a_docker_failure_is_classified_without_docker_text(
    monkeypatch: pytest.MonkeyPatch, outcome: object, expected: str
) -> None:
    """The refusal reaches the daemon log, so Docker's own words stay out of it."""
    monkeypatch.setattr(subprocess, "run", Mock(side_effect=[outcome]))

    refusal = service_preflight.managed_services_refusal()

    assert refusal is not None
    assert expected in refusal
    assert _DOCKER_TEXT not in refusal


def test_two_containers_of_one_service_refuse(monkeypatch: pytest.MonkeyPatch) -> None:
    line = "qdrant\trunning\tUp 2 days (healthy)\n"
    listed = subprocess.CompletedProcess(["docker"], 0, line * 2, "")
    monkeypatch.setattr(subprocess, "run", Mock(return_value=listed))

    refusal = service_preflight.managed_services_refusal()

    assert refusal is not None
    assert "more than one qdrant" in refusal


def test_the_docker_query_is_bounded_and_scoped_to_the_managed_project(docker: DockerStub) -> None:
    run = docker(_HEALTHY)

    service_preflight.managed_services_refusal()

    assert run.call_count == 1
    command = run.call_args.args[0]
    assert command[:3] == ["docker", "ps", "-a"]
    assert "label=com.docker.compose.project=services" in command
    assert "label=com.docker.compose.oneoff=False" in command
    assert 0 < run.call_args.kwargs["timeout"] <= 10


@pytest.mark.usefixtures("local_start_half")
def test_the_start_proof_refuses_a_hung_service_by_default(docker: DockerStub) -> None:
    """hub-backup, pack, unpack and rollback take this default; their start half runs Compose."""
    docker(_HUNG_GRAPH)

    refusal = daemon_preflight.restart_start_refusal(CliRuntime(config_file=None))

    assert refusal is not None
    assert "falkordb (Up 2 days (unhealthy))" in refusal


@pytest.mark.usefixtures("local_start_half")
def test_cutover_refuses_a_hung_service_before_stopping_or_promoting(
    tmp_path: Path, docker: DockerStub, monkeypatch: pytest.MonkeyPatch
) -> None:
    docker(_HUNG_GRAPH)
    monkeypatch.setattr(
        cutover,
        "_build_artifacts",
        lambda _root: cutover._Build({"gdaemon": _CANDIDATE}, "unused client"),
    )
    monkeypatch.setattr(cutover, "workspace_source_identity", lambda *_a: "test-source")
    monkeypatch.setattr(cutover, "preflight_binary_promotions", lambda *_a, **_k: None)
    monkeypatch.setattr(cutover, "_prove_catalog_freshness", lambda *_a: None)
    promote = Mock()
    monkeypatch.setattr(cutover, "promote_workspace_binary_set", promote)
    stop = Mock(return_value=False)
    start = Mock()

    with pytest.raises(cutover.CutoverError, match=r"falkordb \(Up 2 days \(unhealthy\)\)"):
        cutover.run_cutover(
            tmp_path,
            tmp_path / "bin",
            stop_daemon=stop,
            start_daemon=start,
            start_refusal=lambda candidate: daemon_preflight.restart_start_refusal(
                CliRuntime(config_file=None), candidate
            ),
        )

    stop.assert_not_called()
    promote.assert_not_called()
    start.assert_not_called()
    assert not (tmp_path / "bin").exists(), "nothing was installed"


@pytest.mark.usefixtures("local_start_half")
def test_full_restart_refuses_a_hung_service_and_leaves_the_daemon_running(
    docker: DockerStub, monkeypatch: pytest.MonkeyPatch
) -> None:
    docker(_HUNG_GRAPH)
    stop = Mock(return_value=False)
    monkeypatch.setattr(daemon_lifecycle, "_do_stop", stop)

    result = CliRunner().invoke(cli, ["restart", "--full"])

    assert result.exit_code == 1, result.output
    assert "falkordb (Up 2 days (unhealthy))" in result.output
    assert "The running daemon was left alone." in result.output
    stop.assert_not_called()


@pytest.mark.usefixtures("local_start_half")
def test_restart_docker_reaches_the_stop_with_a_hung_service(
    docker: DockerStub, monkeypatch: pytest.MonkeyPatch
) -> None:
    """It restarts the containers, so it is the recovery the refusal names."""
    docker(_HUNG_GRAPH)
    stop = Mock(return_value=False)
    monkeypatch.setattr(daemon_lifecycle, "_do_stop", stop)

    result = CliRunner().invoke(cli, ["restart", "--docker"])

    assert "Refusing to restart" not in result.output
    assert "Warning: managed services are not healthy: falkordb" in result.output
    stop.assert_called_once()


@pytest.mark.usefixtures("local_start_half")
def test_plain_restart_warns_about_a_hung_service_and_proceeds(
    docker: DockerStub, monkeypatch: pytest.MonkeyPatch
) -> None:
    """It replaces only the Python backend and never runs Compose."""
    docker(_HUNG_GRAPH)
    backend = Mock(return_value=True)
    monkeypatch.setattr(daemon_lifecycle, "_restart_backend", backend)

    result = CliRunner().invoke(cli, ["restart"])

    assert result.exit_code == 0, result.output
    assert "Warning: " in result.output
    assert "falkordb (Up 2 days (unhealthy))" in result.output
    backend.assert_called_once()


@pytest.mark.usefixtures("local_start_half")
@pytest.mark.parametrize(
    ("containers", "stops"), [(_HUNG_GRAPH, 0), (_HEALTHY, 1)], ids=["hung", "healthy"]
)
def test_a_plain_restart_that_must_replace_the_whole_daemon_needs_healthy_services(
    docker: DockerStub,
    monkeypatch: pytest.MonkeyPatch,
    containers: dict[str, tuple[str, str]],
    stops: int,
) -> None:
    """Without a serving backend it falls back to the full stop and start, which runs Compose."""
    docker(containers)
    stop = Mock(return_value=False)
    monkeypatch.setattr(daemon_lifecycle, "_restart_backend", Mock(return_value=None))
    monkeypatch.setattr(daemon_lifecycle, "_do_stop", stop)

    result = CliRunner().invoke(cli, ["restart"])

    assert result.exit_code == 1, result.output
    assert stop.call_count == stops
    refused = "Refusing to restart: managed services are not healthy" in result.output
    assert refused == (stops == 0)


@pytest.mark.usefixtures("local_start_half")
def test_a_plain_restart_on_windows_refuses_a_hung_service(
    docker: DockerStub, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Windows has no backend-only restart, so a plain one runs the full start half."""
    docker(_HUNG_GRAPH)
    windows = SimpleNamespace(**{**vars(daemon_lifecycle.os), "name": "nt"})
    monkeypatch.setattr(daemon_lifecycle, "os", windows)
    backend = Mock(return_value=True)
    stop = Mock(return_value=False)
    monkeypatch.setattr(daemon_lifecycle, "_restart_backend", backend)
    monkeypatch.setattr(daemon_lifecycle, "_do_stop", stop)

    result = CliRunner().invoke(cli, ["restart"])

    assert result.exit_code == 1, result.output
    assert "Refusing to restart: managed services are not healthy" in result.output
    backend.assert_not_called()
    stop.assert_not_called()


@pytest.mark.usefixtures("local_start_half")
def test_plain_restart_is_quiet_when_every_service_is_healthy(
    docker: DockerStub, monkeypatch: pytest.MonkeyPatch
) -> None:
    docker(_HEALTHY)
    backend = Mock(return_value=True)
    monkeypatch.setattr(daemon_lifecycle, "_restart_backend", backend)

    result = CliRunner().invoke(cli, ["restart"])

    assert result.exit_code == 0, result.output
    assert "Warning: " not in result.output
    backend.assert_called_once()


@pytest.mark.usefixtures("local_start_half")
def test_the_admin_restart_proof_warns_about_a_hung_service_and_passes(
    docker: DockerStub, caplog: pytest.LogCaptureFixture
) -> None:
    docker(_HUNG_GRAPH)
    caplog.set_level("WARNING", logger=_lifecycle.__name__)

    assert _lifecycle._restart_start_refusal() is None

    warnings = [r.getMessage() for r in caplog.records if r.name == _lifecycle.__name__]
    assert len(warnings) == 1
    assert "falkordb (Up 2 days (unhealthy))" in warnings[0]


def test_the_docker_guard_refuses_the_query_when_the_real_runner_would_run_it(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Under test protection the query refuses before Docker runs, as every Compose call does."""
    calls: list[object] = []

    @functools.wraps(subprocess.run)
    def real_run(*args: object, **kwargs: object) -> None:
        calls.append(args)
        raise AssertionError("docker ran")

    monkeypatch.setattr(subprocess, "run", real_run)
    monkeypatch.setenv("GOBBY_TEST_PROTECT", "1")
    monkeypatch.delenv("GOBBY_TEST_ALLOW_DOCKER", raising=False)

    with pytest.raises(DockerTestProtectError):
        service_preflight.managed_services_refusal()
    assert calls == []
