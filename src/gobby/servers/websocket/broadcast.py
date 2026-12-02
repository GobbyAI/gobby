"""WebSocket broadcast methods.

BroadcastMixin provides all broadcast_* methods for WebSocketServer.
Extracted from server.py as part of the Strangler Fig decomposition.
"""

from __future__ import annotations

import asyncio
import logging
from datetime import UTC, datetime
from typing import TYPE_CHECKING, Any

from websockets.exceptions import ConnectionClosed

from gobby.storage.attention import AttentionOrderingCoordinator
from gobby.terminals.leases import TerminalLeaseRegistry
from gobby.terminals.ws_protocol import (
    TERMINAL_LIST_MAX_ENCODED_BYTES,
    TERMINAL_WS_FRAGMENT_MAX_REASSEMBLY_BYTES,
    canonical_json_async,
    fragment_event_async,
)
from gobby.utils.datetime import to_json_safe_dict
from gobby.utils.json_helpers import json_dumps

if TYPE_CHECKING:
    from collections.abc import Callable, Sequence

    from gobby.agents.attention_metadata import AttentionMetadataStore
    from gobby.servers.websocket.native_publish import NativePublisher
    from gobby.storage.executor import DatabaseExecutor
    from gobby.terminals.workspace_contract import WorkspaceEvent

logger = logging.getLogger(__name__)
BROADCAST_SEND_TIMEOUT_SECONDS = 2.0
BROADCAST_CLOSE_TIMEOUT_SECONDS = 1.0


