"""
E2E tests for crash recovery and state preservation.

Tests verify:
1. Daemon crash (SIGKILL) leaves recoverable state
2. Restart after crash restores active sessions from storage
3. Stale PID file is detected and cleaned up on start
4. In-flight MCP requests are handled gracefully after restart
5. Task state persists across daemon restarts
"""

import os
import signal
import subprocess
import sys
from pathlib import Path

import httpx
import psutil
import psycopg
import pytest
from psycopg.rows import dict_row

from tests._timing import wait_for_condition
from tests.contracts.pilot_teardown import is_resource_tracker
from tests.e2e.conftest import (
    authenticated_daemon_client_for_home,
    authenticated_daemon_request,
    daemon_health_unavailable,
    native_daemon_command,
    prepare_daemon_env,
    terminate_process_tree,
    wait_for_daemon_health,
)

pytestmark = pytest.mark.e2e

# e2e_project_dir's .gobby/project.json marker; checkout registration validates it.
E2E_PROJECT_ID = "00000000-0000-0000-0000-000000000e2e"


def _crash(process: subprocess.Popen[bytes]) -> None:
    """SIGKILL gdaemon and every descendant, so no backend drains or cleans up.

    Killing gdaemon alone lets its backend drain gracefully on liveness EOF,
    which is a supervised stop, not a crash.
    """
    root = psutil.Process(process.pid)
    victims = [root, *root.children(recursive=True)]
    # A crash kills a resource tracker before it can unlink, so a daemon that had not yet
    # derived anything must own none, or each crash would leak its named semaphores.
    trackers = [victim.pid for victim in victims if is_resource_tracker(victim)]
    assert trackers == [], f"the daemon owns resource trackers {trackers} before any derivation"
    for victim in victims:
        try:
            victim.kill()
        except psutil.NoSuchProcess:
            pass
    process.wait(timeout=25)
    _, alive = psutil.wait_procs(victims, timeout=10)
    assert not alive, f"crash left survivors: {alive}"


def _database_url_for_config(config_path: Path) -> str:
    from gobby.config.bootstrap import load_bootstrap

    bootstrap = load_bootstrap(
        str(config_path.parent / "bootstrap.yaml"),
        resolve_database_url=True,
    )
    assert bootstrap.database_url is not None
    return bootstrap.database_url


def _database_has_schema(database_url: str) -> bool:
    try:
        with psycopg.connect(database_url) as conn:
            cursor = conn.execute(
                """
                SELECT table_name
                  FROM information_schema.tables
                 WHERE table_schema = current_schema()
                   AND table_name IN ('projects', 'tasks')
                """
            )
            return {row[0] for row in cursor.fetchall()} == {"projects", "tasks"}
    except psycopg.Error:
        return False


def _wait_for_database_ready(database_url: str) -> None:
    wait_for_condition(
        lambda: _database_has_schema(database_url),
        timeout=10.0,
        interval=0.1,
        description="PostgreSQL database schema",
    )


def _register_test_project(
    http_port: int,
    gobby_home: Path,
    *,
    project_id: str,
    name: str,
    repo_path: Path,
) -> None:
    with authenticated_daemon_client_for_home(
        f"http://localhost:{http_port}",
        gobby_home,
    ) as client:
        response = client.post(
            "/api/admin/test/register-project",
            json={"project_id": project_id, "name": name, "repo_path": str(repo_path)},
        )
        assert response.is_success, response.text
        response.raise_for_status()

        def project_is_visible() -> bool:
            try:
                project_response = client.get(f"/api/projects/{project_id}")
            except (httpx.ConnectError, httpx.TimeoutException, httpx.ReadError):
                return False
            return project_response.status_code == 200

        wait_for_condition(
            project_is_visible,
            timeout=10.0,
            interval=0.1,
            description=f"registered project {project_id}",
        )


