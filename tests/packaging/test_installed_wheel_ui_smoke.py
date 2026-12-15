"""Opt-in smoke test for serving packaged UI assets from an installed wheel."""

from __future__ import annotations

import json
import logging
import os
import secrets
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any
from uuid import uuid4
from zipfile import ZipFile

import pytest

from gobby.utils.native_bin import native_bin_name
from tests.fixtures.gdaemon_binary import stable_checkout_gdaemon

# Evaluated before fixture setup, unlike a skip inside the test body: the shared
# Postgres fixtures migrate a worker schema through gdaemon, so an opted-out run
# must not reach them at all.
pytestmark = [
    pytest.mark.integration,
    pytest.mark.skipif(
        os.environ.get("GOBBY_RUN_WHEEL_UI_SMOKE") != "1",
        reason="set GOBBY_RUN_WHEEL_UI_SMOKE=1 to run installed-wheel UI smoke",
    ),
]
logger = logging.getLogger(__name__)


def _resolve_wheel_path() -> Path:
    configured = os.environ.get("GOBBY_WHEEL_PATH")
    if configured:
        wheel = Path(configured)
    else:
        wheels = sorted(Path("dist").glob("gobby-*.whl"))
        if not wheels:
            pytest.fail("GOBBY_WHEEL_PATH was not set and dist/gobby-*.whl was not found")
        wheel = max(wheels, key=lambda path: path.stat().st_mtime)
    if not wheel.exists():
        pytest.fail(f"Wheel does not exist: {wheel}")
    return wheel.resolve()


def _postgres_url_for_schema(database_url: str, schema: str) -> str:
    separator = "&" if "?" in database_url else "?"
    return f"{database_url}{separator}options=-csearch_path%3D{schema}"


def _seed_runtime_state(postgres_db: Any, gobby_home: Path) -> None:
    """Seed config and authority for this contained backend's isolated deployment."""
    from gobby.deployment import deployment_token
    from gobby.storage.config_mutations import ConfigMutations, ConfigPatch

    postgres_db.execute(
        "INSERT INTO deployment_runtime "
        "(deployment_token, fencing_epoch, grant_signing_secret) VALUES (%s, %s, %s)",
        (deployment_token(gobby_home), 1, secrets.token_hex(32)),
    )
    mutations = ConfigMutations(postgres_db)
    mutations.patch_internal(
        expected_revision=mutations.repository.current_revision(),
        patch=ConfigPatch(
            values={
                "test_mode": True,
                "ui.enabled": True,
                "ui.mode": "production",
                "code_index.enabled": False,
            }
        ),
        source="wheel-ui-smoke",
    )


def _venv_python(venv: Path) -> Path:
    if sys.platform == "win32":
        return venv / "Scripts" / "python.exe"
    return venv / "bin" / "python"


def _allocate_distinct_high_ports() -> tuple[int, int]:
    # The native front door uses public ports and binds its worker at public + 100.
    for _ in range(100):
        http_port, ws_port = (49_152 + secrets.randbelow(60_000 - 49_152) for _ in range(2))
        ports = (http_port, ws_port, http_port + 100, ws_port + 100)
        if len(set(ports)) != len(ports):
            continue
        try:
            with (
                socket.socket(socket.AF_INET, socket.SOCK_STREAM) as http,
                socket.socket(socket.AF_INET, socket.SOCK_STREAM) as ws,
                socket.socket(socket.AF_INET, socket.SOCK_STREAM) as worker_http,
                socket.socket(socket.AF_INET, socket.SOCK_STREAM) as worker_ws,
            ):
                for sock, port in zip((http, ws, worker_http, worker_ws), ports, strict=True):
                    sock.bind(("127.0.0.1", port))
                return http_port, ws_port
        except OSError as exc:
            logger.debug("Failed to bind candidate smoke-test ports %s: %s", ports, exc)
    raise RuntimeError("could not allocate public and worker smoke-test ports after 100 attempts")


