"""Drain fence for project-scoped derived-state writers."""

from __future__ import annotations

import asyncio
import logging
import math
from collections import Counter
from collections.abc import AsyncIterator, Callable
from contextlib import AsyncExitStack, asynccontextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from functools import partial
from typing import TYPE_CHECKING, Any, cast
from uuid import UUID

import psycopg
from psycopg.errors import QueryCanceled
from psycopg_pool import PoolTimeout

from gobby.storage.hub import write_fence as runtime_fence
from gobby.storage.hub.postgres_pool import _await_task_completion

if TYPE_CHECKING:
    from gobby.storage.hub.postgres import PostgresHubDatabase

logger = logging.getLogger(__name__)
_GLOBAL_KEY = "gobby:project-write-fence:v1:global"
_PROJECT_PREFIX = "gobby:project-write-fence:v1:project:"


@dataclass(frozen=True, slots=True)
class _PostgresAdmission:
    database: PostgresHubDatabase
    task: asyncio.Task[Any]
    connection: psycopg.Connection[Any]
    key: str
    exclusive: bool = False


_ADMISSIONS: ContextVar[tuple[_PostgresAdmission, ...]] = ContextVar(
    "project_write_admissions", default=()
)


class ProjectWriteRejected(RuntimeError):
    """Raised when a project-scoped write cannot be admitted."""


class ProjectWriteDrainTimeout(TimeoutError):
    """Raised when purge cannot drain admitted writers before its bound."""