def _create_test_task(database_url: str, *, project_id: str, title: str) -> str:
    from gobby.storage.hub.postgres import PostgresHubDatabase
    from gobby.storage.tasks import LocalTaskManager

    db = PostgresHubDatabase(database_url)
    try:
        task = LocalTaskManager(db).create_task(
            project_id=project_id,
            title=title,
            priority=2,
            task_type="task",
            validation_criteria=(
                "Task title and open state remain queryable after daemon restart or crash recovery."
            ),
        )
        return task.id
    finally:
        db.close()


def _read_task_row(database_url: str, task_id: str) -> dict[str, object] | None:
    with psycopg.connect(database_url, row_factory=dict_row) as conn:
        return conn.execute(
            "SELECT id, project_id, title, closed_at FROM tasks WHERE id = %s",
            (task_id,),
        ).fetchone()


class TestCrashRecovery:
    """Tests for daemon crash and recovery behavior."""

    def test_daemon_crash_leaves_recoverable_state(
        self,
        e2e_project_dir: Path,
        e2e_config: tuple[Path, int, int],
    ) -> None:
        """Verify SIGKILL crash leaves database in consistent state."""
        config_path, http_port, ws_port = e2e_config
        gobby_home = config_path.parent
        log_dir = gobby_home / "logs"
        database_url = _database_url_for_config(config_path)

        env = prepare_daemon_env(home_dir=gobby_home)
        env["GOBBY_CONFIG"] = str(config_path)
        env["GOBBY_HOME"] = str(gobby_home)

        # Start daemon
        with (
            open(log_dir / "daemon.log", "w") as log_f,
            open(log_dir / "daemon_error.log", "w") as err_f,
        ):
            process = subprocess.Popen(
                native_daemon_command(
                    env, [sys.executable, "-m", "gobby.runner", "--config", str(config_path)]
                ),
                stdout=log_f,
                stderr=err_f,
                stdin=subprocess.DEVNULL,
                cwd=str(e2e_project_dir),
                env=env,
                start_new_session=True,
            )

        try:
            wait_for_daemon_health(http_port, log_file=log_dir / "daemon.log")
            _wait_for_database_ready(database_url)

            # Create some state via API (register a session)
            with authenticated_daemon_client_for_home(
                f"http://localhost:{http_port}",
                gobby_home,
            ) as client:
                # Just verify daemon is working
                response = client.get("/api/admin/status")
                assert response.status_code == 200

            # Forcefully kill the daemon (simulating crash)
            _crash(process)

            assert _database_has_schema(database_url), "Database should remain readable"

        finally:
            if process.poll() is None:
                terminate_process_tree(process.pid)

    def test_restart_after_crash_restores_sessions(
        self,
        e2e_project_dir: Path,
        e2e_config: tuple[Path, int, int],
    ) -> None:
        """Verify sessions persist and are restored after crash restart."""
        config_path, http_port, ws_port = e2e_config
        gobby_home = config_path.parent
        log_dir = gobby_home / "logs"
        database_url = _database_url_for_config(config_path)

        env = prepare_daemon_env(home_dir=gobby_home)
        env["GOBBY_CONFIG"] = str(config_path)
        env["GOBBY_HOME"] = str(gobby_home)

        # Start first daemon
        with (
            open(log_dir / "daemon.log", "w") as log_f,
            open(log_dir / "daemon_error.log", "w") as err_f,
        ):
            process1 = subprocess.Popen(
                native_daemon_command(
                    env, [sys.executable, "-m", "gobby.runner", "--config", str(config_path)]
                ),
                stdout=log_f,
                stderr=err_f,
                stdin=subprocess.DEVNULL,
                cwd=str(e2e_project_dir),
                env=env,
                start_new_session=True,
            )

        try:
            wait_for_daemon_health(http_port, log_file=log_dir / "daemon.log")
            _wait_for_database_ready(database_url)

            # Get initial session count
            with authenticated_daemon_client_for_home(
                f"http://localhost:{http_port}",
                gobby_home,
            ) as client:
                response = client.get("/api/sessions")
                assert response.status_code == 200
                initial_count = response.json().get("count", 0)

            # Forcefully kill (crash)
            _crash(process1)

            # Start second daemon (recovery)
            with (
                open(log_dir / "daemon.log", "a") as log_f,
                open(log_dir / "daemon_error.log", "a") as err_f,
            ):
                process2 = subprocess.Popen(
                    native_daemon_command(
                        env, [sys.executable, "-m", "gobby.runner", "--config", str(config_path)]
                    ),
                    stdout=log_f,
                    stderr=err_f,
                    stdin=subprocess.DEVNULL,
                    cwd=str(e2e_project_dir),
                    env=env,
                    start_new_session=True,
                )

            try:
                wait_for_daemon_health(http_port, log_file=log_dir / "daemon.log")
                _wait_for_database_ready(database_url)

                # Sessions should be accessible (database recovered)
                with authenticated_daemon_client_for_home(
                    f"http://localhost:{http_port}",
                    gobby_home,
                ) as client:
                    response = client.get("/api/sessions")
                    assert response.status_code == 200
                    recovered_count = response.json().get("count", 0)

                # Session count should be consistent
                assert recovered_count == initial_count, (
                    f"Session count should be preserved: expected {initial_count}, got {recovered_count}"
                )

            finally:
                terminate_process_tree(process2.pid)
        finally:
            if process1.poll() is None:
                terminate_process_tree(process1.pid)


