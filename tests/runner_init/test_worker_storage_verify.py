"""Tests for the worker form's schema verify after its storage apply (D-14, ruling F2).

Each test runs the real open_storage_and_config on a bare runner with the storage seams
patched. The apply, the verify and the identity write record into one list, and the system
session seam raises a test-local exception, so the rest of the phase never runs. No test opens
a database or runs gdaemon.
"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from contextlib import contextmanager
from datetime import UTC, datetime
from types import SimpleNamespace
from typing import Any
from unittest.mock import MagicMock

import pytest

import gobby.runner
from gobby.config.bootstrap import BootstrapConfig
from gobby.runner_init import StartRefusal
from gobby.runner_init.storage import open_storage_and_config
from gobby.storage.schema_contract import SchemaContractError, SchemaVerifyRefusal
from gobby.worker.gate import _ACTIVE, PhaseGate, worker_gate_active

pytestmark = pytest.mark.unit

DATABASE_URL = "postgresql://localhost/gobby"
MACHINE_ID = "00000000-0000-4000-8000-000000000001"
CLOCK_QUERY = "SELECT clock_timestamp() AS started_at"
REFUSAL_TEXT = "gdaemon schema verify failed: d. Run `gobby install` to refresh gdaemon"
TRANSIENT_TEXT = "gdaemon schema verify temporarily unavailable: d"


class _StopAfterIdentity(Exception):
    """Raised by the system session seam: the storage phase stops after the identity write."""


@contextmanager
def _worker_gate() -> Iterator[None]:
    """Make a real PhaseGate the active worker gate for the body. Needs a running loop."""
    token = _ACTIVE.set(PhaseGate())
    try:
        yield
    finally:
        _ACTIVE.reset(token)


def _hub_database(calls: list[str]) -> Callable[[object], MagicMock]:
    def init_hub_database(_config: object) -> MagicMock:
        calls.append("apply")
        database = MagicMock()
        database.fetchone.side_effect = lambda query, *_args, **_kwargs: (
            {"started_at": datetime(2026, 1, 1, tzinfo=UTC)} if query == CLOCK_QUERY else None
        )
        return database

    return init_hub_database


def _verify(
    calls: list[str], urls: list[str], error: Exception | None = None
) -> Callable[[str], None]:
    def verify_schema(database_url: str) -> None:
        calls.append("verify")
        urls.append(database_url)
        if error is not None:
            raise error

    return verify_schema


def _identity(calls: list[str]) -> Callable[[object, str], str]:
    def ensure_machine_identity(_database: object, machine_id: str) -> str:
        calls.append("identity")
        return machine_id

    return ensure_machine_identity


def _stop_after_identity(_database: object) -> None:
    raise _StopAfterIdentity


def _patch_storage(
    monkeypatch: pytest.MonkeyPatch,
    calls: list[str],
    urls: list[str],
    verify_error: Exception | None = None,
) -> None:
    storage = "gobby.runner_init.storage"
    bootstrap = BootstrapConfig(database_url=DATABASE_URL)
    monkeypatch.setattr(f"{storage}.load_bootstrap", lambda *_args, **_kwargs: bootstrap)
    monkeypatch.setattr(f"{storage}.init_telemetry", MagicMock())
    monkeypatch.setattr(f"{storage}.setup_file_logging", MagicMock())
    monkeypatch.setattr(f"{storage}.get_machine_id", lambda: MACHINE_ID)
    # The headless settings file lives under the real home directory; never write it here.
    monkeypatch.setattr(f"{storage}._ensure_headless_settings", lambda: None)
    monkeypatch.setattr(f"{storage}.init_hub_database", _hub_database(calls))
    monkeypatch.setattr(f"{storage}.ensure_machine_identity", _identity(calls))
    monkeypatch.setattr(f"{storage}.ensure_local_api_key", MagicMock())
    monkeypatch.setattr(f"{storage}.ensure_system_session", _stop_after_identity)
    monkeypatch.setattr("gobby.storage.secrets.SecretStore", MagicMock())
    monkeypatch.setattr("gobby.storage.config_store.ConfigStore", MagicMock())
    monkeypatch.setattr(
        "gobby.storage.schema_contract.verify_schema", _verify(calls, urls, verify_error)
    )


def _run_storage() -> BaseException | None:
    """Run the storage phase and return what it raised, or None if it returned."""
    runner: Any = SimpleNamespace()
    try:
        open_storage_and_config(runner, None, False)
    except Exception as exc:
        return exc
    return None


async def test_worker_storage_verifies_after_apply_and_before_identity(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls: list[str] = []
    urls: list[str] = []
    _patch_storage(monkeypatch, calls, urls)

    with _worker_gate():
        raised = _run_storage()

    assert calls == ["apply", "verify", "identity"]
    assert urls == [DATABASE_URL]
    assert isinstance(raised, _StopAfterIdentity)


async def test_worker_storage_verify_refusal_is_a_start_refusal(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls: list[str] = []
    _patch_storage(monkeypatch, calls, [], SchemaVerifyRefusal(REFUSAL_TEXT))

    with _worker_gate():
        raised = _run_storage()

    assert calls == ["apply", "verify"]
    assert isinstance(raised, StartRefusal)
    assert str(raised) == REFUSAL_TEXT


async def test_worker_storage_transient_verify_failure_propagates(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls: list[str] = []
    transient = SchemaContractError(TRANSIENT_TEXT)
    _patch_storage(monkeypatch, calls, [], transient)

    with _worker_gate():
        raised = _run_storage()

    assert calls == ["apply", "verify"]
    # The transient error itself, not a refusal: the full runner exits 1 for it.
    assert raised is transient
    assert not isinstance(raised, StartRefusal)


def test_full_runner_storage_makes_no_verify_call(monkeypatch: pytest.MonkeyPatch) -> None:
    calls: list[str] = []
    _patch_storage(monkeypatch, calls, [])

    raised = _run_storage()

    assert calls == ["apply", "identity"]
    assert isinstance(raised, _StopAfterIdentity)


async def test_worker_gate_is_visible_inside_the_storage_thread() -> None:
    seen: list[bool] = []

    def probe() -> None:
        seen.append(worker_gate_active())

    with _worker_gate():
        await gobby.runner._run_blocking_startup_phase(probe)
    await gobby.runner._run_blocking_startup_phase(probe)

    assert seen == [True, False]