class ProjectWriteFence:
    """Coordinate ordinary writers with exclusive project purge barriers."""

    def __init__(
        self,
        project_lookup: Callable[[str], Any | None],
        *,
        database: PostgresHubDatabase | None = None,
    ) -> None:
        self._project_lookup = project_lookup
        self._database = database
        self._condition = asyncio.Condition()
        self._writers: Counter[str] = Counter()
        self._global_writers = 0
        self._exclusive: set[str] = set()
        self._task_writers: dict[asyncio.Task[Any], Counter[str]] = {}
        self._task_global_writers: Counter[asyncio.Task[Any]] = Counter()

    @asynccontextmanager
    async def writer(self, project_id: str) -> AsyncIterator[None]:
        if self._database is not None:
            async with self._postgres_writer(self._database, _project_uuid(project_id)):
                yield
            return
        task = asyncio.current_task()
        if task is None:
            raise RuntimeError("Project writer admission requires an asyncio task")

        project = self._project_lookup(project_id)
        admitted_by_global = False
        async with self._condition:
            task_writers = self._task_writers.get(task)
            admitted_by_global = self._task_global_writers[task] > 0
            if admitted_by_global:
                pass
            elif task_writers is not None and task_writers[project_id] > 0:
                task_writers[project_id] += 1
            else:
                if project_id in self._exclusive:
                    raise ProjectWriteRejected(f"Project {project_id} is being purged")
                if project is None or project.deleted_at is not None:
                    raise ProjectWriteRejected(f"Project {project_id} is absent or deleted")
                if task_writers is None:
                    task_writers = Counter()
                    self._task_writers[task] = task_writers
                self._writers[project_id] += 1
                task_writers[project_id] = 1
        try:
            yield
        finally:
            if not admitted_by_global:
                async with self._condition:
                    task_writers = self._task_writers[task]
                    task_writers[project_id] -= 1
                    if task_writers[project_id] == 0:
                        del task_writers[project_id]
                        self._writers[project_id] -= 1
                        if self._writers[project_id] == 0:
                            del self._writers[project_id]
                        self._condition.notify_all()
                    if not task_writers:
                        del self._task_writers[task]

    @asynccontextmanager
    async def global_writer(self) -> AsyncIterator[None]:
        if self._database is not None:
            async with self._postgres_writer(self._database, None):
                yield
            return
        task = asyncio.current_task()
        if task is None:
            raise RuntimeError("Global writer admission requires an asyncio task")

        async with self._condition:
            if self._task_global_writers[task] > 0:
                self._task_global_writers[task] += 1
            else:
                if self._exclusive:
                    raise ProjectWriteRejected("A project purge is in progress")
                self._global_writers += 1
                self._task_global_writers[task] = 1
        try:
            yield
        finally:
            async with self._condition:
                self._task_global_writers[task] -= 1
                if self._task_global_writers[task] == 0:
                    del self._task_global_writers[task]
                    self._global_writers -= 1
                    self._condition.notify_all()

    @asynccontextmanager
    async def exclusive(self, project_id: str, *, timeout: float) -> AsyncIterator[None]:
        if self._database is not None:
            async with self._postgres_exclusive(self._database, _project_uuid(project_id), timeout):
                yield
            return
        async with self._condition:
            if project_id in self._exclusive:
                raise ProjectWriteRejected(f"Project {project_id} already has an exclusive owner")
            self._exclusive.add(project_id)
            self._condition.notify_all()
            try:
                await asyncio.wait_for(self._wait_until_drained(project_id), timeout=timeout)
            except TimeoutError as exc:
                self._exclusive.discard(project_id)
                self._condition.notify_all()
                raise ProjectWriteDrainTimeout(
                    f"Timed out draining derived writers for project {project_id}"
                ) from exc
            except BaseException:
                self._exclusive.discard(project_id)
                self._condition.notify_all()
                raise
        try:
            yield
        finally:
            async with self._condition:
                self._exclusive.discard(project_id)
                self._condition.notify_all()

    async def _wait_until_drained(self, project_id: str) -> None:
        while self._writers.get(project_id, 0) or self._global_writers:
            await self._condition.wait()

    @asynccontextmanager
    async def _postgres_writer(
        self, database: PostgresHubDatabase, project_id: UUID | None
    ) -> AsyncIterator[None]:
        task = _current_task()
        key = _GLOBAL_KEY if project_id is None else f"{_PROJECT_PREFIX}{project_id}"
        admissions = _ADMISSIONS.get()
        existing = None
        for admission in reversed(admissions):
            if admission.task is not task or admission.database is not database:
                continue
            if admission.exclusive:
                raise ProjectWriteRejected("A project purge is in progress")
            if admission.key in (_GLOBAL_KEY, key):
                if database.write_fence is not None:
                    _, cancellation = await _thread_result(
                        partial(_check_epoch, admission.connection, database)
                    )
                    if cancellation is not None:
                        raise cancellation
                yield
                return
            existing = admission.connection

        if (project_id is None and self._exclusive) or str(project_id) in self._exclusive:
            raise ProjectWriteRejected("A project purge is in progress")

        async with AsyncExitStack() as stack:
            if existing is None:
                connection = await stack.enter_async_context(database.project_fence_session())
                await _set_statement_timeout(connection, database.project_fence_query_timeout)
            else:
                connection = existing

            acquired, cancellation = await _thread_result(
                lambda: _query_bool(
                    connection,
                    database,
                    "SELECT pg_try_advisory_lock_shared(hashtextextended(%s, 0)) AS result",
                    (key,),
                )
            )
            if acquired and existing is not None:
                stack.push_async_callback(_release_nested_lock, connection, key)
            if cancellation is not None:
                raise cancellation
            if not acquired:
                raise ProjectWriteRejected("A project purge is in progress")

            if project_id is not None:
                live, cancellation = await _thread_result(
                    lambda: _query_bool(
                        connection,
                        database,
                        "SELECT EXISTS (SELECT 1 FROM projects WHERE id = %s "
                        "AND deleted_at IS NULL) AS result",
                        (project_id,),
                    )
                )
                if cancellation is not None:
                    raise cancellation
                if not live:
                    raise ProjectWriteRejected(f"Project {project_id} is absent or deleted")

            token = _ADMISSIONS.set(
                (*admissions, _PostgresAdmission(database, task, connection, key))
            )
            try:
                yield
            finally:
                _ADMISSIONS.reset(token)

    @asynccontextmanager
    async def _postgres_exclusive(
        self, database: PostgresHubDatabase, project_id: UUID, timeout: float
    ) -> AsyncIterator[None]:
        task = _current_task()
        project = str(project_id)
        admissions = _ADMISSIONS.get()
        if project in self._exclusive or any(
            admission.task is task and admission.database is database for admission in admissions
        ):
            raise ProjectWriteRejected(f"Project {project} already has an advisory lock owner")
        self._exclusive.add(project)
        key = f"{_PROJECT_PREFIX}{project}"
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        try:
            async with AsyncExitStack() as stack:
                try:
                    async with asyncio.timeout_at(deadline):
                        connection = await stack.enter_async_context(
                            database.project_fence_session()
                        )
                        await _set_statement_timeout(connection, deadline - loop.time())
                        await _acquire_exclusive(connection, database, key, deadline=deadline)
                except (TimeoutError, PoolTimeout, QueryCanceled) as exc:
                    raise ProjectWriteDrainTimeout(
                        f"Timed out draining derived writers for project {project}"
                    ) from exc
                token = _ADMISSIONS.set(
                    (
                        *admissions,
                        _PostgresAdmission(database, task, connection, key, exclusive=True),
                    )
                )
                try:
                    yield
                finally:
                    _ADMISSIONS.reset(token)
        finally:
            self._exclusive.remove(project)


