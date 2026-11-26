"""Adapter lifecycle operations for communications."""

from __future__ import annotations

import asyncio
import errno
import logging
import re
import uuid
from asyncio import sleep as _sleep
from contextlib import suppress
from dataclasses import dataclass, replace
from datetime import UTC, datetime, timedelta
from typing import TYPE_CHECKING, Any, Literal

import httpx

from gobby.communications.adapters.base import BaseChannelAdapter
from gobby.communications.inbound_mode import channel_for_adapter_init, should_poll
from gobby.communications.models import ChannelConfig
from gobby.communications.polling import RETRY_BASE_SECONDS, RETRY_MAX_SECONDS
from gobby.communications.redaction import redact_and_bound
from gobby.storage.hub.postgres_pool import is_pool_unavailable

if TYPE_CHECKING:
    from gobby.communications.manager import CommunicationsManager

logger = logging.getLogger(__name__)


def _integration_secret_name(channel_type: str, key: str, channel_name: str) -> str:
    parts = (channel_type, key, channel_name)
    normalized = (re.sub(r"[^A-Za-z0-9_]", "_", part).upper() for part in parts)
    return "COMMS_" + "_".join(normalized)


_DEFAULT_CHANNEL_SECRET_REFS = {
    "discord": ("$secret:DISCORD_BOT_TOKEN",),
    "email": ("$secret:EMAIL_PASSWORD",),
}


def _get_adapter_class(channel_type: str) -> type[BaseChannelAdapter] | None:
    from gobby.communications.manager import _lookup_adapter_class

    return _lookup_adapter_class(channel_type)


def _transient_init_failure(error: Exception) -> bool:
    if isinstance(
        error, httpx.NetworkError | httpx.TimeoutException | ConnectionError | TimeoutError
    ):
        return True
    if isinstance(error, httpx.HTTPStatusError):
        return error.response.status_code == 429 or 500 <= error.response.status_code < 600
    return isinstance(error, OSError) and error.errno in {
        errno.ENETDOWN,
        errno.ENETUNREACH,
        errno.EHOSTDOWN,
        errno.EHOSTUNREACH,
        errno.ECONNRESET,
        errno.ECONNREFUSED,
        errno.ECONNABORTED,
        errno.ETIMEDOUT,
        errno.EPIPE,
    }


@dataclass
class _InitRetry:
    channel_id: str
    attempts: int
    next_retry_at: datetime


class _ActivationSuperseded(Exception):
    """An update or shutdown superseded activation without cancelling its caller."""