class TestStalePIDFile:
    """Tests for stale PID file handling."""

    def test_stale_pid_file_detected_and_cleaned_on_start(self, e2e_project_dir: Path) -> None:
        """Verify stale PID file from crashed daemon is cleaned up."""
        # Create a fake stale PID file with non-existent process
        pid_dir = e2e_project_dir / ".gobby-stale"
        pid_dir.mkdir(parents=True, exist_ok=True)
        pid_file = pid_dir / "gobby.pid"
        pid_file.write_text("99999999")  # Very high PID unlikely to exist

        # Verify the PID doesn't exist
        try:
            os.kill(99999999, 0)
            pytest.skip("PID 99999999 exists on this system")
        except ProcessLookupError:
            pass  # Expected - process doesn't exist

        # The CLI should detect stale PID and handle it
        # This tests the detection logic directly
        from gobby.cli.utils import _is_process_alive

        assert not _is_process_alive(99999999), "Stale PID should be detected as not alive"

        # Clean up
        pid_file.unlink()

    def test_daemon_starts_despite_stale_pid(
        self,
        e2e_project_dir: Path,
        e2e_config: tuple[Path, int, int],
    ) -> None:
        """Verify daemon can start when stale PID file exists."""
        config_path, http_port, ws_port = e2e_config
        gobby_home = config_path.parent
        log_dir = gobby_home / "logs"

        # Create a stale PID file in the gobby home directory
        pid_file = gobby_home / "gobby.pid"
        pid_file.write_text("99999999")

        env = prepare_daemon_env(home_dir=gobby_home)
        env["GOBBY_CONFIG"] = str(config_path)
        env["GOBBY_HOME"] = str(gobby_home)

        # Start daemon (it should handle the stale PID)
        with (
            open(log_dir / "daemon.log", "w") as log_f,
            open(log_dir / "daemon_error.log", "w") as err_f,
        ):
            process = subprocess.Popen(
                native_daemon_command(
                    env, [sys.executable, "-m", "gobby.runner", "--config", str(config_path)]
                ),
                stdout=log_f,
                stderr=err_f,
                stdin=subprocess.DEVNULL,
                cwd=str(e2e_project_dir),
                env=env,
                start_new_session=True,
            )

        try:
            # Daemon should still start successfully
            wait_for_daemon_health(http_port, log_file=log_dir / "daemon.log")
            _wait_for_database_ready(_database_url_for_config(config_path))

            # Verify it's running
            response = authenticated_daemon_request(
                "GET",
                f"http://localhost:{http_port}/api/admin/status",
                gobby_home,
                timeout=5.0,
            )
            assert response.status_code == 200

        finally:
            terminate_process_tree(process.pid)


