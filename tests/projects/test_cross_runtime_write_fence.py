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
from psycopg_pool import PoolClosed

from gobby.config.postgres_pool import DEFAULT_POSTGRES_POOL_CONFIG
from gobby.projects.write_fence import ProjectWriteFence, ProjectWriteRejected
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.hub.write_fence import StaleDeploymentAuthority, WriteFence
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
            connection.execute(
                "CREATE TABLE projects (id uuid PRIMARY KEY, deleted_at timestamptz)"
            )
            connection.execute("GRANT SELECT ON projects TO gobby_daemon_runtime")
            connection.execute("INSERT INTO projects (id) VALUES (%s)", (project_id,))
        database = PostgresHubDatabase(url, runtime_role="gobby_daemon_runtime")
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


async def test_cancelled_purge_releases_global_gate_while_project_writer_is_live(
    fence_database: tuple[PostgresHubDatabase, str, str],
) -> None:
    database, url, project_id = fence_database
    fence = ProjectWriteFence(lambda _: SimpleNamespace(deleted_at=None), database=database)
    project_key = f"gobby:project-write-fence:v1:project:{project_id}"
    global_key = "gobby:project-write-fence:v1:global"
    async with await psycopg.AsyncConnection.connect(url, autocommit=True) as holder:
        await holder.execute(
            "SELECT pg_advisory_lock_shared(hashtextextended(%s, 0))", (project_key,)
        )

        async def purge() -> None:
            # Keep the statement deadline beyond the cancellation recovery probe.
            async with fence.exclusive(project_id, timeout=PROBE_TIMEOUT * 2):
                pytest.fail("purge entered while the other project writer was active")

        async with asyncio.TaskGroup() as group:
            task = group.create_task(purge())
            async with asyncio.timeout(PROBE_TIMEOUT):
                while True:
                    cursor = await holder.execute(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks "
                        "WHERE locktype = 'advisory' AND NOT granted "
                        "AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))"
                    )
                    if await cursor.fetchone() == (True,):
                        break
            cursor = await holder.execute(
                "SELECT pg_try_advisory_lock_shared(hashtextextended(%s, 0))", (global_key,)
            )
            assert await cursor.fetchone() == (False,), "purge must take the global gate first"
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await asyncio.wait_for(asyncio.shield(task), timeout=PROBE_TIMEOUT)

        async with asyncio.timeout(PROBE_TIMEOUT):
            while True:
                cursor = await holder.execute(
                    "SELECT pg_try_advisory_lock_shared(hashtextextended(%s, 0))", (global_key,)
                )
                if await cursor.fetchone() == (True,):
                    break
        await holder.execute(
            "SELECT pg_advisory_unlock_shared(hashtextextended(%s, 0))", (global_key,)
        )
        async with fence.global_writer():
            assert await asyncio.to_thread(database.fetchone, "SELECT 1 AS ready") == {"ready": 1}


async def _wait_for_fence_queue(database: PostgresHubDatabase) -> None:
    async with asyncio.timeout(PROBE_TIMEOUT):
        while not database._fence_waiters:
            await asyncio.sleep(0)


async def test_resize_keeps_an_ordinary_slot_while_fence_admissions_queue(
    fence_database: tuple[PostgresHubDatabase, str, str],
) -> None:
    database, _, project_id = fence_database
    fence = ProjectWriteFence(lambda _: SimpleNamespace(deleted_at=None), database=database)

    async def admit_writer() -> None:
        async with fence.writer(project_id):
            assert await asyncio.to_thread(database.fetchone, "SELECT 1 AS ready") == {"ready": 1}

    async with asyncio.timeout(PROBE_TIMEOUT), asyncio.TaskGroup() as tasks:
        async with fence.writer(project_id):
            queued = tasks.create_task(admit_writer())
            await _wait_for_fence_queue(database)
            resize = tasks.create_task(asyncio.to_thread(database.resize_pool, 3))
            while not database._fence_resizes:
                await asyncio.sleep(0)
            assert await asyncio.to_thread(database.fetchone, "SELECT 1 AS ready") == {"ready": 1}
            assert not queued.done()
            assert not resize.done()
        await resize
        await queued
    assert database.pool_stats()["pool_max"] == 3
    async with fence.exclusive(project_id, timeout=PROBE_TIMEOUT):
        assert await asyncio.to_thread(database.fetchone, "SELECT 1 AS ready") == {"ready": 1}


async def test_close_wakes_queued_writer_and_discards_the_held_session(
    fence_database: tuple[PostgresHubDatabase, str, str],
) -> None:
    database, url, project_id = fence_database
    fence = ProjectWriteFence(lambda _: SimpleNamespace(deleted_at=None), database=database)

    async def admit_writer() -> None:
        with pytest.raises(PoolClosed):
            async with fence.writer(project_id):
                pytest.fail("a queued writer was admitted after pool close")

    async with asyncio.timeout(PROBE_TIMEOUT), asyncio.TaskGroup() as tasks:
        async with fence.writer(project_id):
            queued = tasks.create_task(admit_writer())
            await _wait_for_fence_queue(database)
            await asyncio.to_thread(database.close)
            await queued
    replacement = PostgresHubDatabase(url, runtime_role="gobby_daemon_runtime")
    try:
        next_fence = ProjectWriteFence(lambda _: None, database=replacement)
        async with next_fence.exclusive(project_id, timeout=PROBE_TIMEOUT):
            assert await asyncio.to_thread(replacement.fetchone, "SELECT 1 AS ready") == {
                "ready": 1
            }
    finally:
        await asyncio.to_thread(replacement.close)