def _write_config(
    config_path: Path,
    database_url: str,
    files_home: Path,
    http_port: int,
    ws_port: int,
) -> None:
    config_path.write_text(
        "\n".join(
            [
                f'database_url: "{database_url}"',
                # A local bootstrap owns its datastores and must name their files root.
                f'files_home: "{files_home}"',
                f"daemon_port: {http_port}",
                "test_mode: true",
                'bind_host: "127.0.0.1"',
                "front_door:",
                "  enabled: true",
                f"websocket_port: {ws_port}",
                "ui_port: 60889",
                "websocket:",
                f"  port: {ws_port}",
                "ui:",
                "  enabled: true",
                "  mode: production",
                "databases:",
                "  qdrant:",
                "    url: null",
                "  neo4j:",
                "    url: null",
                "embeddings:",
                "  api_base: null",
                "memory:",
                '  backend: "null"',
                "memory_backup:",
                "  enabled: false",
                "message_tracking:",
                "  enabled: false",
                "code_index:",
                "  enabled: false",
                "cron:",
                "  enabled: false",
                "",
            ]
        )
    )
    config_path.chmod(0o600)


def _wait_for_index(http_port: int, process: subprocess.Popen[bytes], log_path: Path) -> str:
    deadline = time.monotonic() + 60
    url = f"http://127.0.0.1:{http_port}/"
    last_error = ""
    while time.monotonic() < deadline:
        if process.poll() is not None:
            pytest.fail(f"gdaemon exited early with {process.returncode}\n{log_path.read_text()}")
        try:
            with urllib.request.urlopen(url, timeout=1.0) as response:  # nosec B310
                body: str = response.read().decode("utf-8", errors="replace")
            if "<html" in body.lower():
                return body
            last_error = f"root response did not look like HTML: {body[:200]!r}"
        except (TimeoutError, urllib.error.URLError) as exc:
            last_error = str(exc)
        time.sleep(0.5)
    pytest.fail(f"timed out waiting for {url}: {last_error}\n{log_path.read_text()}")


def test_installed_wheel_serves_packaged_index_html(
    tmp_path: Path,
    postgres_database_url: str,
    postgres_schema: str,
    postgres_db: Any,
) -> None:
    """Install a built wheel in an isolated venv and assert it serves packaged index.html.

    The daemon only verifies the schema it is handed, so the migrated, user-seeded
    worker schema from the shared Postgres fixtures stands in for a ``gobby install``.
    """
    wheel = _resolve_wheel_path()
    checkout = Path(__file__).resolve().parents[2]
    database_url = _postgres_url_for_schema(postgres_database_url, postgres_schema)

    venv = tmp_path / "venv"
    subprocess.run(["uv", "venv", "--python", sys.executable, str(venv)], check=True, timeout=120)
    python = _venv_python(venv)
    subprocess.run(
        [
            "uv",
            "pip",
            "install",
            "--project",
            str(checkout),
            "--python",
            str(python),
            str(wheel),
        ],
        check=True,
        timeout=300,
    )

    home = tmp_path / "home"
    gobby_home = home / ".gobby"
    gobby_home.mkdir(parents=True)
    (gobby_home / "machine_id").write_text(str(uuid4()))
    _seed_runtime_state(postgres_db, gobby_home)
    config_path = gobby_home / "bootstrap.yaml"
    files_home = tmp_path / "files"
    files_home.mkdir()
    http_port, ws_port = _allocate_distinct_high_ports()
    _write_config(config_path, database_url, files_home, http_port, ws_port)

    env = os.environ.copy()
    env.pop("GOBBY_DATABASE_PATH", None)
    env.pop("PYTHONPATH", None)
    env.update(
        {
            "HOME": str(home),
            "GOBBY_HOME": str(gobby_home),
            "GOBBY_E2E_ISOLATED_HOME": str(gobby_home),
            "GOBBY_CONFIG": str(config_path),
            "GOBBY_LOGGING_DIR": str(tmp_path / "logs"),
            "GOBBY_BACKEND_COMMAND": json.dumps(
                [str(python), "-m", "gobby.runner", "--config", str(config_path)]
            ),
        }
    )
    gdaemon = stable_checkout_gdaemon(checkout, os.environ, native_bin_name("gdaemon"))

    log_path = tmp_path / "daemon.log"
    with log_path.open("w") as log_file:
        process = subprocess.Popen(
            [str(gdaemon), "serve"],
            cwd=tmp_path,
            env=env,
            stdout=log_file,
            stderr=subprocess.STDOUT,
        )
        try:
            body = _wait_for_index(http_port, process, log_path)
        finally:
            process.terminate()
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=15)

    with ZipFile(wheel) as archive:
        assert body == archive.read("gobby/ui/web/dist/index.html").decode("utf-8")
