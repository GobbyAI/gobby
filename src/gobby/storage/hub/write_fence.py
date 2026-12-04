"""The predecessor write fence of a Rust-owned worker.

gdaemon spawns its Python worker while it holds the deployment lease and hands the worker
that lease's epoch. The worker arms the fence with it once, before any runner pool exists.
Every mutating transaction of an armed worker then opens with three commands: READ
COMMITTED, whatever the connection defaults to, then a shared transaction lock on the
deployment terminal fence, then a fresh read of the deployment's epoch. A successor with
the same deployment token bumps the epoch when it takes the lease. Its gate then takes the
fence key exclusively and ends the predecessor sessions that keep it waiting. A predecessor
transaction therefore finishes or is ended before the gate passes, or reads the bumped epoch
and refuses with ``StaleDeploymentAuthority``.

The lock text, the epoch text and the key purpose are copies of the shared contract in
``crates/gcore/assets/write_fence.json``, and a test holds them equal. Nothing here runs
until a worker arms it: an unarmed process sends no extra statement.
"""

from __future__ import annotations

import os
import re
import threading
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from typing import Any

import psycopg
from psycopg.rows import tuple_row

from gobby.deployment import deployment_advisory_key

FENCE_PURPOSE = "agent-terminal-transition"
# Under REPEATABLE READ the epoch read would reuse the snapshot the lock wait began with.
ISOLATION_SQL = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED"
LOCK_SQL = "SELECT pg_advisory_xact_lock_shared(%s)"
EPOCH_SQL = "SELECT fencing_epoch FROM deployment_runtime WHERE deployment_token = %s"
EPOCH_ENV = "GOBBY_WORKER_FENCING_EPOCH"

_EPOCH_TEXT = re.compile(r"[0-9]{1,19}")
_MAX_EPOCH = 2**63 - 1

_armed_epoch: int | None = None
_arm_lock = threading.Lock()


class StaleDeploymentAuthority(RuntimeError):
    """The deployment's epoch moved past the one this worker was launched with.

    It is never a transient outage: the worker lost its authority and must not retry.
    """


def parse_epoch(text: str | None) -> int:
    """Parse the launch epoch: ASCII digits only, within PostgreSQL BIGINT range."""
    if text is None or _EPOCH_TEXT.fullmatch(text) is None or int(text) > _MAX_EPOCH:
        raise ValueError(f"{EPOCH_ENV} must be a non-negative BIGINT in plain decimal digits")
    return int(text)


def take_launch_epoch() -> str | None:
    """Consume the launch epoch variable so no child inherits it."""
    return os.environ.pop(EPOCH_ENV, None)


def arm(epoch: int) -> None:
    """Bind the launch epoch once. It is never replaced, and never adopted from the database."""
    global _armed_epoch
    with _arm_lock:
        if _armed_epoch is not None and _armed_epoch != epoch:
            raise RuntimeError("the write fence is already armed with another epoch")
        _armed_epoch = epoch


def armed_epoch() -> int | None:
    with _arm_lock:
        return _armed_epoch


@dataclass(frozen=True)
class WriteFence:
    """The launch epoch a runner pool checks at the head of each mutating transaction."""

    epoch: int
    deployment_token: str

    @property
    def key(self) -> int:
        return deployment_advisory_key(FENCE_PURPOSE, token=self.deployment_token)

    def verify(self, row: tuple[Any, ...] | None) -> None:
        if row is None or row[0] is None or int(row[0]) != self.epoch:
            observed = "no deployment row" if row is None else f"epoch {row[0]}"
            raise StaleDeploymentAuthority(
                f"deployment authority moved: launched at epoch {self.epoch}, found {observed}"
            )


def runner_fence(deployment_token: str) -> WriteFence | None:
    """The fence a runner-lifecycle pool takes at construction, or None while unarmed."""
    epoch = armed_epoch()
    return None if epoch is None else WriteFence(epoch, deployment_token)


def check(conn: psycopg.Connection[Any], fence: WriteFence) -> None:
    """Run the prelude inside the caller's open transaction, ahead of its first query.

    The commands are pipelined into one round trip, and their results are drained and
    checked before the caller sends anything else. The server runs them in order, so the
    epoch read takes its snapshot after the lock is granted.
    """
    with conn.pipeline():
        conn.execute(ISOLATION_SQL)
        lock = conn.cursor(row_factory=tuple_row)
        epoch = conn.cursor(row_factory=tuple_row)
        lock.execute(LOCK_SQL, (fence.key,))
        epoch.execute(EPOCH_SQL, (fence.deployment_token,))
    fence.verify(epoch.fetchone())


async def check_async(conn: psycopg.AsyncConnection[Any], fence: WriteFence) -> None:
    """The async form of ``check``, for the worker's dedicated async connections."""
    async with conn.pipeline():
        await conn.execute(ISOLATION_SQL)
        lock = conn.cursor(row_factory=tuple_row)
        epoch = conn.cursor(row_factory=tuple_row)
        await lock.execute(LOCK_SQL, (fence.key,))
        await epoch.execute(EPOCH_SQL, (fence.deployment_token,))
    fence.verify(await epoch.fetchone())


@contextmanager
def guarded(conn: psycopg.Connection[Any], fence: WriteFence | None) -> Iterator[None]:
    """One guarded transaction on an autocommit connection; nothing extra while unarmed."""
    if fence is None:
        yield
        return
    with conn.transaction():
        check(conn, fence)
        yield


@dataclass(frozen=True)
class RawRoute:
    """How a dedicated worker connection joins its hub: its backend name and its fence."""

    application_name: str | None
    fence: WriteFence | None


def raw_route(db: object, purpose: str) -> RawRoute:
    """Name a dedicated connection inside ``db``'s family and carry ``db``'s fence.

    The name ``<db application name>-<purpose>`` keeps a runner hub's connection under
    the gate's ``gobby-hub-<token>-`` match. A database without either attribute, a test
    double for one, gets neither.
    """
    name = getattr(db, "application_name", None)
    fence = getattr(db, "write_fence", None)
    return RawRoute(
        application_name=f"{name}-{purpose}" if isinstance(name, str) else None,
        fence=fence if isinstance(fence, WriteFence) else None,
    )