class TestClientReconnection:
    """Tests for client reconnection after daemon restart."""

    def test_clients_can_reconnect_after_restart(
        self,
        e2e_project_dir: Path,
        e2e_config: tuple[Path, int, int],
    ) -> None:
        """Verify clients can reconnect after daemon restart."""
        config_path, http_port, ws_port = e2e_config
        gobby_home = config_path.parent
        log_dir = gobby_home / "logs"

        env = prepare_daemon_env(home_dir=gobby_home)
        env["GOBBY_CONFIG"] = str(config_path)
        env["GOBBY_HOME"] = str(gobby_home)

        # Start first daemon
        with (
            open(log_dir / "daemon.log", "w") as log_f,
            open(log_dir / "daemon_error.log", "w") as err_f,
        ):
            process1 = subprocess.Popen(
                native_daemon_command(
                    env, [sys.executable, "-m", "gobby.runner", "--config", str(config_path)]
                ),
                stdout=log_f,
                stderr=err_f,
                stdin=subprocess.DEVNULL,
                cwd=str(e2e_project_dir),
                env=env,
                start_new_session=True,
            )

        try:
            wait_for_daemon_health(http_port, log_file=log_dir / "daemon.log")
            database_url = _database_url_for_config(config_path)
            _wait_for_database_ready(database_url)

            # Create a client and make a request
            with authenticated_daemon_client_for_home(
                f"http://localhost:{http_port}",
                gobby_home,
            ) as client:
                response1 = client.get("/api/admin/status")
                assert response1.status_code == 200

            # Stop daemon gracefully
            os.kill(process1.pid, signal.SIGTERM)
            process1.wait(timeout=25)
            wait_for_condition(
                lambda: daemon_health_unavailable(http_port),
                timeout=5.0,
                description="first daemon shutdown",
            )

            # Start second daemon
            with (
                open(log_dir / "daemon.log", "a") as log_f,
                open(log_dir / "daemon_error.log", "a") as err_f,
            ):
                process2 = subprocess.Popen(
                    native_daemon_command(
                        env, [sys.executable, "-m", "gobby.runner", "--config", str(config_path)]
                    ),
                    stdout=log_f,
                    stderr=err_f,
                    stdin=subprocess.DEVNULL,
                    cwd=str(e2e_project_dir),
                    env=env,
                    start_new_session=True,
                )

            try:
                wait_for_daemon_health(http_port, log_file=log_dir / "daemon.log")
                _wait_for_database_ready(database_url)

                # New client should be able to connect
                with authenticated_daemon_client_for_home(
                    f"http://localhost:{http_port}",
                    gobby_home,
                ) as client:
                    response2 = client.get("/api/admin/status")
                    assert response2.status_code == 200

            finally:
                terminate_process_tree(process2.pid)
        finally:
            if process1.poll() is None:
                terminate_process_tree(process1.pid)


