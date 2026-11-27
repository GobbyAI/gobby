"""Periodic groups of the hook inbox and message cleanup loops.

Each group is one iteration of its Python loop, run as one segment. Its steps call the loop
body's callees in the loop's order with the instances ``start_periodic_tasks`` gives the loop,
built once per generation when ``periodic.schedule`` builds the groups, as the loop builds them
once when its task starts. Where the loop catches a failure, logs it and sleeps, the step
raises, so the attempt finishes ``ok`` false with that failure and the next attempt still runs.
A step the loop runs inside one ``try`` with the steps after it skips the rest of the pass when
it fails.

An attempt's config capture is a ``_Pass``: the delay before the next iteration, with the hook
inbox drain's jitter drawn once per attempt, and the comms cleanup's one cutoff and the
attachment paths its messages step hands the step after it.
"""

from __future__ import annotations

import asyncio
import logging
import time
from collections.abc import Awaitable, Callable
from dataclasses import dataclass, field
from datetime import UTC, datetime, timedelta
from typing import Any, cast

from gobby.communications.attachments import AttachmentManager
from gobby.hooks import inbox, inbox_maintenance, quarantine_retention
from gobby.runner_lifecycle_periodic import HUB_ONLY_PERIODIC_TASKS
from gobby.runner_maintenance.messaging import _COMMS_CLEANUP_BATCH_LIMIT
from gobby.runner_maintenance_helpers import _run_db
from gobby.storage import hook_receipts
from gobby.storage.communications import LocalCommunicationsStore
from gobby.storage.inter_session_messages import InterSessionMessageManager
from gobby.worker.periodic.runtime import GroupDef, StepContext, StepDef
from gobby.worker.periodic.schedule import FirstRun, Immediate, StartupOffset

logger = logging.getLogger(__name__)

HOUR_MS = 60 * 60 * 1000
# drain_hook_inbox_loop's defaults as start_periodic_tasks starts it.
INBOX_INTERVAL_SECONDS = 60
INBOX_JITTER_SECONDS = 5.0
INBOX_PRUNE_INTERVAL_SECONDS = 3600.0
# cleanup_zombie_messages_loop's defaults.
ZOMBIE_INTERVAL_MS = 6 * HOUR_MS
ZOMBIE_TTL_HOURS = 48
# cleanup_comms_messages_loop's defaults.
COMMS_RETENTION_DAYS = 30
COMMS_INTERVAL_MS = 24 * HOUR_MS

# cleanup_zombie_messages_loop's update, which the loop holds in a local closure.
_EXPIRE_ZOMBIES_SQL = (
    "UPDATE inter_session_messages SET delivered_at = CURRENT_TIMESTAMP "
    "WHERE delivered_at IS NULL AND to_session IN ("
    "  SELECT id FROM sessions WHERE status IN ('closed', 'expired') "
    "  AND (updated_at < NOW() - (%s::double precision * INTERVAL '1 hour') "
    "       OR (updated_at IS NULL "
    "           AND created_at < NOW() "
    "               - (%s::double precision * INTERVAL '1 hour')))"
    ")"
)


@dataclass(slots=True)
class _Pass:
    """One attempt's capture: the next delay and what one step hands the steps after it."""

    delay_ms: int
    cutoff: datetime | None = None
    attachment_paths: list[str] = field(default_factory=list)


Body = Callable[[_Pass], Awaitable[None]]


def _group(
    name: str,
    steps: tuple[tuple[str, Body, bool], ...],
    *,
    first_run: FirstRun,
    capture: Callable[[], _Pass],
) -> GroupDef:
    """A group whose steps are ``(name, body, skip_rest_on_error)`` over the attempt's pass."""

    def step(step_name: str, body: Body, skip_rest: bool) -> StepDef:
        async def run(context: StepContext) -> None:
            await body(cast(_Pass, context.capture))

        return StepDef(name=step_name, body=run, skip_rest_on_error=skip_rest)

    async def capture_pass() -> object:
        return capture()

    return GroupDef(
        name=name,
        steps=tuple(step(*entry) for entry in steps),
        first_run=first_run,
        capture=capture_pass,
        next_delay_ms=lambda pass_: cast(_Pass, pass_).delay_ms,
    )


def _fixed(delay_ms: int) -> Callable[[], _Pass]:
    return lambda: _Pass(delay_ms=delay_ms)