async def test_predecessor_cannot_reenter_a_held_writer_lease(
    fence_database: tuple[PostgresHubDatabase, str, str],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    database, url, project_id = fence_database
    token = uuid4().hex
    async with await psycopg.AsyncConnection.connect(url, autocommit=True) as control:
        await control.execute(
            "CREATE TABLE deployment_runtime (deployment_token text PRIMARY KEY, fencing_epoch bigint)"
        )
        await control.execute("GRANT SELECT ON deployment_runtime TO gobby_daemon_runtime")
        await control.execute("INSERT INTO deployment_runtime VALUES (%s, 1)", (token,))
        monkeypatch.setattr(database, "_write_fence", WriteFence(epoch=1, deployment_token=token))
        fence = ProjectWriteFence(lambda _: None, database=database)
        replacement = PostgresHubDatabase(url, runtime_role="gobby_daemon_runtime")
        monkeypatch.setattr(
            replacement, "_write_fence", WriteFence(epoch=2, deployment_token=token)
        )
        try:
            async with fence.writer(project_id):
                await control.execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = %s",
                    (token,),
                )
                with pytest.raises(StaleDeploymentAuthority):
                    async with fence.writer(project_id):
                        pytest.fail("the predecessor reentered a held writer lease")
                assert await asyncio.to_thread(replacement.fetchone, "SELECT 1 AS ready") == {
                    "ready": 1
                }
            with pytest.raises(StaleDeploymentAuthority):
                async with fence.exclusive(project_id, timeout=PROBE_TIMEOUT):
                    pytest.fail("the predecessor acquired a fresh exclusive writer lease")
            next_fence = ProjectWriteFence(lambda _: None, database=replacement)
            async with next_fence.exclusive(project_id, timeout=PROBE_TIMEOUT):
                assert await asyncio.to_thread(replacement.fetchone, "SELECT 1 AS ready") == {
                    "ready": 1
                }
        finally:
            await asyncio.to_thread(replacement.close)


async def _wait_for_advisory_wait(
    observer: psycopg.AsyncConnection[tuple[object, ...]], pid: int | None = None
) -> None:
    async with asyncio.timeout(PROBE_TIMEOUT):
        while True:
            cursor = await observer.execute(
                "SELECT EXISTS (SELECT 1 FROM pg_locks "
                "WHERE locktype = 'advisory' AND NOT granted "
                "AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) "
                "AND (%s::int IS NULL OR pid = %s))",
                (pid, pid),
            )
            if await cursor.fetchone() == (True,):
                return


async def test_rotation_can_pass_a_purge_waiting_for_an_armed_writer(
    fence_database: tuple[PostgresHubDatabase, str, str],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    database, url, project_id = fence_database
    await asyncio.to_thread(database.resize_pool, 3)
    epoch = WriteFence(epoch=1, deployment_token=uuid4().hex)
    monkeypatch.setattr(database, "_write_fence", epoch)
    fence = ProjectWriteFence(lambda _: None, database=database)

    async with (
        await psycopg.AsyncConnection.connect(url, autocommit=True) as observer,
        await psycopg.AsyncConnection.connect(url, autocommit=True) as rotation_connection,
    ):
        await observer.execute(
            "CREATE TABLE deployment_runtime (deployment_token text PRIMARY KEY, fencing_epoch bigint)"
        )
        await observer.execute("GRANT SELECT ON deployment_runtime TO gobby_daemon_runtime")
        await observer.execute(
            "INSERT INTO deployment_runtime VALUES (%s, 1)", (epoch.deployment_token,)
        )
        await observer.execute("SELECT pg_advisory_lock_shared(%s)", (epoch.key,))

        async def purge() -> None:
            with pytest.raises(StaleDeploymentAuthority):
                async with fence.exclusive(project_id, timeout=PROBE_TIMEOUT * 4):
                    pytest.fail("the predecessor purge acquired publication authority")

        async def rotate() -> None:
            async with rotation_connection.transaction():
                await rotation_connection.execute("SELECT pg_advisory_xact_lock(%s)", (epoch.key,))
                await rotation_connection.execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = %s",
                    (epoch.deployment_token,),
                )

        async with asyncio.TaskGroup() as tasks:
            async with fence.writer(project_id):
                tasks.create_task(purge())
                await _wait_for_advisory_wait(observer)
                rotation = tasks.create_task(rotate())
                await _wait_for_advisory_wait(observer, rotation_connection.info.backend_pid)
                await observer.execute("SELECT pg_advisory_unlock_shared(%s)", (epoch.key,))
                done, _ = await asyncio.wait({rotation}, timeout=PROBE_TIMEOUT)
                assert rotation in done, "purge blocked deployment rotation while draining a writer"
                await rotation
                with pytest.raises(StaleDeploymentAuthority):
                    await asyncio.to_thread(database.fetchone, "SELECT 1 AS ready")