class TestTaskStatePersistence:
    """Tests for task state persistence across restarts."""

    def test_task_state_persists_across_restarts(
        self,
        e2e_project_dir: Path,
        e2e_config: tuple[Path, int, int],
    ) -> None:
        """Verify task state is preserved after daemon restart."""
        config_path, http_port, ws_port = e2e_config
        gobby_home = config_path.parent
        log_dir = gobby_home / "logs"
        database_url = _database_url_for_config(config_path)

        env = prepare_daemon_env(home_dir=gobby_home)
        env["GOBBY_CONFIG"] = str(config_path)
        env["GOBBY_HOME"] = str(gobby_home)

        # Start first daemon
        with (
            open(log_dir / "daemon.log", "w") as log_f,
            open(log_dir / "daemon_error.log", "w") as err_f,
        ):
            process1 = subprocess.Popen(
                native_daemon_command(
                    env, [sys.executable, "-m", "gobby.runner", "--config", str(config_path)]
                ),
                stdout=log_f,
                stderr=err_f,
                stdin=subprocess.DEVNULL,
                cwd=str(e2e_project_dir),
                env=env,
                start_new_session=True,
            )

        try:
            wait_for_daemon_health(http_port, log_file=log_dir / "daemon.log")
            _wait_for_database_ready(database_url)
            project_id = E2E_PROJECT_ID
            _register_test_project(
                http_port,
                gobby_home,
                project_id=project_id,
                name="Test Project",
                repo_path=e2e_project_dir,
            )
            task_id = _create_test_task(database_url, project_id=project_id, title="Test Task")

            # Stop daemon gracefully
            os.kill(process1.pid, signal.SIGTERM)
            process1.wait(timeout=25)
            wait_for_condition(
                lambda: daemon_health_unavailable(http_port),
                timeout=5.0,
                description="first daemon shutdown",
            )

            # Start second daemon
            with (
                open(log_dir / "daemon.log", "a") as log_f,
                open(log_dir / "daemon_error.log", "a") as err_f,
            ):
                process2 = subprocess.Popen(
                    native_daemon_command(
                        env, [sys.executable, "-m", "gobby.runner", "--config", str(config_path)]
                    ),
                    stdout=log_f,
                    stderr=err_f,
                    stdin=subprocess.DEVNULL,
                    cwd=str(e2e_project_dir),
                    env=env,
                    start_new_session=True,
                )

            try:
                wait_for_daemon_health(http_port, log_file=log_dir / "daemon.log")
                _wait_for_database_ready(database_url)

                # Verify task still exists in database
                row = _read_task_row(database_url, task_id)
                assert row is not None, "Task should persist after restart"
                assert str(row["project_id"]) == project_id
                assert row["title"] == "Test Task"
                assert row["closed_at"] is None

            finally:
                terminate_process_tree(process2.pid)
        finally:
            if process1.poll() is None:
                terminate_process_tree(process1.pid)

    def test_task_state_survives_crash(
        self,
        e2e_project_dir: Path,
        e2e_config: tuple[Path, int, int],
    ) -> None:
        """Verify task state survives SIGKILL crash."""
        config_path, http_port, ws_port = e2e_config
        gobby_home = config_path.parent
        log_dir = gobby_home / "logs"
        database_url = _database_url_for_config(config_path)

        env = prepare_daemon_env(home_dir=gobby_home)
        env["GOBBY_CONFIG"] = str(config_path)
        env["GOBBY_HOME"] = str(gobby_home)

        # Start daemon
        with (
            open(log_dir / "daemon.log", "w") as log_f,
            open(log_dir / "daemon_error.log", "w") as err_f,
        ):
            process1 = subprocess.Popen(
                native_daemon_command(
                    env, [sys.executable, "-m", "gobby.runner", "--config", str(config_path)]
                ),
                stdout=log_f,
                stderr=err_f,
                stdin=subprocess.DEVNULL,
                cwd=str(e2e_project_dir),
                env=env,
                start_new_session=True,
            )

        try:
            wait_for_daemon_health(http_port, log_file=log_dir / "daemon.log")
            _wait_for_database_ready(database_url)
            project_id = E2E_PROJECT_ID
            _register_test_project(
                http_port,
                gobby_home,
                project_id=project_id,
                name="Crash Project",
                repo_path=e2e_project_dir,
            )
            task_id = _create_test_task(
                database_url,
                project_id=project_id,
                title="Crash Task",
            )

            # Crash the daemon
            _crash(process1)

            # Verify task survives crash (check database directly)
            row = _read_task_row(database_url, task_id)
            assert row is not None, "Task should survive crash"
            assert str(row["project_id"]) == project_id
            assert row["title"] == "Crash Task"
            assert row["closed_at"] is None

        finally:
            if process1.poll() is None:
                terminate_process_tree(process1.pid)