def _cutoff(pass_: _Pass) -> datetime:
    if pass_.cutoff is None:
        raise RuntimeError("the attempt captured no cutoff")
    return pass_.cutoff


class _Messaging:
    """The messaging loops' instances for one generation, bound to the runner ``owner``.

    Built when ``periodic.schedule`` builds the groups. It holds the database handles and the
    hook inbox drain's pass count and prune cursor, and creates nothing on disk.
    """

    def __init__(self, owner: Any) -> None:
        self.owner = owner
        self.db = owner.database
        self.run_db = getattr(getattr(owner, "db_executor", None), "run", None)
        # drain_hook_inbox_loop's state: its first pass is the initial drain with no prune,
        # and its monotonic prune cursor is set after that drain.
        self.inbox_passes = 0
        self.next_prune_at = 0.0

    def inbox_capture(self) -> _Pass:
        seconds = inbox_maintenance._compute_sleep_seconds(
            INBOX_INTERVAL_SECONDS, INBOX_JITTER_SECONDS
        )
        return _Pass(delay_ms=round(seconds * 1000))

    async def hook_inbox_drain(self, pass_: _Pass) -> None:
        initial = self.inbox_passes == 0
        self.inbox_passes += 1
        try:
            # The drain the loop's module imports, looked up per pass at its defining module.
            replayed = await inbox.drain_hook_inbox_once(self.owner.http_server.app)
        finally:
            if initial:
                self.next_prune_at = time.monotonic()
        if replayed > 0:
            logger.debug("Hook inbox replayed %s pending envelope(s)", replayed)

    async def hook_inbox_prune(self, pass_: _Pass) -> None:
        if self.inbox_passes == 1 or time.monotonic() < self.next_prune_at:
            return
        self.next_prune_at = time.monotonic() + INBOX_PRUNE_INTERVAL_SECONDS
        await inbox_maintenance.prune_hook_inbox()

    async def hook_quarantine_retention(self, pass_: _Pass) -> None:
        result = await asyncio.to_thread(quarantine_retention.prune_hook_quarantine, None)
        if result.deleted:
            logger.info(
                "Pruned %s expired hook quarantine file(s)",
                result.deleted,
                extra={
                    "event": "hook_quarantine_pruned",
                    "examined": result.examined,
                    "deleted": result.deleted,
                    "backlog_remaining": result.truncated,
                },
            )

    async def hook_receipt_retention(self, pass_: _Pass) -> None:
        result = await _run_db(self.run_db, hook_receipts.prune_hook_receipts, self.db)
        deleted = getattr(result, "deleted", 0)
        if deleted:
            logger.info(
                "Pruned %s expired hook receipt(s)",
                deleted,
                extra={
                    "event": "hook_receipt_pruned",
                    "examined": getattr(result, "examined", deleted),
                    "deleted": deleted,
                    "backlog_remaining": getattr(result, "truncated", False),
                },
            )

    async def zombie_message_cleanup(self, pass_: _Pass) -> None:
        # The loop runs this update on the event loop, not in a thread.
        expired = self.db.execute(_EXPIRE_ZOMBIES_SQL, (ZOMBIE_TTL_HOURS, ZOMBIE_TTL_HOURS))
        if expired.rowcount:
            logger.info("Expired %s zombie messages", expired.rowcount)


@dataclass(frozen=True, slots=True)
class _CommsStores:
    """The stores ``cleanup_comms_messages_loop`` builds before its startup wait."""

    comms: LocalCommunicationsStore
    mailbox: InterSessionMessageManager
    attachments: AttachmentManager


