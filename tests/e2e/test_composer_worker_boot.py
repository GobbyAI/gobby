"""Exercise the instrumented composer worker without starting a provider."""

from __future__ import annotations

import asyncio
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

from tests._timing import wait_for_async_condition
from tests.e2e.composer_proof import sealed_environment
from tests.e2e.composer_proof_cleanup import quiesce_proof
from tests.e2e.conftest import (
    native_daemon_command,
    prepare_daemon_env,
    terminate_process_tree,
    wait_for_daemon_health,
)
from tests.e2e.test_composer_live_proof import _GRANT


@pytest.mark.e2e
async def test_composer_worker_boots_under_gdaemon_with_trace_control(
    e2e_config: tuple[Path, int, int],
    e2e_project_dir: Path,
) -> None:
    config, http_port, _ws_port = e2e_config
    prepared = prepare_daemon_env(home_dir=config.parent)
    env = sealed_environment(
        prepared, home=config.parent, native_bin=Path(prepared["GOBBY_NATIVE_BIN_DIR"])
    )
    for name in (
        "GOBBY_E2E_OWNER_PID",
        "GOBBY_E2E_OWNER_CREATE_TIME",
        "GOBBY_E2E_RUN_ID",
        "GOBBY_E2E_EXTERNAL_WRITE_ROOT",
        "GOBBY_E2E_EXTERNAL_WRITE_LOG",
    ):
        if name in prepared:
            env[name] = prepared[name]
    (config.parent / "tmp").mkdir(mode=0o700, exist_ok=True)
    env.update(
        GOBBY_CONFIG=str(config),
        GOBBY_HOME=str(config.parent),
        GOBBY_E2E_ISOLATED_HOME=str(config.parent),
        GOBBY_ALLOW_WORKTREE_DAEMON="1",
        HTTP_PROXY="http://127.0.0.1:1",
        HTTPS_PROXY="http://127.0.0.1:1",
        ALL_PROXY="http://127.0.0.1:1",
        NO_PROXY="127.0.0.1,localhost,::1",
    )
    checkout = Path(__file__).resolve().parents[2]
    env["PYTHONPATH"] = os.pathsep.join((str(checkout / "src"), str(checkout)))
    log = config.parent / "logs" / "composer-worker-boot.log"

    with tempfile.TemporaryDirectory(prefix="cp") as root:
        root_path = Path(root)
        env["GOBBY_COMPOSER_PROOF_SOCKET"] = str(root_path / "trace.sock")
        backend_argv = [sys.executable, "-m", "tests.e2e.composer_proof_runner"]
        command = native_daemon_command(env, backend_argv)
        assert json.loads(env["GOBBY_BACKEND_COMMAND"]) == backend_argv
        denied = await asyncio.to_thread(
            subprocess.run,
            backend_argv,
            cwd=e2e_project_dir,
            env=env,
            capture_output=True,
            text=True,
            timeout=20,
            check=False,
        )
        assert denied.returncode != 0
        assert "isolated execution grant required" in denied.stderr

        env["GOBBY_COMPOSER_PROOF_EXECUTION"] = _GRANT
        with log.open("wb") as output:
            process = subprocess.Popen(
                command,
                cwd=e2e_project_dir,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=output,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        try:
            await asyncio.to_thread(
                wait_for_daemon_health, http_port, log_file=log, process=process
            )
            # The instrumented worker installs a cleanup control on its wake dispatcher.
            control = root_path / "cleanup.sock"
            await wait_for_async_condition(
                control.is_socket, timeout=10, description="composer worker trace control"
            )
            async with asyncio.timeout(10):
                reader, writer = await asyncio.open_unix_connection(control)
                try:
                    writer.write(b'{"surfaces":{}}\n')
                    await writer.drain()
                    assert json.loads(await reader.readline()) == {"quiesced": False}
                finally:
                    writer.close()
                    await writer.wait_closed()
                await quiesce_proof(control, [])
        finally:
            if process.poll() is None:
                await asyncio.to_thread(terminate_process_tree, process.pid)
            await asyncio.to_thread(process.wait, 10)
