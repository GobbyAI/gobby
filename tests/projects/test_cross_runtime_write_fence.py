from __future__ import annotations

import asyncio
import json
import os
import subprocess
from collections.abc import AsyncIterator, Iterator
from contextlib import asynccontextmanager
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import urlsplit
from uuid import uuid4

import psycopg
import pytest

from gobby.config.postgres_pool import DEFAULT_POSTGRES_POOL_CONFIG
from gobby.projects.write_fence import ProjectWriteFence, ProjectWriteRejected
from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.fixtures.build_timeout import outside_test_timeout
from tests.fixtures.gdaemon_binary import CARGO_BUILD_TIMEOUT_SECONDS
from tests.fixtures.postgres import isolated_test_database

pytestmark = [pytest.mark.integration, pytest.mark.asyncio]
PROBE_TIMEOUT = DEFAULT_POSTGRES_POOL_CONFIG.acquire_timeout_seconds
PROBE_TEST = "project_fence::python_probe_gate"


@pytest.fixture
def fence_database(postgres_database_url: str) -> Iterator[tuple[PostgresHubDatabase, str, str]]:
    project_id = str(uuid4())
    with isolated_test_database(postgres_database_url) as url:
        with psycopg.connect(url, autocommit=True) as connection:
            connection.execute("CREATE TABLE projects (id uuid PRIMARY KEY, deleted_at timestamptz)")
            connection.execute("GRANT SELECT ON projects TO gobby_daemon_runtime")
            connection.execute("INSERT INTO projects (id) VALUES (%s)", (project_id,))
        database = PostgresHubDatabase(url)
        database.open()
        try:
            yield database, url, project_id
        finally:
            database.close()


@pytest.fixture(scope="session")
def native_probe() -> Path:
    root = Path(__file__).resolve().parents[2]
    with outside_test_timeout():
        result = subprocess.run(
            [
                "cargo",
                "test",
                "--locked",
                "--no-run",
                "--message-format=json",
                "-p",
                "gobby-core",
                "--features",
                "postgres-pool",
                "--test",
                "suite",
            ],
            cwd=root / "crates",
            capture_output=True,
            text=True,
            check=True,
            timeout=CARGO_BUILD_TIMEOUT_SECONDS,
        )
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") == "compiler-artifact" and message["target"]["name"] == "suite":
            executable = message.get("executable")
            if isinstance(executable, str):
                return Path(executable)
    pytest.fail("Cargo did not produce the native fence integration test binary")


@asynccontextmanager
async def run_native(binary: Path, url: str, project_id: str, mode: str) -> AsyncIterator[bool]:
    process = await asyncio.create_subprocess_exec(
        str(binary),
        "--exact",
        PROBE_TEST,
        "--nocapture",
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.STDOUT,
        env={
            **os.environ,
            "GOBBY_FENCE_TEST_DSN": url,
            "GOBBY_FENCE_TEST_DATABASE": urlsplit(url).path.removeprefix("/"),
            "GOBBY_FENCE_TEST_PROJECT": project_id,
            "GOBBY_FENCE_TEST_MODE": mode,
        },
    )
    try:
        stream = process.stdout
        assert stream is not None
        async with asyncio.timeout(PROBE_TIMEOUT):
            while line := await stream.readline():
                if line.strip() in (b"project fence admitted", b"project fence refused"):
                    break
            else:
                pytest.fail("the native fence probe exited without an admission result")
        yield line.strip() == b"project fence admitted"
    finally:
        try:
            await asyncio.wait_for(process.communicate(b"\n"), timeout=PROBE_TIMEOUT)
        except TimeoutError:
            process.kill()
            await process.wait()
            raise
    assert process.returncode == 0


async def test_both_runtimes_share_exclusion(
    fence_database: tuple[PostgresHubDatabase, str, str], native_probe: Path
) -> None:
    database, url, project_id = fence_database
    fence = ProjectWriteFence(lambda _: SimpleNamespace(deleted_at=None), database=database)

    async with fence.exclusive(project_id, timeout=PROBE_TIMEOUT):
        async with run_native(native_probe, url, project_id, "writer") as native_admitted:
            pass
    async with run_native(native_probe, url, project_id, "exclusive") as exclusive_admitted:
        assert exclusive_admitted, "the native purge did not hold exclusive admission"
        try:
            async with fence.writer(project_id):
                python_admitted = True
        except ProjectWriteRejected:
            python_admitted = False

    assert (native_admitted, python_admitted) == (False, False), (
        "a project writer entered while the other runtime held exclusive admission"
    )


async def test_small_pool_progress_is_bounded(
    fence_database: tuple[PostgresHubDatabase, str, str],
) -> None:
    database, _, project_id = fence_database
    fence = ProjectWriteFence(lambda _: SimpleNamespace(deleted_at=None), database=database)
    assert database.pool_stats()["pool_size"] == 2

    async with fence.global_writer(), fence.writer(project_id):
        row = await asyncio.to_thread(database.fetchone, "SELECT 1 AS ready")
        available = database.pool_stats()["pool_available"]

    assert (row, available) == ({"ready": 1}, 1), (
        "nested writers must hold exactly one slot and leave one ordinary query slot available"
    )