class _Comms:
    """The comms cleanup loop's instances for one generation.

    The stores are built when ``periodic.schedule`` builds the groups, as the loop builds them
    when its task starts, before its startup wait, so the attachment store creates its
    directory at generation start. When building them raises, the loop's task dies with that
    error and the other loops run on. Here the error is kept and nothing is rebuilt: every
    other group still builds and runs, and each attempt of this group fails its first step
    with that error, so the attempt finishes ``ok`` false and its later steps are skipped.
    """

    def __init__(self, messaging: _Messaging) -> None:
        self.run_db = messaging.run_db
        self._stores: _CommsStores | None = None
        self._failure = ""
        try:
            self._stores = _CommsStores(
                comms=LocalCommunicationsStore(messaging.db),
                mailbox=InterSessionMessageManager(messaging.db),
                attachments=AttachmentManager(),
            )
        except Exception as exc:
            self._failure = f"the comms cleanup stores failed to build: {exc}"
            logger.error("Error starting the comms message cleanup: %s", exc)

    @property
    def stores(self) -> _CommsStores:
        """The built stores; raises the kept build error when building them failed."""
        if self._stores is None:
            raise RuntimeError(self._failure)
        return self._stores

    def capture(self) -> _Pass:
        # The loop computes one cutoff per pass for both of its retention deletes.
        cutoff = datetime.now(UTC) - timedelta(days=COMMS_RETENTION_DAYS)
        return _Pass(delay_ms=COMMS_INTERVAL_MS, cutoff=cutoff)

    async def comms_messages(self, pass_: _Pass) -> None:
        deleted, pass_.attachment_paths = await _run_db(
            self.run_db,
            self.stores.comms.delete_messages_before,
            _cutoff(pass_),
            limit=_COMMS_CLEANUP_BATCH_LIMIT,
        )
        if deleted > 0:
            logger.info("Comms message cleanup: removed %s old messages", deleted)

    async def comms_message_attachment_files(self, pass_: _Pass) -> None:
        deleted = await asyncio.to_thread(
            self.stores.attachments.delete_paths, pass_.attachment_paths
        )
        if deleted > 0:
            logger.info("Comms attachment cleanup: removed %s files for retained messages", deleted)

    async def delivered_mailbox_retention(self, pass_: _Pass) -> None:
        deleted = await _run_db(
            self.run_db,
            self.stores.mailbox.delete_delivered_before,
            _cutoff(pass_),
            limit=_COMMS_CLEANUP_BATCH_LIMIT,
        )
        if deleted > 0:
            logger.info("Mailbox message cleanup: removed %s old delivered messages", deleted)

    async def comms_old_attachments(self, pass_: _Pass) -> None:
        deleted = await asyncio.to_thread(
            self.stores.attachments.cleanup_old,
            days=COMMS_RETENTION_DAYS,
            limit=_COMMS_CLEANUP_BATCH_LIMIT,
        )
        if deleted > 0:
            logger.info("Comms attachment cleanup: removed %s old local files", deleted)


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances.

    A node-mode owner builds no hub-only group, as ``start_periodic_tasks`` starts no such
    loop, so it builds none of that group's instances either.
    """
    runner = cast(Any, owner)
    m = _Messaging(runner)
    node = runner.bootstrap_config.run_mode() == "node"
    factories: tuple[tuple[str, Callable[[], GroupDef]], ...] = (
        (
            "zombie-message-cleanup",
            lambda: _group(
                "zombie-message-cleanup",
                (("zombie-message-cleanup", m.zombie_message_cleanup, False),),
                first_run=Immediate(),
                capture=_fixed(ZOMBIE_INTERVAL_MS),
            ),
        ),
        ("comms-message-cleanup", lambda: _comms_group(_Comms(m))),
        (
            "hook-inbox-drain",
            lambda: _group(
                "hook-inbox-drain",
                (
                    ("hook-inbox-drain", m.hook_inbox_drain, True),
                    ("hook-inbox-prune", m.hook_inbox_prune, True),
                ),
                first_run=Immediate(),
                capture=m.inbox_capture,
            ),
        ),
        (
            "hook-quarantine-retention",
            lambda: _group(
                "hook-quarantine-retention",
                (("hook-quarantine-retention", m.hook_quarantine_retention, False),),
                first_run=Immediate(),
                capture=_fixed(HOUR_MS),
            ),
        ),
        (
            "hook-receipt-retention",
            lambda: _group(
                "hook-receipt-retention",
                (("hook-receipt-retention", m.hook_receipt_retention, False),),
                first_run=Immediate(),
                capture=_fixed(HOUR_MS),
            ),
        ),
    )
    return tuple(
        factory() for name, factory in factories if not (node and name in HUB_ONLY_PERIODIC_TASKS)
    )


def _comms_group(c: _Comms) -> GroupDef:
    return _group(
        "comms-message-cleanup",
        (
            ("comms-messages", c.comms_messages, True),
            ("comms-message-attachment-files", c.comms_message_attachment_files, True),
            ("delivered-mailbox-retention", c.delivered_mailbox_retention, True),
            ("comms-old-attachments", c.comms_old_attachments, True),
        ),
        first_run=StartupOffset("comms-message-cleanup"),
        capture=c.capture,
    )
