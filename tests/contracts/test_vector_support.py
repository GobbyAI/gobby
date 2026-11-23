"""Shared vector support: isolated schema, call log, id normalizer and process-global reset."""

from __future__ import annotations

import asyncio
import sys
import types
import uuid

import pytest

from gobby.sessions import activity
from tests.contracts.vector_support import (
    DEFAULT_RESET,
    CallLog,
    IdNormalizer,
    InjectedFailure,
    ProcessGlobalReset,
    isolated_hub_database,
    reset_process_globals,
)

pytestmark = pytest.mark.unit

FIRST = "11111111-1111-4111-8111-111111111111"
SECOND = "22222222-2222-4222-8222-222222222222"
THIRD = "33333333-3333-4333-8333-333333333333"
STORE = "synthetic-store"
TARGET = "synthetic_vector_support_target"

KNOWN_CONTAINERS = (
    "gobby.agents.terminal_delivery._in_flight_terminal_deliveries",
    "gobby.agents.terminal_delivery._in_flight_run_deliveries",
    "gobby.agents.spawn_executor._TIMEOUT_CLEANUP_TASKS",
    "gobby.agents.spawn_executor._REAP_TASKS",
    "gobby.agents.spawn_executor_support._CODEX_PROMPT_DELIVERY_TASKS",
    "gobby.agents.team_teardown._last_refusals",
    "gobby.sessions.compact_continuation._HANDOFF_COMPACT_CONTINUATION_TASKS",
    "gobby.sessions.compact_continuation._COMPACT_BOUNDARY_WAITERS",
    "gobby.sessions.handoff_shutdown._closed_machines",
    "gobby.sessions.summarize._summary_tasks",
    "gobby.hooks.terminal_handoff_delivery._delivery_futures",
    "gobby.hooks.pending_message_reservations._reserved",
)
KNOWN_HOOKS = (
    "session_activity",
    "terminal_delivery_offload",
    "composer_ledger",
    "transcript_index_cache",
    "transcript_archive_cache",
)


def _module(monkeypatch: pytest.MonkeyPatch, **attributes: object) -> None:
    module = types.ModuleType(TARGET)
    for attribute, value in attributes.items():
        setattr(module, attribute, value)
    monkeypatch.setitem(sys.modules, TARGET, module)


@pytest.mark.integration
def test_isolated_hub_database_yields_a_migrated_schema_that_is_dropped_on_exit() -> None:
    with isolated_hub_database("vectors") as db:
        row = db.fetchone("SELECT current_schema() AS schema, to_regclass('sessions') AS tbl")
        assert row is not None, "the schema answers a query"
        schema = str(row["schema"])
        assert schema.startswith("gobby_test_"), "the schema is an isolated test schema"
        assert row["tbl"] is not None, "the schema is migrated: the sessions table exists"

    with isolated_hub_database("vectorcheck") as probe:
        left = probe.fetchone(
            "SELECT count(*) AS n FROM information_schema.schemata WHERE schema_name = %s",
            (schema,),
        )
    assert left is not None and left["n"] == 0, "the schema is dropped on exit"


def test_call_log_records_calls_in_order_with_their_arguments() -> None:
    log = CallLog()
    save = log.recorder(STORE, "save", result={"saved": 1})
    load = log.recorder(STORE, "load")

    answer = save("row", key=FIRST)
    assert answer == {"saved": 1}, "a recorder returns its scripted result"
    answer["saved"] = 2
    assert save("row", key=FIRST) == {"saved": 1}, "each call returns a fresh copy of the result"
    assert load() is None, "a recorder without a result returns None"
    entries = log.entries()
    entries.clear()
    assert log.entries() == [
        {
            "collaborator": STORE,
            "method": "save",
            "args": ["row"],
            "kwargs": {"key": FIRST},
            "outcome": "ok",
        },
        {
            "collaborator": STORE,
            "method": "save",
            "args": ["row"],
            "kwargs": {"key": FIRST},
            "outcome": "ok",
        },
        {"collaborator": STORE, "method": "load", "args": [], "kwargs": {}, "outcome": "ok"},
    ], "calls are logged in order; entries() hands out a copy"


def test_call_log_keeps_arguments_as_they_were_at_the_call() -> None:
    log = CallLog()
    save = log.recorder(STORE, "save")
    payload = {"k": 1}
    options = {"tags": [FIRST]}

    save(payload, options=options)
    payload["k"] = 2
    options["tags"].append(SECOND)

    assert log.entries() == [
        {
            "collaborator": STORE,
            "method": "save",
            "args": [{"k": 1}],
            "kwargs": {"options": {"tags": [FIRST]}},
            "outcome": "ok",
        },
    ], "a later mutation by the caller does not change the logged call"