class AdapterLifecycleOperations:
    """Coordinates adapter startup, shutdown, channel mutation, and status."""

    def __init__(self, manager: CommunicationsManager) -> None:
        self._manager = manager
        self._adapter_generations: dict[str, int] = {}
        self._config_update_locks: dict[str, asyncio.Lock] = {}
        self._retry_tasks: dict[str, asyncio.Task[None]] = {}
        self._retry_state: dict[str, _InitRetry] = {}
        self._stopping = False
        # Set means inbound is open. Python mode never clears it; a marked worker holds
        # inbound from its communications start until its generation's admission opens.
        self._inbound_open = asyncio.Event()
        self._inbound_open.set()
        # The polls a held lifecycle did not start, by channel name: (adapter, interval).
        self._held_polls: dict[str, tuple[BaseChannelAdapter, Any]] = {}

    def hold_inbound(self) -> None:
        """Hold inbound delivery and polling until open_inbound(). Unheld by default."""
        self._inbound_open.clear()

    def open_inbound(self) -> None:
        """Release the inbound hold and start the polls recorded while it was held.

        Opens once; a later call starts nothing. A recorded poll whose adapter is no longer
        the channel's active adapter (deactivated or replaced while held) is not started.
        """
        if self._inbound_open.is_set():
            return
        self._inbound_open.set()
        held, self._held_polls = self._held_polls, {}
        manager = self._manager
        for channel_name, (adapter, interval) in held.items():
            if manager._adapters.get(channel_name) is adapter:
                manager._polling_manager.start_polling(channel_name, adapter, interval)

    async def wait_inbound_open(self) -> None:
        """Return once inbound is open. Returns at once unless a hold is in place."""
        await self._inbound_open.wait()

    async def start(self) -> None:
        """Load enabled channels from DB, initialize adapters, configure rate limiter."""
        manager = self._manager
        self._stopping = False
        await self.ensure_gobby_chat_channel()

        channels = await asyncio.to_thread(manager._store.list_channels, enabled_only=True)
        for channel in channels:
            if await self._activate_or_retry(channel):
                logger.info(
                    "Communications: initialized channel %r (%s)",
                    channel.name,
                    channel.channel_type,
                )
        logger.info("CommunicationsManager started (%s channels active)", len(manager._adapters))

    def retry_status(self, name: str) -> dict[str, Any]:
        state = self._retry_state.get(name)
        task = self._retry_tasks.get(name)
        pending = task is not None and not task.done()
        return {
            "retry_pending": pending,
            "retry_attempts": state.attempts if state else 0,
            "next_retry_at": state.next_retry_at.isoformat() if pending and state else None,
        }

    def _record_init_failure(
        self,
        name: str,
        error: Exception,
        operation: Literal["startup", "add", "update"],
        *,
        emit_log: bool,
    ) -> None:
        # Exception messages/URLs can contain bot tokens or proxy credentials.
        detail = str(error)
        detail = redact_and_bound(detail or type(error).__name__, 512)
        self._manager._channel_init_errors[name] = detail
        if not emit_log:
            return
        if operation == "startup":
            # Raw traceback text can repeat a secret-bearing request URL.
            logger.exception("Failed to initialize channel %r: %s", name, detail, exc_info=False)
        elif operation == "add":
            logger.error("Failed to initialize adapter for new channel %r: %s", name, detail)
        else:
            logger.error("Failed to initialize adapter for updated channel %r: %s", name, detail)

    async def _activate_or_retry(
        self, channel: ChannelConfig, operation: Literal["startup", "add", "update"] = "startup"
    ) -> bool:
        if channel.name in self._manager._adapters or channel.name in self._retry_tasks:
            return channel.name in self._manager._adapters
        generation = self._adapter_generations.get(channel.id, 0)
        try:
            await self.activate_channel(channel)
        except _ActivationSuperseded:
            return False
        except Exception as error:
            if self._stopping or generation != self._adapter_generations.get(channel.id, 0):
                return False
            self._record_init_failure(channel.name, error, operation, emit_log=True)
            if _transient_init_failure(error) and channel.enabled:
                self._retry_state[channel.name] = _InitRetry(
                    channel_id=channel.id,
                    attempts=1,
                    next_retry_at=datetime.now(UTC) + timedelta(seconds=RETRY_BASE_SECONDS),
                )
                self._retry_tasks[channel.name] = asyncio.create_task(
                    self._retry_activation(channel, generation, operation),
                    name=f"channel-init:{channel.name}",
                )
            return False
        return True

    async def _retry_activation(
        self,
        channel: ChannelConfig,
        generation: int,
        operation: Literal["startup", "add", "update"],
    ) -> None:
        name = channel.name
        delay = RETRY_BASE_SECONDS
        try:
            while not self._stopping:
                await _sleep(delay)
                if generation != self._adapter_generations.get(channel.id, 0):
                    return
                try:
                    current = await asyncio.to_thread(
                        self._manager._store.get_channel_by_name, name
                    )
                    if current is None or current.id != channel.id or not current.enabled:
                        return
                    if self._stopping or generation != self._adapter_generations.get(channel.id, 0):
                        return
                    await self.activate_channel(current)
                except _ActivationSuperseded:
                    return
                except Exception as error:
                    transient = _transient_init_failure(error) or is_pool_unavailable(error)
                    self._record_init_failure(name, error, operation, emit_log=not transient)
                    if not transient:
                        return
                    delay = min(delay * 2, RETRY_MAX_SECONDS)
                    state = self._retry_state[name]
                    state.attempts += 1
                    state.next_retry_at = datetime.now(UTC) + timedelta(seconds=delay)
                else:
                    return
        finally:
            if self._retry_tasks.get(name) is asyncio.current_task():
                self._retry_tasks.pop(name, None)
                self._retry_state.pop(name, None)

    async def _cancel_retry(self, name: str) -> None:
        task = self._retry_tasks.get(name)
        interrupted = False
        if task is not None:
            task.cancel()
            # Drain cleanup without forwarding a second cancellation into the child.
            while not task.done():
                try:
                    await asyncio.wait([task])
                except asyncio.CancelledError:
                    interrupted = True
            with suppress(asyncio.CancelledError):
                task.result()
            if self._retry_tasks.get(name) is task:
                self._retry_tasks.pop(name, None)
        self._retry_state.pop(name, None)
        if interrupted:
            raise asyncio.CancelledError

    async def stop(self) -> None:
        """Shutdown all adapters and clear state."""
        manager = self._manager
        self._stopping = True
        tasks = list(self._retry_tasks.values())
        for task in tasks:
            task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)
        self._retry_tasks.clear()
        self._retry_state.clear()
        self._held_polls.clear()
        manager._polling_manager.stop_all()
        for name, adapter in list(manager._adapters.items()):
            try:
                await adapter.shutdown()
            except Exception as e:
                logger.exception("Error shutting down channel %r: %s", name, e)
        manager._adapters.clear()
        manager._channel_by_name.clear()
        manager._channel_init_errors.clear()
        logger.info("CommunicationsManager stopped")

    async def init_adapter(self, channel: ChannelConfig) -> BaseChannelAdapter:
        """Lookup adapter class from registry, instantiate, and initialize."""
        adapter_cls = _get_adapter_class(channel.channel_type)
        if adapter_cls is None:
            raise ValueError(f"No adapter registered for channel type {channel.channel_type!r}")
        adapter = adapter_cls()
        try:
            await self._initialize_adapter(channel, adapter)
        except BaseException:
            with suppress(Exception):
                await adapter.shutdown()
            raise
        return adapter

    async def _initialize_adapter(
        self, channel: ChannelConfig, adapter: BaseChannelAdapter
    ) -> None:
        manager = self._manager
        adapter_generation = self._adapter_generations.get(channel.id, 0)

        def on_rate_limit(duration: float, is_global: bool = False, cid: str = channel.id) -> None:
            if is_global:
                for existing_channel in manager._channel_by_name.values():
                    if existing_channel.channel_type == channel.channel_type:
                        manager._rate_limiter.set_backoff(existing_channel.id, duration)
                logger.warning(
                    "Global rate limit hit on %s, backing off ALL %s channels for %.1fs",
                    channel.name,
                    channel.channel_type,
                    duration,
                )
            else:
                manager._rate_limiter.set_backoff(cid, duration)

        adapter.set_rate_limit_callback(on_rate_limit)
        adapter.set_inbound_callback(
            lambda msgs: manager.handle_inbound_messages(channel.name, msgs)
        )

        async def update_config(values: dict[str, Any]) -> None:
            lock = self._config_update_locks.setdefault(channel.id, asyncio.Lock())
            async with lock:
                if self._adapter_generations.get(channel.id, 0) != adapter_generation:
                    logger.debug(
                        "Ignoring stale adapter configuration update",
                        extra={
                            "channel_id": channel.id,
                            "channel_name": channel.name,
                            "adapter_generation": adapter_generation,
                        },
                    )
                    return
                merged = await asyncio.to_thread(
                    manager._store.merge_channel_config, channel.id, values
                )
                if merged is None:
                    logger.warning(
                        "Ignoring adapter configuration update for missing channel",
                        extra={"channel_id": channel.id, "channel_name": channel.name},
                    )
                    return
                channel.config_json = merged
                channel.updated_at = datetime.now(UTC)

        adapter.set_config_update_callback(update_config)

        secret_refs: set[str] = set()
        for value in channel.config_json.values():
            if isinstance(value, str) and value.startswith("$secret:"):
                secret_refs.add(value)
        if channel.webhook_secret and channel.webhook_secret.startswith("$secret:"):
            secret_refs.add(channel.webhook_secret)
        secret_refs.update(_DEFAULT_CHANNEL_SECRET_REFS.get(channel.channel_type, ()))
        resolved_secret_refs: dict[str, str | None] = {}
        for ref in secret_refs:
            name = ref.removeprefix("$secret:")
            resolved = await asyncio.to_thread(manager._secret_store.get, name)
            resolved_secret_refs[ref] = resolved
            resolved_secret_refs[name] = resolved

        def resolve_secret_ref(ref: str) -> str | None:
            return resolved_secret_refs.get(ref)

        init_channel = channel_for_adapter_init(channel, adapter, manager._config.webhook_base_url)
        if init_channel.webhook_secret and init_channel.webhook_secret.startswith("$secret:"):
            resolved_webhook_secret = resolve_secret_ref(init_channel.webhook_secret)
            if resolved_webhook_secret is None:
                raise ValueError(f"Webhook secret for channel {channel.name!r} is not configured")
            init_channel = replace(init_channel, webhook_secret=resolved_webhook_secret)
        await adapter.initialize(init_channel, resolve_secret_ref)

    async def activate_channel(self, channel: ChannelConfig) -> BaseChannelAdapter:
        """Initialize a channel adapter and publish active runtime state."""
        manager = self._manager
        generation = self._adapter_generations.get(channel.id, 0)
        self._configure_rate_limit(channel, channel.config_json)
        adapter = await self.init_adapter(channel)
        try:
            if self._stopping or generation != self._adapter_generations.get(channel.id, 0):
                raise _ActivationSuperseded
            manager._adapters[channel.name] = adapter
            manager._channel_by_name[channel.name] = channel
            await manager._restore_telegram_targets(channel)
            if self._stopping or generation != self._adapter_generations.get(channel.id, 0):
                raise _ActivationSuperseded
            if channel.name == "gobby_chat" and manager._websocket_broadcast is not None:
                self.set_websocket_broadcast(manager._websocket_broadcast)
            manager._channel_init_errors.pop(channel.name, None)
            self._start_polling_if_needed(channel.name, channel, adapter)
        except BaseException:
            if manager._adapters.get(channel.name) is adapter:
                manager._adapters.pop(channel.name, None)
                manager._channel_by_name.pop(channel.name, None)
            with suppress(Exception):
                await adapter.shutdown()
            raise
        return adapter

    async def deactivate_channel(self, name: str, channel: ChannelConfig | None = None) -> None:
        """Shutdown an active adapter and clear runtime state."""
        manager = self._manager
        if channel is not None:
            self._adapter_generations[channel.id] = self._adapter_generations.get(channel.id, 0) + 1
        await self._cancel_retry(name)
        adapter = manager._adapters.pop(name, None)
        cached_channel = manager._channel_by_name.pop(name, None)
        manager._channel_init_errors.pop(name, None)
        manager._polling_manager.stop_polling(name)

        channel = channel or cached_channel
        if channel is not None:
            manager._rate_limiter.remove_channel(channel.id)

        if adapter is None:
            return

        try:
            await adapter.shutdown()
        except Exception as e:
            logger.exception("Error shutting down channel %r: %s", name, e)

    async def add_channel(
        self,
        channel_type: str,
        name: str,
        config: dict[str, Any],
        secrets: dict[str, Any] | None = None,
    ) -> ChannelConfig:
        """Create a new channel in DB and initialize its adapter."""
        manager = self._manager
        now = datetime.now(UTC)
        webhook_secret: str | None = None
        config_json = dict(config)

        if secrets:
            for key, value in secrets.items():
                if not value:
                    continue
                secret_name = _integration_secret_name(channel_type, key, name)
                await asyncio.to_thread(
                    manager._secret_store.set,
                    name=secret_name,
                    plaintext_value=str(value),
                    category="integration",
                    description=f"{channel_type} channel '{name}': {key}",
                )
                secret_ref = f"$secret:{secret_name}"
                if key == "webhook_secret":
                    webhook_secret = secret_ref
                else:
                    config_json[key] = secret_ref
        channel_config = ChannelConfig(
            id=str(uuid.uuid4()),
            channel_type=channel_type,
            name=name,
            enabled=True,
            config_json=config_json,
            created_at=now,
            updated_at=now,
            webhook_secret=webhook_secret,
        )

        await asyncio.to_thread(manager._store.create_channel, channel_config)

        if await self._activate_or_retry(channel_config, "add"):
            logger.info("Added channel %r (%s)", name, channel_type)

        return channel_config

    async def remove_channel(self, name: str) -> None:
        """Shutdown adapter and delete channel from DB."""
        manager = self._manager
        channel = manager._channel_by_name.get(name) or await asyncio.to_thread(
            manager._store.get_channel_by_name, name
        )
        if channel is None:
            raise ValueError(f"Channel {name!r} not found")

        await self.deactivate_channel(name, channel)

        try:
            await asyncio.to_thread(manager._store.delete_channel, channel.id)
            logger.info("Removed channel %r", name)
        except Exception as e:
            logger.error("Failed to delete channel %r from DB: %s", name, e)
            raise

    async def ensure_gobby_chat_channel(self) -> None:
        """Auto-create a gobby_chat channel if one doesn't already exist."""
        manager = self._manager
        channels = await asyncio.to_thread(manager._store.list_channels, enabled_only=False)
        if any(channel.channel_type == "gobby_chat" for channel in channels):
            return

        if _get_adapter_class("gobby_chat") is None:
            logger.debug("gobby_chat adapter not registered, skipping auto-create")
            return

        now = datetime.now(UTC)
        channel = ChannelConfig(
            id=str(uuid.uuid4()),
            channel_type="gobby_chat",
            name="gobby_chat",
            enabled=True,
            config_json={},
            created_at=now,
            updated_at=now,
        )
        try:
            await asyncio.to_thread(manager._store.create_channel, channel)
            logger.info("Auto-created gobby_chat channel for unified routing")
        except Exception as e:
            logger.exception("Failed to auto-create gobby_chat channel: %s", e)

    def set_websocket_broadcast(self, broadcast: Any) -> None:
        """Wire the WebSocket broadcast callable into the gobby_chat adapter."""
        from gobby.communications.adapters.gobby_chat import GobbyChatAdapter

        adapter = self._manager._adapters.get("gobby_chat")
        if isinstance(adapter, GobbyChatAdapter):
            adapter.set_broadcast(broadcast)
            logger.info("GobbyChatAdapter wired to WebSocket broadcast")

    async def update_channel(
        self, channel: ChannelConfig, secrets: dict[str, Any] | None = None
    ) -> ChannelConfig:
        """Update channel config and reconcile runtime adapter state."""
        manager = self._manager
        lock = self._config_update_locks.setdefault(channel.id, asyncio.Lock())
        async with lock:
            self._adapter_generations[channel.id] = self._adapter_generations.get(channel.id, 0) + 1
            if secrets:
                for key, value in secrets.items():
                    if not value:
                        continue
                    secret_name = _integration_secret_name(channel.channel_type, key, channel.name)
                    await asyncio.to_thread(
                        manager._secret_store.set,
                        name=secret_name,
                        plaintext_value=str(value),
                        category="integration",
                        description=f"{channel.channel_type} channel '{channel.name}': {key}",
                    )
                    secret_ref = f"$secret:{secret_name}"
                    if key == "webhook_secret":
                        channel.webhook_secret = secret_ref
                    else:
                        channel.config_json[key] = secret_ref

            channel.updated_at = datetime.now(UTC)
            updated = await asyncio.to_thread(manager._store.update_channel, channel)

            current_names = [
                name for name, cached in manager._channel_by_name.items() if cached.id == updated.id
            ]
            current_names.extend(
                name
                for name, state in self._retry_state.items()
                if state.channel_id == updated.id and name not in current_names
            )
            if updated.name not in current_names:
                current_names.append(updated.name)

            for name in current_names:
                await self.deactivate_channel(name, updated)

        if not updated.enabled:
            return updated

        await self._activate_or_retry(updated, "update")

        return updated

    def get_channel_status(self, name: str) -> dict[str, Any]:
        """Get adapter health/connected status for a channel."""
        manager = self._manager
        channel = manager._channel_by_name.get(name)
        adapter = manager._adapters.get(name)

        if channel is not None and adapter is not None:
            return {
                "name": name,
                "channel_type": channel.channel_type,
                "status": "active",
                "active": True,
                "enabled": channel.enabled,
                "supports_webhooks": adapter.supports_webhooks,
                "supports_polling": adapter.supports_polling,
                "is_polling": manager._polling_manager.is_polling(name),
                "init_error": None,
                **self.retry_status(name),
            }

        channels = manager._store.list_channels(enabled_only=False)
        db_channel = next((candidate for candidate in channels if candidate.name == name), None)
        if db_channel is None:
            return {"name": name, "status": "not_found", "active": False}

        return {
            "name": name,
            "channel_type": db_channel.channel_type,
            "status": "inactive",
            "active": False,
            "enabled": db_channel.enabled,
            "init_error": manager._channel_init_errors.get(name),
            **self.retry_status(name),
        }

    def _configure_rate_limit(self, channel: ChannelConfig, config: dict[str, Any]) -> None:
        manager = self._manager
        rate = config.get(
            "rate_limit_per_minute",
            manager._config.channel_defaults.rate_limit_per_minute,
        )
        burst = config.get(
            "burst",
            manager._config.channel_defaults.burst,
        )
        manager._rate_limiter.configure_channel(channel.id, int(rate), int(burst))

    def _start_polling_if_needed(
        self, channel_name: str, channel: ChannelConfig, adapter: BaseChannelAdapter
    ) -> None:
        manager = self._manager
        if should_poll(adapter, manager._config.webhook_base_url):
            interval = channel.config_json.get("poll_interval")
            if not self._inbound_open.is_set():
                self._held_polls[channel_name] = (adapter, interval)
                return
            manager._polling_manager.start_polling(channel_name, adapter, interval)