class BroadcastMixin:
    """Mixin providing broadcast methods for WebSocketServer.

    Requires ``self.clients: dict[Any, dict[str, Any]]`` on the host class,
    and — to name the project on a session event — its ``session_manager``,
    ``db_executor`` and ``run_db``.
    """

    clients: dict[Any, dict[str, Any]]
    lease_registry: TerminalLeaseRegistry
    native_publisher: NativePublisher | None = None
    session_manager: Any = None
    db_executor: DatabaseExecutor | None = None
    _attention_ordering: AttentionOrderingCoordinator | None = None
    _attention_metadata_store: AttentionMetadataStore | None = None
    _attention_hint_task: asyncio.Task[None] | None = None
    _attention_hint_pending = False
    _terminal_shutdown_in_progress = False

    async def run_db(self, func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        """Run daemon database work on the host's bounded DB executor."""
        raise NotImplementedError

    def configure_attention_ordering(self, ordering: AttentionOrderingCoordinator) -> None:
        self._attention_ordering = ordering

    def configure_attention_metadata(self, store: AttentionMetadataStore) -> None:
        self._attention_metadata_store = store

    @property
    def attention_epoch(self) -> str | None:
        ordering = self._attention_ordering
        return ordering.epoch if ordering is not None else None

    @property
    def attention_seq(self) -> int:
        ordering = self._attention_ordering
        return ordering.seq if ordering is not None else 0

    @property
    def attention_ordering_lock(self) -> asyncio.Lock | None:
        ordering = self._attention_ordering
        return ordering.lock if ordering is not None else None

    def _is_subscribed(self, websocket: Any, message: dict[str, Any]) -> bool:
        """Check if a client is subscribed to receive a message."""
        # Clients without subscriptions receive nothing
        subs = getattr(websocket, "subscriptions", None)
        if subs is None:
            return False

        if getattr(websocket, "browser_session", None) is not None:
            for sub in subs:
                sub_type, separator, params = sub.partition(":")
                if not separator or sub_type != message.get("type"):
                    continue
                key, separator, value = params.partition("=")
                field = message.get(key)
                if separator and isinstance(field, str) and field == value:
                    return True
            return False

        # Global wildcard subscription
        if "*" in subs:
            return True

        msg_type = message.get("type")

        # High-volume event types require explicit subscription
        event_types = {
            "hook_event",
            "session_message",
            "session_event",
            "session_usage_updated",
            "token_event",
            "agent_event",
            "agent_message",
            "worktree_event",
            "workspace_event",
            "autonomous_event",
            "pipeline_event",
            "terminal_output",
            "terminal_event",
            "skill_event",
            "mcp_event",
            "workflow_event",
            "project_event",
            "cron_event",
            "trace_event",
        }

        # Non-event messages pass through for any subscribed client
        if msg_type not in event_types:
            return True

        # Check for message type subscription
        if msg_type in subs:
            return True

        # Parametric subscriptions: "type:key=value"
        # e.g., "session_message:session_id=abc123" matches session_message
        # events where the session_id field equals "abc123".
        for sub in subs:
            if ":" not in sub:
                continue
            sub_type, param_str = sub.split(":", 1)
            if sub_type != msg_type or "=" not in param_str:
                continue
            key, value = param_str.split("=", 1)
            if message.get(key) == value:
                return True

        # Special casing for hook_event granularity (subscribe by event_type)
        if msg_type == "hook_event":
            event_type = message.get("event_type")
            if event_type and event_type in subs:
                return True

        return False

    async def _send_broadcast(self, websocket: Any, message: str) -> bool:
        """Send one broadcast without allowing a stalled client to block fan-out."""
        try:
            await asyncio.wait_for(
                websocket.send(message),
                timeout=BROADCAST_SEND_TIMEOUT_SECONDS,
            )
        except TimeoutError:
            self.clients.pop(websocket, None)
            logger.warning(
                "Broadcast send timed out after %.1fs; dropping client",
                BROADCAST_SEND_TIMEOUT_SECONDS,
            )
            try:
                await asyncio.wait_for(
                    websocket.close(code=1011, reason="Broadcast send timed out"),
                    timeout=BROADCAST_CLOSE_TIMEOUT_SECONDS,
                )
            except TimeoutError:
                logger.warning("Timed-out broadcast client did not close promptly")
            except ConnectionClosed:
                pass
            except Exception as exc:
                logger.warning("Failed to close timed-out broadcast client: %s", exc)
            return False
        except ConnectionClosed:
            return False
        except Exception as exc:
            logger.warning("Broadcast failed for client: %s", exc)
            return False
        return True

    async def broadcast(
        self,
        message: dict[str, Any],
        *,
        frames: Sequence[dict[str, Any]] = (),
        source_bytes: int | None = None,
    ) -> None:
        """
        Broadcast message to all connected clients.

        Filters messages based on client subscriptions using _is_subscribed.

        Args:
            message: Dictionary that selects recipients. Without ``frames`` it is also
                the payload; with ``frames`` pass only the fields subscriptions read.
            frames: Wire frames each selected recipient receives in order instead of
                ``message``, so a fragmented message never repeats its rows in the filter
            source_bytes: Size of the payload ``frames`` are encoded from, required with
                ``frames``. The native publisher reserves it until the frames are queued.
        """
        if self.native_publisher is not None:
            # Native mode: gdaemon's broker owns fanout and subscription filtering.
            try:
                await self.native_publisher.publish(message, frames, source_bytes=source_bytes)
            except (TypeError, ValueError) as exc:
                logger.warning("Broadcast payload is not JSON serializable: %s", exc)
            return
        if not self.clients:
            return

        try:
            payloads = [json_dumps(frame) for frame in frames] or [json_dumps(message)]
        except (TypeError, ValueError) as exc:
            logger.warning("Broadcast payload is not JSON serializable: %s", exc)
            return
        recipients = []
        failed_count = 0
        for websocket in list(self.clients):
            try:
                if self._is_subscribed(websocket, message):
                    recipients.append(websocket)
            except Exception as exc:
                logger.warning("Broadcast subscription check failed for client: %s", exc)
                self.clients.pop(websocket, None)
                failed_count += 1

        results = await asyncio.gather(
            *(self._send_payloads(websocket, payloads) for websocket in recipients)
        )
        sent_count = sum(results)
        failed_count += len(results) - sent_count
        for websocket, sent in zip(recipients, results, strict=True):
            if not sent:
                self.clients.pop(websocket, None)

        if sent_count > 0 or failed_count > 0:
            logger.debug(
                "Broadcast %s: %s sent, %s failed", message.get("type"), sent_count, failed_count
            )

    async def _send_payloads(self, websocket: Any, payloads: list[str]) -> bool:
        for payload in payloads:
            if not await self._send_broadcast(websocket, payload):
                return False
        return True

    async def broadcast_session_event(
        self,
        event: str,
        session_id: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast session event (created, updated, ended).

        The payload names the project the session belongs to, so a listener
        can refetch that project alone; without it every listener has to
        sweep every project it tracks. A caller that already knows the
        project passes `project_id`; otherwise it is read from the session
        row here, once, rather than at each of the notifier's call sites.
        The key stays absent when the row cannot be read — a deletion, most
        of all — which is the listener's signal to fall back to the sweep.
        """
        if not self.clients and self.native_publisher is None:
            return
        if event == "session_activity_line_changed":
            if self._attention_ordering is not None and not self._terminal_shutdown_in_progress:
                self._attention_hint_pending = True
                if self._attention_hint_task is None:
                    self._attention_hint_task = asyncio.create_task(self._publish_attention_hint())
            return
        if "project_id" not in kwargs:
            project_id = await self._session_event_project_id(session_id)
            if project_id is not None:
                kwargs["project_id"] = project_id
        message = {
            "type": "session_event",
            "event": event,
            "session_id": session_id,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def _publish_attention_hint(self) -> None:
        """Send one cursor-only roster invalidation after each window with changes."""
        try:
            while self._attention_hint_pending:
                await asyncio.sleep(1.0)
                self._attention_hint_pending = False
                ordering = self._attention_ordering
                if ordering is not None:
                    await self.broadcast(
                        {
                            "type": "agent_event",
                            "event": "attention_metadata_changed",
                            "epoch": ordering.epoch,
                            "seq": ordering.next_seq(),
                        }
                    )
        finally:
            self._attention_hint_task = None

    async def _stop_attention_hint(self) -> None:
        task = self._attention_hint_task
        if task is not None:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
        self._attention_hint_task = None
        self._attention_hint_pending = False

    async def _session_event_project_id(self, session_id: str) -> str | None:
        """The project owning `session_id`, or None when it cannot be read.

        A broadcast is a notification, so every failure here — no session
        manager, no executor, a row already deleted, a database error —
        degrades to an unscoped event rather than losing the event itself.
        """
        manager = self.session_manager
        if manager is None or self.db_executor is None:
            return None
        try:
            session = await self.run_db(manager.get, session_id)
        except Exception:
            logger.debug(
                "Session project lookup failed for %s; broadcasting unscoped",
                session_id,
                exc_info=True,
            )
            return None
        return getattr(session, "project_id", None) if session is not None else None

    async def broadcast_config_event(self, revision: int) -> None:
        """Broadcast one revision-only event for each newly reconciled epoch."""
        current = getattr(self, "_last_config_event_revision", -1)
        if revision <= current:
            return
        self._last_config_event_revision = revision
        await self.broadcast({"type": "config_event", "revision": revision})

    async def broadcast_session_usage_updated(self, payload: dict[str, Any]) -> None:
        """Broadcast session aggregate token usage refresh."""
        message = {
            **payload,
            "type": "session_usage_updated",
            "timestamp": datetime.now(UTC).isoformat(),
        }
        await self.broadcast(message)

    async def broadcast_token_event(self, payload: dict[str, Any]) -> None:
        """Broadcast a transcript-derived token event."""
        message = {
            **payload,
            "type": "token_event",
            "timestamp": datetime.now(UTC).isoformat(),
        }
        await self.broadcast(message)

    async def broadcast_skill_event(
        self,
        event: str,
        skill_id: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast skill event (created, updated, deleted, bulk_changed)."""
        message = {
            "type": "skill_event",
            "event": event,
            "skill_id": skill_id,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def broadcast_mcp_event(
        self,
        event: str,
        server_name: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast MCP server event (added, removed, imported)."""
        message = {
            "type": "mcp_event",
            "event": event,
            "server_name": server_name,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def broadcast_workflow_event(
        self,
        event: str,
        definition_id: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast workflow/rule/agent definition event."""
        message = {
            "type": "workflow_event",
            "event": event,
            "definition_id": definition_id,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def broadcast_project_event(
        self,
        event: str,
        project_id: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast project event (updated, deleted)."""
        message = {
            "type": "project_event",
            "event": event,
            "project_id": project_id,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def broadcast_cron_event(
        self,
        event: str,
        job_id: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast cron job event (created, updated, deleted, run_triggered)."""
        message = {
            "type": "cron_event",
            "event": event,
            "job_id": job_id,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def broadcast_trace_event(self, span: dict[str, Any]) -> None:
        """Broadcast an OpenTelemetry span as a trace event."""
        message = {
            "type": "trace_event",
            "span": span,
            "trace_id": span.get("trace_id"),
            "timestamp": datetime.now(UTC).isoformat(),
        }
        await self.broadcast(message)

    async def broadcast_agent_event(
        self,
        event: str,
        run_id: str,
        parent_session_id: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast agent event."""
        entry_id = kwargs.get("entry_id")
        metadata_store = self._attention_metadata_store
        if metadata_store is not None and isinstance(entry_id, str) and "metadata" not in kwargs:
            metadata = metadata_store.get(entry_id)
            if metadata is not None:
                kwargs["metadata"] = metadata
        message = {
            "type": "agent_event",
            "event": event,
            "run_id": run_id,
            "parent_session_id": parent_session_id,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def broadcast_worktree_event(
        self,
        event: str,
        worktree_id: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast worktree event."""
        message = {
            "type": "worktree_event",
            "event": event,
            "worktree_id": worktree_id,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def broadcast_workspace_event(self, event: WorkspaceEvent) -> dict[str, Any]:
        """Publish a workspace op's rows in one lifecycle order with the terminal events.

        ``workspace_id`` and ``project_id`` (the one project the event's tabs name,
        else null) sit at the top level for the parametric filter.
        """
        projects = {tab["project_id"] for tab in event["tabs"]}
        message = {
            **to_json_safe_dict(event),
            "type": "workspace_event",
            "project_id": projects.pop() if len(projects) == 1 else None,
            "timestamp": datetime.now(UTC).isoformat(),
        }
        return await self.lease_registry.publish_lifecycle(message, self._publish_workspace_event)

    async def _publish_workspace_event(self, message: dict[str, Any]) -> None:
        # The event is encoded once. Encoding and fragmenting pause for the loop in pieces, so
        # a large event never holds it for the whole encode.
        raw = await canonical_json_async(message)
        # Subscriptions select on the event's scalar fields. The routing copy carries those
        # alone, so a native publish never repeats the rows in each op it sends.
        route = {
            key: value
            for key, value in message.items()
            if key not in ("workspace", "tabs", "panes")
        }
        if len(raw) <= TERMINAL_LIST_MAX_ENCODED_BYTES:
            await self.broadcast(route, frames=[message], source_bytes=len(raw))
        elif len(raw) <= TERMINAL_WS_FRAGMENT_MAX_REASSEMBLY_BYTES:
            workspace_id = message["workspace_id"]
            frames = await fragment_event_async(
                event="workspace_event",
                terminal_id=workspace_id,
                attachment_id=workspace_id,
                message_seq=message["seq"],
                complete_json=raw,
            )
            # The frames already hold their base64 payloads, so those are the bytes waiting here.
            payload_bytes = sum(len(frame["payload"]) for frame in frames)
            await self.broadcast(route, frames=frames, source_bytes=payload_bytes)
        else:
            # No client can reassemble these rows. Raising here would stop every
            # lifecycle publication, so the event goes out without them and the
            # client re-reads the workspace with workspace_snapshot.
            logger.warning(
                "workspace_event %s for %s is %d bytes; sending it without rows",
                message["kind"],
                message["workspace_id"],
                len(raw),
            )
            # The frame is the event without its rows, so its own size is charged, not raw's.
            stripped = {**message, "workspace": None, "tabs": [], "panes": []}
            stripped_bytes = len(await canonical_json_async(stripped))
            await self.broadcast(route, frames=[stripped], source_bytes=stripped_bytes)

    async def broadcast_autonomous_event(
        self,
        event: str,
        session_id: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast autonomous execution event."""
        message = {
            "type": "autonomous_event",
            "event": event,
            "session_id": session_id,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def broadcast_task_event(
        self,
        event: str,
        task_id: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast task event (created, updated, closed, reopened)."""
        message = {
            "type": "task_event",
            "event": event,
            "task_id": task_id,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def broadcast_pipeline_event(
        self,
        event: str,
        execution_id: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast pipeline execution event."""
        message = {
            "type": "pipeline_event",
            "event": event,
            "execution_id": execution_id,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def broadcast_terminal_output(
        self,
        terminal_id: str,
        data: str,
        attachment_id: str | None = None,
    ) -> None:
        """Broadcast terminal output keyed by durable terminal id."""
        message = {
            "type": "terminal_output",
            "terminal_id": terminal_id,
            "attachment_id": attachment_id,
            "data": data,
            "timestamp": datetime.now(UTC).isoformat(),
        }
        await self.broadcast(message)

    async def broadcast_terminal_event(
        self,
        event: str,
        terminal_id: str = "",
        terminal: dict[str, Any] | None = None,
    ) -> None:
        """Broadcast terminal lifecycle events to subscribed clients."""
        message: dict[str, Any] = {
            "type": "terminal_event",
            "event": event,
            "terminal_id": terminal_id,
            "timestamp": datetime.now(UTC).isoformat(),
        }
        if terminal is not None:
            message["terminal"] = terminal
        await self.lease_registry.publish_lifecycle(message, self.broadcast)

    async def broadcast_agent_message(
        self,
        event: str,
        from_session: str,
        to_session: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast inter-agent message event (message_sent)."""
        message = {
            "type": "agent_message",
            "event": event,
            "from_session": from_session,
            "to_session": to_session,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)

    async def broadcast_communications_event(
        self,
        event: str,
        **kwargs: Any,
    ) -> None:
        """Broadcast communications event."""
        message = {
            "type": "communications_event",
            "event": event,
            "timestamp": datetime.now(UTC).isoformat(),
            **kwargs,
        }
        await self.broadcast(message)