def test_call_log_async_recorder_awaits_and_logs() -> None:
    log = CallLog()
    wake = log.async_recorder("synthetic-waker", "wake", result="delivered")

    assert asyncio.run(wake(FIRST)) == "delivered", "the coroutine returns the scripted result"
    assert log.entries() == [
        {
            "collaborator": "synthetic-waker",
            "method": "wake",
            "args": [FIRST],
            "kwargs": {},
            "outcome": "ok",
        },
    ], "the awaited call is logged"


def test_call_log_injected_failure_raises_and_is_logged_as_failed() -> None:
    log = CallLog()
    log.fail(STORE, "save", "synthetic store down")
    save = log.recorder(STORE, "save", result=1)
    load = log.recorder(STORE, "load", result=2)

    with pytest.raises(InjectedFailure, match="synthetic store down"):
        save("row")
    assert load() == 2, "other methods of the collaborator still answer"
    assert [entry["outcome"] for entry in log.entries()] == ["failed", "ok"], (
        "the failed call is logged before the raise"
    )


def test_id_normalizer_numbers_uuids_by_first_appearance() -> None:
    normalizer = IdNormalizer()
    value = {
        "runs": [FIRST, SECOND],
        "parent": FIRST.upper(),
        "child": uuid.UUID(THIRD),
        "count": 3,
        "label": "not-a-uuid",
        "missing": None,
    }

    assert normalizer.normalize(value) == {
        "runs": ["@uuid:1@", "@uuid:2@"],
        "parent": "@uuid:1@",
        "child": "@uuid:3@",
        "count": 3,
        "label": "not-a-uuid",
        "missing": None,
    }, "ordinals follow first appearance, case-insensitively, across strings and UUIDs"
    assert normalizer.normalize([SECOND]) == ["@uuid:2@"], "ordinals persist across calls"


def test_id_normalizer_rewrites_uuids_in_text_and_keys() -> None:
    normalizer = IdNormalizer()

    assert normalizer.normalize({FIRST: f"run {SECOND} of {FIRST}"}) == {
        "@uuid:1@": "run @uuid:2@ of @uuid:1@"
    }, "a key is visited before its value and substrings are replaced"


def test_id_normalizer_alias_names_a_seeded_id_without_an_ordinal() -> None:
    normalizer = IdNormalizer()
    normalizer.alias(FIRST, "session")

    assert normalizer.normalize([FIRST, SECOND, f"for {FIRST}"]) == [
        "@session@",
        "@uuid:1@",
        "for @session@",
    ], "an aliased id is written as its alias and takes no ordinal"


@pytest.mark.parametrize(
    ("value", "kind"),
    [({FIRST}, "set"), (frozenset({FIRST}), "frozenset"), (FIRST.encode(), "bytes")],
)
def test_id_normalizer_refuses_values_outside_its_json_shape(value: object, kind: str) -> None:
    normalizer = IdNormalizer()

    with pytest.raises(TypeError, match=f"cannot normalize a {kind} value"):
        normalizer.normalize({"ids": value})


def test_process_global_reset_clears_containers_and_runs_hooks_in_order(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    state: dict[str, int] = {"key": 1}
    seen = {FIRST}
    _module(monkeypatch, STATE=state, SEEN=seen)
    calls: list[str] = []
    reset = ProcessGlobalReset()
    reset.register_container(TARGET, "STATE")
    reset.register_hook("synthetic-hook", lambda: calls.append("hook"))
    reset.register_container(TARGET, "SEEN")

    names = reset.reset()

    assert names == [f"{TARGET}.STATE", "synthetic-hook", f"{TARGET}.SEEN"], (
        "reset names follow registration order"
    )
    assert reset.names() == names, "names() lists the registered names"
    assert state == {} and seen == set(), "containers are cleared in place"
    assert calls == ["hook"], "each hook runs once per reset"


@pytest.mark.parametrize("attribute", ["MISSING", "FROZEN"])
def test_process_global_reset_refuses_a_missing_or_unclearable_global(
    monkeypatch: pytest.MonkeyPatch, attribute: str
) -> None:
    _module(monkeypatch, FROZEN=(FIRST,))
    reset = ProcessGlobalReset()
    reset.register_container(TARGET, attribute)

    with pytest.raises(ValueError, match=f"{TARGET}.{attribute}"):
        reset.reset()


def test_default_reset_clears_the_known_process_globals() -> None:
    activity.record_session_activity("synthetic-session")
    try:
        names = reset_process_globals()
        assert activity.last_session_activity("synthetic-session") is None, (
            "the default reset clears a dirtied process global"
        )
    finally:
        activity.clear_trackers("synthetic-session")

    assert names == DEFAULT_RESET.names(), "the default reset returns its registered names"
    assert set(KNOWN_CONTAINERS) | set(KNOWN_HOOKS) <= set(names), (
        "the default reset covers every known process global"
    )