def _current_task() -> asyncio.Task[Any]:
    task = asyncio.current_task()
    if task is None:
        raise RuntimeError("Project writer admission requires an asyncio task")
    return task


def _project_uuid(project_id: str) -> UUID:
    try:
        return UUID(project_id)
    except ValueError as exc:
        raise ProjectWriteRejected(f"Project {project_id} is absent or deleted") from exc


def _query_bool(
    connection: psycopg.Connection[Any],
    database: PostgresHubDatabase,
    query: str,
    params: tuple[object, ...],
) -> bool:
    # Guard the admission statement. The writer's work uses its own fenced
    # transactions, so an idle lease doesn't hold the deployment lock.
    with runtime_fence.guarded(connection, database.write_fence):
        row = connection.execute(query, params).fetchone()
    return row is not None and row["result"] is True


def _check_epoch(connection: psycopg.Connection[Any], database: PostgresHubDatabase) -> None:
    with runtime_fence.guarded(connection, database.write_fence):
        pass


async def _thread_result[T](operation: Callable[[], T]) -> tuple[T, asyncio.CancelledError | None]:
    result, cancellation = await _await_task_completion(
        asyncio.create_task(asyncio.to_thread(operation))
    )
    return cast(T, result), cancellation


def _configure_statement_timeout(connection: psycopg.Connection[Any], timeout: float) -> None:
    # PostgreSQL's setting takes positive whole milliseconds within its signed int range.
    timeout_ms = str(max(1, math.ceil(min(timeout, (2**31 - 1) / 1000) * 1000)))
    connection.execute("SELECT set_config('statement_timeout', %s, false)", (timeout_ms,))


async def _set_statement_timeout(connection: psycopg.Connection[Any], timeout: float) -> None:
    _, cancellation = await _thread_result(
        partial(_configure_statement_timeout, connection, timeout)
    )
    if cancellation is not None:
        raise cancellation


async def _acquire_exclusive(
    connection: psycopg.Connection[Any],
    database: PostgresHubDatabase,
    key: str,
    *,
    deadline: float,
) -> None:
    clock = asyncio.get_running_loop().time

    def acquire() -> None:
        # Rotation must be able to proceed while the admitted writers drain.
        connection.execute(
            "WITH global_gate AS MATERIALIZED "
            "(SELECT pg_advisory_lock(hashtextextended(%s, 0))) "
            "SELECT pg_advisory_lock(hashtextextended(%s, 0)) FROM global_gate",
            (_GLOBAL_KEY, key),
        )
        if database.write_fence is not None:
            remaining = deadline - clock()
            if remaining <= 0:
                raise TimeoutError("project purge deadline expired during drain")
            _configure_statement_timeout(connection, remaining)
            _check_epoch(connection, database)

    operation = asyncio.create_task(asyncio.to_thread(acquire))
    try:
        await asyncio.shield(operation)
    except asyncio.CancelledError:
        try:
            await _thread_result(
                lambda: connection.cancel_safe(timeout=database.project_fence_query_timeout)
            )
        except psycopg.Error:
            logger.warning("Project purge lock cancel request failed", exc_info=True)
        try:
            await _await_task_completion(operation)
        except QueryCanceled:
            pass
        except (psycopg.Error, runtime_fence.StaleDeploymentAuthority, TimeoutError):
            logger.debug("Project purge lock query failed during cancellation", exc_info=True)
        raise


async def _release_nested_lock(connection: psycopg.Connection[Any], key: str) -> None:
    try:
        _, cancellation = await _thread_result(
            lambda: connection.execute(
                "SELECT pg_advisory_unlock_shared(hashtextextended(%s, 0))", (key,)
            )
        )
    except psycopg.Error:
        # The root lease will discard the connection before returning the slot.
        logger.warning("Nested project writer lock release failed", exc_info=True)
    else:
        if cancellation is not None:
            raise cancellation
