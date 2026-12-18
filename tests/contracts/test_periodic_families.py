"""Cases for the family groups: model metadata, capability refresh, OAuth keepalive, code index.

The model metadata and capability refresh cases in ``periodic/cases/families.json`` record
the original loop on one retained instance and replay the group through the worker facade on
a fresh schema, observed live. The direct tests drive ``periodic.schedule``, ``start`` and
``poll`` to read each segment's ``finished`` reply, to check each group's config and
dependency gates in both states, and to count the OAuth keepalive and code-index callees per
iteration against the original loop.

Every external edge is faked at a seam the loop already has: the loop module's
``fetch_models_async`` for the model registry, injected collectors for capability refresh, the
MCP manager's ``mcp_db_manager`` for the keepalive and the code-index context's ``run_db``.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
from collections.abc import AsyncIterator, Callable, Iterator, Mapping
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from unittest import mock

import pytest

from gobby import runner_lifecycle_subsystems, runner_model_metadata_refresh
from gobby.code_index import bm25_health
from gobby.code_index import maintenance as code_index_maintenance
from gobby.config.app import DaemonConfig
from gobby.llm import model_registry
from gobby.llm.model_registry import ModelInfo
from gobby.mcp_proxy import oauth_keepalive
from gobby.memory.falkor_client import FalkorClient
from gobby.providers.capabilities.collectors.base import SourceSpec
from gobby.providers.capabilities.models import ProviderSnapshot
from gobby.providers.capabilities.refresh import CapabilityRefreshCoordinator
from gobby.providers.capabilities.store import ProviderCapabilityStore
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.hub.write_fence import RawRoute
from gobby.worker.gate import owner_scope
from gobby.worker.periodic import families, runtime, steps
from tests import falkordb_fakes
from tests.config_runtime_helpers import static_runtime_capture
from tests.contracts import periodic_corpus
from tests.contracts.periodic_corpus import IsShutdownRequested, LoopRun, Sleep
from tests.contracts.recorder_v3 import RunDatabase
from tests.falkordb_fakes import FalkorEdge

PERIODIC = Path(__file__).parent / "periodic"
CASES: dict[str, Any] = json.loads((PERIODIC / "cases" / "families.json").read_text())
LOOP_LIST: dict[str, Any] = json.loads((PERIODIC / "loop_list.json").read_text())
MODEL_METADATA = "model-metadata-refresh"
CAPABILITY_REFRESH = "provider-capability-refresh"
OAUTH_KEEPALIVE = "mcp-oauth-keepalive"
CODE_INDEX = "code-index-maintenance"
SERVICE_HEALTH = "service-health"
HUB_ONLY_GROUPS = (MODEL_METADATA, CAPABILITY_REFRESH, CODE_INDEX, SERVICE_HEALTH)
FAMILY_GROUPS = (MODEL_METADATA, CAPABILITY_REFRESH, OAUTH_KEEPALIVE, CODE_INDEX, SERVICE_HEALTH)

GENERATION = 1
FINISH_BOUND_SECONDS = 60.0
POLL_SECONDS = 0.01
CAPABILITY_PROVIDER = "claude"
CAPABILITY_SOURCE = "synthetic-capability-source"
CAPABILITY_FAILURE = "synthetic capability source unavailable"
AUDIT_FAILURE = "synthetic coverage audit failure"
FETCH_FAILURE = "synthetic registry fetch failure"
BM25_FAILURE = "synthetic BM25 index invalid"
SERVER_LIST_FAILURE = "synthetic server list failure"
PROJECT_LIST_FAILURE = "synthetic project list failure"
CODE_INDEX_INTERVAL_SECONDS = 900
SYNTHETIC_PROJECT = "5a1f0000-0000-4000-8000-0000000000d1"
SYNTHETIC_ROOT = "/nonexistent/synthetic-index-root"
SYNTHETIC_DATABASE_URL = "postgresql://synthetic@127.0.0.1:1/synthetic"
HEALTHY_BM25_VERIFICATION: dict[str, Any] = {
    "verified_at": "2026-01-01T00:00:00+00:00",
    "healthy": True,
}

Hub = tuple[RunDatabase, PostgresHubDatabase]


def loop_list_group(name: str) -> dict[str, Any]:
    return next(entry for entry in LOOP_LIST["groups"] if entry["group"] == name)


class LoopStopped(Exception):
    """Raised by a test sleep to end an original loop that has no shutdown check."""


def asyncio_with_sleep(sleep: Callable[[float], Any]) -> SimpleNamespace:
    """A copy of the ``asyncio`` module namespace whose ``sleep`` is ``sleep``.

    A loop module's ``asyncio`` name is patched with it, so the harness's own sleeps and
    every other module are untouched.
    """
    shim = SimpleNamespace(
        **{name: getattr(asyncio, name) for name in dir(asyncio) if not name.startswith("_")}
    )
    shim.sleep = sleep
    return shim


def effect_counts(iteration: Mapping[str, Mapping[str, list[Any]]]) -> dict[str, int]:
    return {
        table: len(delta["added"]) + len(delta["removed"]) + len(delta["changed"])
        for table, delta in iteration.items()
    }


# Owners.


def owner_of(
    *,
    database: object = None,
    config: DaemonConfig | None = None,
    run_mode: str = "hub",
    coverage_auditor: object = None,
    capability_service: object = None,
    mcp_manager: object = None,
    code_indexer: object = None,
    bm25_verification: dict[str, Any] | None = HEALTHY_BM25_VERIFICATION,
) -> SimpleNamespace:
    """The worker owner, holding each long-lived instance where the runner holds it.

    ``bm25_verification`` is the runner's BM25 record; ``None`` means no check has run yet.
    """
    active = config if config is not None else DaemonConfig()
    return SimpleNamespace(
        startup_config=SimpleNamespace(database_url=SYNTHETIC_DATABASE_URL),
        code_index_bm25_verification=(
            None if bm25_verification is None else dict(bm25_verification)
        ),
        degraded_services=set(),
        database=database,
        config_runtime=SimpleNamespace(capture=static_runtime_capture(active)),
        bootstrap_config=SimpleNamespace(run_mode=lambda: run_mode),
        http_server=SimpleNamespace(
            services=SimpleNamespace(
                model_metadata_coverage_auditor=coverage_auditor,
                provider_capability_service=capability_service,
            )
        ),
        mcp_proxy=mcp_manager,
        code_indexer=code_indexer,
        text_generation_service=None,
    )


@dataclass(frozen=True)
class Scheduled:
    """This generation's segment plans and first runs, as ``periodic.schedule`` returned them."""

    plans: dict[str, tuple[int, ...]]
    first_runs_ms: dict[str, int]

    async def run_attempt(self, group: str, seq: int) -> list[dict[str, Any]]:
        """Run attempt ``seq`` of ``group`` segment by segment; return each ``finished``."""
        attempt = f"{GENERATION}:{group}:{seq}"
        finished: list[dict[str, Any]] = []
        for segment in self.plans[group]:
            reply = await runtime.periodic_start(
                group=group, attempt=attempt, segment=segment, deadline_ms=None
            )
            async with asyncio.timeout(FINISH_BOUND_SECONDS):
                while reply["status"] != "finished":
                    await asyncio.sleep(POLL_SECONDS)
                    reply = await runtime.periodic_poll(
                        group=group, attempt=attempt, segment=segment
                    )
            finished.append(reply)
            if reply["skip_rest"]:
                break
        return finished


@contextlib.asynccontextmanager
async def scheduled(owner: object) -> AsyncIterator[Scheduled]:
    """``periodic.schedule`` for this generation with only this module's groups built."""
    with mock.patch.object(steps, "build_groups", families.groups):
        with owner_scope(owner):
            reply = await runtime.periodic_schedule(generation=GENERATION, bound_natives=())
    groups = reply["groups"]
    assert isinstance(groups, list)
    try:
        yield Scheduled(
            plans={
                entry["group"]: tuple(segment["segment"] for segment in entry["segments"])
                for entry in groups
            },
            first_runs_ms={entry["group"]: entry["first_run_ms"] for entry in groups},
        )
    finally:
        await runtime.close_current()


async def built_groups(owner: object) -> set[str]:
    async with scheduled(owner) as plan:
        return set(plan.plans)


# Model metadata refresh.


def model_infos(batch: list[dict[str, Any]]) -> list[ModelInfo]:
    return [
        ModelInfo(
            id=model["id"],
            name=model["id"],
            context_length=model["context_length"],
            max_completion_tokens=None,
        )
        for model in batch
    ]


@dataclass
class RegistryFetch:
    """The model registry edge: one fetched batch per call, in order; ``None`` raises."""

    batches: list[list[dict[str, Any]] | None]
    calls: int = 0

    async def __call__(self) -> list[ModelInfo]:
        batch = self.batches[self.calls]
        self.calls += 1
        if batch is None:
            raise RuntimeError(FETCH_FAILURE)
        return model_infos(batch)


@contextlib.contextmanager
def registry_fetch(batches: list[list[dict[str, Any]] | None]) -> Iterator[RegistryFetch]:
    """Fake the registry fetch where the loop module and the registry module expose it."""
    fetch = RegistryFetch(batches=batches)
    with (
        mock.patch.object(runner_model_metadata_refresh, "fetch_models_async", fetch),
        mock.patch.object(model_registry, "fetch_models_async", fetch),
    ):
        yield fetch


def cached_models(db: PostgresHubDatabase) -> list[str]:
    return [row["model"] for row in db.fetchall("SELECT model FROM model_metadata ORDER BY model")]


@dataclass
class CountingAuditor:
    """The coverage auditor edge: counts each audit, and fails each one when ``failing``."""

    failing: bool = False
    audits: int = 0

    async def audit_async(self) -> None:
        self.audits += 1
        if self.failing:
            raise RuntimeError(AUDIT_FAILURE)


def auditor_for(kind: str | None) -> CountingAuditor | None:
    return None if kind is None else CountingAuditor(failing=kind == "failing")


def audit_count(auditor: CountingAuditor | None) -> int:
    return 0 if auditor is None else auditor.audits


def seed_model_metadata(db: PostgresHubDatabase, rows: list[dict[str, Any]]) -> None:
    for row in rows:
        db.execute(
            "INSERT INTO model_metadata (model, context_length) VALUES (%s, %s)",
            (row["model"], row["context_length"]),
        )


@pytest.fixture
def fresh_hub(postgres_database_url: str) -> Iterator[Callable[[], Hub]]:
    """Open fresh migrated schemas; each is dropped at teardown."""
    with contextlib.ExitStack() as stack:

        def open_one() -> Hub:
            run = stack.enter_context(
                periodic_corpus.isolated_periodic_database(postgres_database_url)
            )
            db = PostgresHubDatabase(run.url)
            stack.callback(db.close)
            return run, db

        yield open_one


def recorded_model_metadata_run(
    db: PostgresHubDatabase, auditor: CountingAuditor | None
) -> LoopRun:
    """The original ``model_metadata_refresh_loop``, its sleep given to the harness."""

    async def run(is_shutdown_requested: IsShutdownRequested, sleep: Sleep) -> None:
        shim = asyncio_with_sleep(sleep)
        with mock.patch.object(runner_model_metadata_refresh, "asyncio", shim):
            await runner_model_metadata_refresh.model_metadata_refresh_loop(
                db, is_shutdown_requested, coverage_auditor=cast(Any, auditor)
            )

    return run


MODEL_METADATA_CASES = CASES["groups"][MODEL_METADATA]
MODEL_METADATA_PARAMS = [
    pytest.param(case, id=case["name"]) for case in MODEL_METADATA_CASES["cases"]
]


@pytest.mark.parametrize("case", MODEL_METADATA_PARAMS)
async def test_model_metadata_case_replays_equal(
    case: dict[str, Any], fresh_hub: Callable[[], Hub]
) -> None:
    watches = MODEL_METADATA_CASES["watches"]
    recording_run, recording_db = fresh_hub()
    seed_model_metadata(recording_db, case["seed"])
    recording_auditor = auditor_for(case["auditor"])
    with registry_fetch(case["fetches"]) as recording_fetch:
        recorded = await periodic_corpus.record_loop(
            recording_run,
            recorded_model_metadata_run(recording_db, recording_auditor),
            iterations=case["iterations"],
            watches=watches,
        )
    replay_run, replay_db = fresh_hub()
    seed_model_metadata(replay_db, case["seed"])
    replay_auditor = auditor_for(case["auditor"])

    with registry_fetch(case["fetches"]) as replay_fetch:
        observed = await periodic_corpus.replay_group(
            replay_run,
            families.groups,
            group=MODEL_METADATA,
            iterations=case["iterations"],
            watches=watches,
            owner=owner_of(database=replay_db, coverage_auditor=replay_auditor),
        )

    assert [effect_counts(iteration) for iteration in recorded] == case["effects"]
    assert recording_fetch.calls == case["iterations"]
    assert audit_count(recording_auditor) == case["audits"]
    assert periodic_corpus.diff_iterations(recorded, observed) == []
    assert observed == recorded
    assert replay_fetch.calls == case["iterations"]
    assert audit_count(replay_auditor) == case["audits"]
    if case["control"] is not None:
        # The zero-effect case's positive control: one iteration that fetches a writable
        # model, on the replay schema the case left behind.
        with registry_fetch(case["control"]["fetches"]):
            control = await periodic_corpus.replay_group(
                replay_run,
                families.groups,
                group=MODEL_METADATA,
                iterations=1,
                watches=watches,
                owner=owner_of(database=replay_db, coverage_auditor=CountingAuditor()),
            )
        assert [effect_counts(iteration) for iteration in control] == [case["control"]["effects"]]


async def test_model_metadata_audit_failure_is_caught_and_the_delay_is_a_day(
    fresh_hub: Callable[[], Hub],
) -> None:
    _, db = fresh_hub()
    auditor = CountingAuditor(failing=True)
    batches: list[list[dict[str, Any]] | None] = [
        [{"id": "synthetic-model-a", "context_length": 1000}]
    ]

    with registry_fetch(batches) as fetch:
        async with scheduled(owner_of(database=db, coverage_auditor=auditor)) as plan:
            finished = await plan.run_attempt(MODEL_METADATA, 1)

    assert fetch.calls == 1
    assert auditor.audits == 1
    assert [reply["ok"] for reply in finished] == [True]
    assert finished[-1]["next_delay_ms"] == loop_list_group(MODEL_METADATA)["cadence"]["next_ms"]
    assert finished[-1]["next_delay_ms"] == (
        runner_model_metadata_refresh.MODEL_METADATA_REFRESH_INTERVAL_SECONDS * 1000
    )


async def test_model_metadata_fetch_raise_fails_the_attempt_and_the_next_one_fetches_again(
    fresh_hub: Callable[[], Hub],
) -> None:
    # The group calls the registry module's name; the loop's callee is that same function.
    loop_callee = vars(runner_model_metadata_refresh)["fetch_models_async"]
    assert loop_callee is model_registry.fetch_models_async
    _, db = fresh_hub()
    seed_model_metadata(db, [{"model": "synthetic-cached-model", "context_length": 500}])
    auditor = CountingAuditor()
    batches: list[list[dict[str, Any]] | None] = [
        None,
        [{"id": "synthetic-model-a", "context_length": 1000}],
    ]

    with registry_fetch(batches) as fetch:
        async with scheduled(owner_of(database=db, coverage_auditor=auditor)) as plan:
            failed = await plan.run_attempt(MODEL_METADATA, 1)
            after_failure = (fetch.calls, auditor.audits, cached_models(db))
            refreshed = await plan.run_attempt(MODEL_METADATA, 2)

    assert after_failure == (1, 0, ["synthetic-cached-model"])
    assert [(reply["ok"], reply["skip_rest"]) for reply in failed] == [(False, True)]
    assert FETCH_FAILURE in failed[-1]["error"]
    assert failed[-1]["next_delay_ms"] == loop_list_group(MODEL_METADATA)["cadence"]["next_ms"]
    assert (fetch.calls, auditor.audits, cached_models(db)) == (2, 1, ["synthetic-model-a"])
    assert [reply["ok"] for reply in refreshed] == [True]


# Provider capability refresh.


@dataclass
class FailingCollector:
    """A synthetic collector for a supported provider whose one required source fails."""

    provider: str = CAPABILITY_PROVIDER
    sources: tuple[SourceSpec, ...] = (SourceSpec(CAPABILITY_SOURCE, None, True),)
    collects: int = 0

    async def collect(self) -> ProviderSnapshot:
        self.collects += 1
        raise RuntimeError(CAPABILITY_FAILURE)


def capability_refresher(
    db: PostgresHubDatabase, collector: FailingCollector, sleep: Sleep = asyncio.sleep
) -> CapabilityRefreshCoordinator:
    """The refresh service wired as ``runner_init/servers.py`` wires it, with ``collector`` only."""
    return CapabilityRefreshCoordinator(
        ProviderCapabilityStore(db),
        provider_collectors={collector.provider: collector},
        sleep=sleep,
    )


CAPABILITY_CASES = CASES["groups"][CAPABILITY_REFRESH]
CAPABILITY_PARAMS = [pytest.param(case, id=case["name"]) for case in CAPABILITY_CASES["cases"]]


@pytest.mark.parametrize("case", CAPABILITY_PARAMS)
async def test_capability_refresh_case_replays_equal(
    case: dict[str, Any], fresh_hub: Callable[[], Hub]
) -> None:
    watches = CAPABILITY_CASES["watches"]
    recording_run, recording_db = fresh_hub()
    recording_collector = FailingCollector()

    async def run(is_shutdown_requested: IsShutdownRequested, sleep: Sleep) -> None:
        await capability_refresher(recording_db, recording_collector, sleep).run(
            is_shutdown_requested
        )

    recorded = await periodic_corpus.record_loop(
        recording_run, run, iterations=case["iterations"], watches=watches
    )
    replay_run, replay_db = fresh_hub()
    replay_collector = FailingCollector()

    observed = await periodic_corpus.replay_group(
        replay_run,
        families.groups,
        group=CAPABILITY_REFRESH,
        iterations=case["iterations"],
        watches=watches,
        owner=owner_of(capability_service=capability_refresher(replay_db, replay_collector)),
    )

    assert [effect_counts(iteration) for iteration in recorded] == case["effects"]
    assert recording_collector.collects == case["collects"]
    assert periodic_corpus.diff_iterations(recorded, observed) == []
    assert observed == recorded
    assert replay_collector.collects == case["collects"]


@pytest.mark.parametrize(
    "gate",
    ["refresh-disabled", "service-missing"],
)
async def test_capability_refresh_gate_withholds_the_group(
    gate: str, fresh_hub: Callable[[], Hub]
) -> None:
    _, db = fresh_hub()
    enabled = owner_of(capability_service=capability_refresher(db, FailingCollector()))
    gated = (
        owner_of(
            config=DaemonConfig(provider_capabilities={"refresh_enabled": False}),
            capability_service=capability_refresher(db, FailingCollector()),
        )
        if gate == "refresh-disabled"
        else owner_of(capability_service=None)
    )

    enabled_groups = await built_groups(enabled)
    gated_groups = await built_groups(gated)

    assert CAPABILITY_REFRESH in enabled_groups
    assert CAPABILITY_REFRESH not in gated_groups


async def test_capability_refresh_runs_every_collector_once_per_iteration(
    fresh_hub: Callable[[], Hub],
) -> None:
    _, db = fresh_hub()
    collector = FailingCollector()

    async with scheduled(owner_of(capability_service=capability_refresher(db, collector))) as plan:
        first = await plan.run_attempt(CAPABILITY_REFRESH, 1)
        after_first = collector.collects
        second = await plan.run_attempt(CAPABILITY_REFRESH, 2)

    assert (after_first, collector.collects) == (1, 2)
    assert [reply["ok"] for reply in (*first, *second)] == [True, True]
    assert second[-1]["next_delay_ms"] == loop_list_group(CAPABILITY_REFRESH)["cadence"]["next_ms"]


async def test_node_mode_withholds_the_hub_only_family_groups(
    fresh_hub: Callable[[], Hub],
) -> None:
    _, db = fresh_hub()

    def owner(run_mode: str) -> SimpleNamespace:
        return owner_of(
            database=db,
            run_mode=run_mode,
            capability_service=capability_refresher(db, FailingCollector()),
            mcp_manager=KeepaliveManager(),
            code_indexer=CodeIndexContext(),
        )

    hub_groups = await built_groups(owner("hub"))
    node_groups = await built_groups(owner("node"))

    assert hub_groups == set(FAMILY_GROUPS)
    assert node_groups == {OAUTH_KEEPALIVE}
    assert all(loop_list_group(name)["gates"]["hub_only"] for name in HUB_ONLY_GROUPS)
    # Code-index maintenance starts only after the BM25 startup phase, which node mode skips.
    assert "code_index_bm25" in runner_lifecycle_subsystems.HUB_ONLY_STARTUP_PHASES


# MCP OAuth keepalive.


@dataclass
class ServerRegistry:
    """The manager's ``mcp_db_manager``: counts each server listing, and can fail it."""

    failing: bool = False
    listings: int = 0
    db: object = None

    def list_all_servers(self, include_disabled: bool = False) -> list[object]:
        self.listings += 1
        if self.failing:
            raise RuntimeError(SERVER_LIST_FAILURE)
        return []


@dataclass
class KeepaliveManager:
    """The MCP manager as the keepalive pass reads it."""

    mcp_db_manager: ServerRegistry = field(default_factory=ServerRegistry)


async def original_keepalive_listings(iterations: int) -> list[int]:
    """The server listings each iteration of the original ``oauth_keepalive_loop`` makes."""
    manager = KeepaliveManager()
    per_iteration: list[int] = []

    async def sleep(_seconds: float) -> None:
        per_iteration.append(manager.mcp_db_manager.listings - sum(per_iteration))
        if len(per_iteration) >= iterations:
            raise LoopStopped

    with mock.patch.object(oauth_keepalive, "asyncio", asyncio_with_sleep(sleep)):
        with contextlib.suppress(LoopStopped):
            await oauth_keepalive.oauth_keepalive_loop(manager)
    return per_iteration


async def test_oauth_keepalive_runs_exactly_once_per_iteration() -> None:
    expected = await original_keepalive_listings(2)
    manager = KeepaliveManager()

    async with scheduled(owner_of(mcp_manager=manager)) as plan:
        first = await plan.run_attempt(OAUTH_KEEPALIVE, 1)
        after_first = manager.mcp_db_manager.listings
        second = await plan.run_attempt(OAUTH_KEEPALIVE, 2)

    assert expected == [1, 1]
    assert [after_first, manager.mcp_db_manager.listings - after_first] == expected
    assert [reply["ok"] for reply in (*first, *second)] == [True, True]
    assert second[-1]["next_delay_ms"] == oauth_keepalive.KEEPALIVE_TICK_SECONDS * 1000
    assert second[-1]["next_delay_ms"] == loop_list_group(OAUTH_KEEPALIVE)["cadence"]["next_ms"]


async def test_oauth_keepalive_pass_failure_is_caught_and_the_next_iteration_runs() -> None:
    manager = KeepaliveManager(mcp_db_manager=ServerRegistry(failing=True))

    async with scheduled(owner_of(mcp_manager=manager)) as plan:
        failed = await plan.run_attempt(OAUTH_KEEPALIVE, 1)
        manager.mcp_db_manager.failing = False
        after = await plan.run_attempt(OAUTH_KEEPALIVE, 2)

    assert manager.mcp_db_manager.listings == 2
    assert [reply["ok"] for reply in (*failed, *after)] == [True, True]


# Service health.


@pytest.fixture(autouse=True)
def falkordb(monkeypatch: pytest.MonkeyPatch) -> FalkorEdge:
    """No test here reaches the graph service: every client builds on the fake package."""
    return falkordb_fakes.install(monkeypatch)


def graph_config(password: str | None = "synthetic-graph-password") -> DaemonConfig:
    config = DaemonConfig()
    config.databases.falkordb.password = password
    return config


async def never_answers(_client: FalkorClient) -> bool:
    """A hung graph service: the connection is up and no reply ever comes."""
    await asyncio.Event().wait()
    return True


async def test_service_health_marks_an_unanswered_ping_and_clears_it_on_recovery() -> None:
    owner = owner_of(config=graph_config())
    ping = mock.AsyncMock(side_effect=[False, True])

    with mock.patch.object(FalkorClient, "ping", ping):
        async with scheduled(owner) as plan:
            assert SERVICE_HEALTH in plan.plans, "the worker serves the service-health group"
            failed = await plan.run_attempt(SERVICE_HEALTH, 1)
            after_failure = set(owner.degraded_services)
            recovered = await plan.run_attempt(SERVICE_HEALTH, 2)

    assert after_failure == {"falkordb"}
    assert owner.degraded_services == set()
    assert [reply["ok"] for reply in (*failed, *recovered)] == [True, True]
    cadence = loop_list_group(SERVICE_HEALTH)["cadence"]["next_ms"]
    assert [failed[-1]["next_delay_ms"], recovered[-1]["next_delay_ms"]] == [cadence, cadence]


async def test_service_health_marks_a_hung_graph_service_within_its_bound(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    bound = getattr(families, "GRAPH_PING_TIMEOUT_SECONDS", None)
    assert bound is not None, "the graph ping has a bound"
    assert 0 < bound <= 5
    monkeypatch.setattr(families, "GRAPH_PING_TIMEOUT_SECONDS", 0.05)
    owner = owner_of(config=graph_config())

    with mock.patch.object(FalkorClient, "ping", never_answers):
        async with scheduled(owner) as plan:
            finished = await plan.run_attempt(SERVICE_HEALTH, 1)

    assert owner.degraded_services == {"falkordb"}
    assert [reply["ok"] for reply in finished] == [True]


@pytest.mark.parametrize(
    "ping", [never_answers, mock.AsyncMock(return_value=True)], ids=["hung", "answers"]
)
async def test_service_health_marks_by_its_bound_when_the_client_never_closes(
    monkeypatch: pytest.MonkeyPatch, ping: Callable[..., Any]
) -> None:
    monkeypatch.setattr(families, "GRAPH_PING_TIMEOUT_SECONDS", 0.05)
    owner = owner_of(config=graph_config())
    release = asyncio.Event()

    async def close(_client: FalkorClient) -> None:
        # Like the client's own cleanup, it waits again after a cancellation.
        while not release.is_set():
            with contextlib.suppress(asyncio.CancelledError):
                await release.wait()

    with (
        mock.patch.object(FalkorClient, "ping", ping),
        mock.patch.object(FalkorClient, "close", close),
    ):
        async with scheduled(owner) as plan:
            attempt = asyncio.create_task(plan.run_attempt(SERVICE_HEALTH, 1))
            done, _ = await asyncio.wait({attempt}, timeout=5)
            marked = set(owner.degraded_services)
            release.set()
            finished = await attempt

    assert done == {attempt}, "the step ends at its bound"
    assert marked == {"falkordb"}
    assert [reply["ok"] for reply in finished] == [True]


async def test_service_health_keeps_one_probe_while_the_last_one_is_still_closing(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(families, "GRAPH_PING_TIMEOUT_SECONDS", 0.05)
    owner = owner_of(config=graph_config())
    ping = mock.AsyncMock(return_value=True)
    release, closed = asyncio.Event(), asyncio.Event()

    async def close(_client: FalkorClient) -> None:
        while not release.is_set():
            with contextlib.suppress(asyncio.CancelledError):
                await release.wait()
        closed.set()

    with (
        mock.patch.object(FalkorClient, "ping", ping),
        mock.patch.object(FalkorClient, "close", close),
    ):
        async with scheduled(owner) as plan:
            try:
                await plan.run_attempt(SERVICE_HEALTH, 1)
                stuck = await plan.run_attempt(SERVICE_HEALTH, 2)
                while_stuck = (ping.await_count, set(owner.degraded_services))
            finally:
                release.set()
            async with asyncio.timeout(FINISH_BOUND_SECONDS):
                await closed.wait()
            recovered = await plan.run_attempt(SERVICE_HEALTH, 3)

    assert while_stuck == (1, {"falkordb"}), "the second attempt opens no second probe"
    assert ping.await_count == 2, "a closed probe lets the next attempt ping again"
    assert owner.degraded_services == set()
    assert [reply["ok"] for reply in (*stuck, *recovered)] == [True, True]


async def test_service_health_keeps_one_probe_while_the_client_is_still_being_built(
    monkeypatch: pytest.MonkeyPatch, falkordb: FalkorEdge
) -> None:
    """The client's build blocks in a thread; the bound still holds and no second probe opens."""
    bound = families.GRAPH_PING_TIMEOUT_SECONDS
    monkeypatch.setattr(families, "GRAPH_PING_TIMEOUT_SECONDS", 0.05)
    owner = owner_of(config=graph_config())
    falkordb.stall()

    async with scheduled(owner) as plan:
        try:
            first = await plan.run_attempt(SERVICE_HEALTH, 1)
            stuck = await plan.run_attempt(SERVICE_HEALTH, 2)
            while_stuck = (len(falkordb.build_threads), set(owner.degraded_services))
            probes = set(families._GRAPH_PINGS)
        finally:
            falkordb.release.set()
        if probes:
            # The probe's own done callback, added first, releases its slot before this wakes.
            await asyncio.wait(probes, timeout=FINISH_BOUND_SECONDS)
        # The recovering probe builds in a thread too, so it gets the real bound.
        monkeypatch.setattr(families, "GRAPH_PING_TIMEOUT_SECONDS", bound)
        recovered = await plan.run_attempt(SERVICE_HEALTH, 3)

    assert while_stuck == (1, {"falkordb"}), "the second attempt opens no second probe"
    assert falkordb.builds[0].closed is True, "the probe closes what its build made"
    assert len(falkordb.build_threads) == 2, "a finished probe lets the next attempt build again"
    assert owner.degraded_services == set()
    assert [reply["ok"] for reply in (*first, *stuck, *recovered)] == [True, True, True]


async def test_service_health_logs_a_failed_ping_without_the_client_error(
    caplog: pytest.LogCaptureFixture,
) -> None:
    owner = owner_of(config=graph_config())
    ping = mock.AsyncMock(side_effect=RuntimeError("AUTH synthetic-graph-password"))
    caplog.set_level("DEBUG")

    with mock.patch.object(FalkorClient, "ping", ping):
        async with scheduled(owner) as plan:
            await plan.run_attempt(SERVICE_HEALTH, 1)

    assert owner.degraded_services == {"falkordb"}
    assert "RuntimeError" in caplog.text
    assert "synthetic-graph-password" not in caplog.text


async def test_service_health_leaves_other_marks_alone() -> None:
    owner = owner_of(config=graph_config())
    owner.degraded_services.update({"falkordb", "gterm_host"})

    with mock.patch.object(FalkorClient, "ping", mock.AsyncMock(return_value=True)):
        async with scheduled(owner) as plan:
            assert SERVICE_HEALTH in plan.plans, "the worker serves the service-health group"
            await plan.run_attempt(SERVICE_HEALTH, 1)

    assert owner.degraded_services == {"gterm_host"}


async def test_service_health_does_not_ping_an_unconfigured_graph_service() -> None:
    owner = owner_of(config=graph_config(password=None))
    ping = mock.AsyncMock(return_value=False)

    with mock.patch.object(FalkorClient, "ping", ping):
        async with scheduled(owner) as plan:
            assert SERVICE_HEALTH in plan.plans, "the worker serves the service-health group"
            finished = await plan.run_attempt(SERVICE_HEALTH, 1)

    ping.assert_not_awaited()
    assert owner.degraded_services == set()
    assert [reply["ok"] for reply in finished] == [True]


# Code-index maintenance.


@dataclass
class IndexStorage:
    """The code-index storage the maintenance pass reads, with one unregistered project."""

    failing: bool = False

    def list_projection_cleanup_pending(self, limit: int) -> list[object]:
        return []

    def list_indexed_projects(self) -> list[object]:
        if self.failing:
            raise RuntimeError(PROJECT_LIST_FAILURE)
        return [SimpleNamespace(id=SYNTHETIC_PROJECT, root_path=SYNTHETIC_ROOT)]

    def get_registry_project(self, project_id: str) -> tuple[bool, bool]:
        return (False, False)

    def delete_project_index(self, project_id: str) -> None:
        return None

    def list_orphaned_index_projects(self) -> list[str]:
        return []

    def graph_listing_maintenance_targets(self, active_local_ids: list[str]) -> list[str]:
        return []


@dataclass
class CodeIndexContext:
    """A code-index context with no gcode gateway; ``run_db`` logs each storage callee."""

    storage: IndexStorage = field(default_factory=IndexStorage)
    calls: list[str] = field(default_factory=list)
    gcode_gateway: object = None
    launch_factory: object = None
    graph_namespace_lister: object = None
    daemon_config_breaker: object = None
    config: object = field(default_factory=lambda: DaemonConfig().code_index)

    async def run_db(self, func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        self.calls.append(func.__name__)
        return func(*args, **kwargs)


def code_index_config(*, enabled: bool = True) -> DaemonConfig:
    return DaemonConfig(
        code_index={
            "enabled": enabled,
            "maintenance_interval_seconds": CODE_INDEX_INTERVAL_SECONDS,
            "symbol_summary": {"enabled": False},
            "community_label": {"enabled": False},
        }
    )


async def original_code_index_waits(waits: int) -> list[tuple[float, list[str]]]:
    """Each wait of the original maintenance loop: its seconds and the storage callees since
    the previous wait."""
    context = CodeIndexContext()
    per_wait: list[tuple[float, list[str]]] = []

    async def sleep(seconds: float) -> None:
        per_wait.append((seconds, list(context.calls)))
        context.calls.clear()
        if len(per_wait) >= waits:
            raise LoopStopped

    with mock.patch.object(code_index_maintenance, "asyncio", asyncio_with_sleep(sleep)):
        with contextlib.suppress(LoopStopped):
            await code_index_maintenance.code_index_maintenance_loop(
                cast(Any, context),
                interval=CODE_INDEX_INTERVAL_SECONDS,
            )
    return per_wait


async def original_code_index_calls(iterations: int) -> list[list[str]]:
    """The storage callees each iteration of the original maintenance loop makes.

    The loop waits one interval before its first pass, so an iteration is the pass that
    runs after a wait.
    """
    return [calls for _seconds, calls in (await original_code_index_waits(iterations + 1))[1:]]


async def test_the_original_loop_waits_one_interval_before_its_first_pass() -> None:
    first, second = await original_code_index_waits(2)

    assert first == (CODE_INDEX_INTERVAL_SECONDS, [])
    assert second[0] == CODE_INDEX_INTERVAL_SECONDS
    assert "list_indexed_projects" in second[1]


async def test_code_index_maintenance_first_runs_one_interval_after_the_schedule() -> None:
    owner = owner_of(config=code_index_config(), code_indexer=CodeIndexContext())
    cadence = loop_list_group(CODE_INDEX)["cadence"]

    async with scheduled(owner) as plan:
        first_run_ms = plan.first_runs_ms[CODE_INDEX]

    assert first_run_ms == CODE_INDEX_INTERVAL_SECONDS * 1000
    assert cadence["first_run"] == "delay"
    assert cadence["first_run_ms"] == cadence["next_ms"]


async def test_code_index_maintenance_runs_one_pass_per_iteration() -> None:
    expected = await original_code_index_calls(2)
    context = CodeIndexContext()
    owner = owner_of(config=code_index_config(), code_indexer=context)

    async with scheduled(owner) as plan:
        first = await plan.run_attempt(CODE_INDEX, 1)
        first_calls = list(context.calls)
        context.calls.clear()
        second = await plan.run_attempt(CODE_INDEX, 2)

    assert len(expected) == 2
    assert expected[0] == expected[1]
    assert "list_indexed_projects" in expected[0]
    assert [first_calls, list(context.calls)] == expected
    assert [reply["ok"] for reply in (*first, *second)] == [True, True]
    assert second[-1]["next_delay_ms"] == CODE_INDEX_INTERVAL_SECONDS * 1000


async def test_code_index_maintenance_failure_is_caught_and_the_next_iteration_runs() -> None:
    context = CodeIndexContext(storage=IndexStorage(failing=True))
    owner = owner_of(config=code_index_config(), code_indexer=context)

    async with scheduled(owner) as plan:
        failed = await plan.run_attempt(CODE_INDEX, 1)
        failed_calls = list(context.calls)
        context.storage.failing = False
        context.calls.clear()
        after = await plan.run_attempt(CODE_INDEX, 2)

    assert failed_calls == ["list_projection_cleanup_pending", "list_indexed_projects"]
    assert "delete_project_index" in context.calls
    assert [reply["ok"] for reply in (*failed, *after)] == [True, True]


@pytest.mark.parametrize("gate", ["code-index-disabled", "code-indexer-missing"])
async def test_code_index_gate_withholds_the_group(gate: str) -> None:
    enabled = owner_of(config=code_index_config(), code_indexer=CodeIndexContext())
    gated = (
        owner_of(config=code_index_config(enabled=False), code_indexer=CodeIndexContext())
        if gate == "code-index-disabled"
        else owner_of(config=code_index_config(), code_indexer=None)
    )

    enabled_groups = await built_groups(enabled)
    gated_groups = await built_groups(gated)

    assert CODE_INDEX in enabled_groups
    assert CODE_INDEX not in gated_groups


@dataclass
class Bm25Repair:
    """The BM25 verify-and-repair edge: counts each check and reports one fixed health."""

    healthy: bool
    checks: list[str] = field(default_factory=list)

    def __call__(
        self, dsn: str, *, timeout_seconds: float, route: RawRoute | None = None
    ) -> dict[str, Any]:
        self.checks.append(dsn)
        index = {
            "name": "synthetic_bm25_index",
            "state": "healthy" if self.healthy else "invalid",
            "error": None if self.healthy else BM25_FAILURE,
            "repaired": False,
        }
        return {"healthy": self.healthy, "indexes": [index]}


@pytest.mark.parametrize("healthy", [True, False], ids=["bm25-healthy", "bm25-unhealthy"])
async def test_code_index_maintenance_runs_only_after_one_healthy_bm25_check(
    healthy: bool,
) -> None:
    expected = await original_code_index_calls(2)
    context = CodeIndexContext()
    owner = owner_of(config=code_index_config(), code_indexer=context, bm25_verification=None)
    repair = Bm25Repair(healthy=healthy)

    with mock.patch.object(bm25_health, "repair_bm25_indexes", repair):
        async with scheduled(owner) as plan:
            first = await plan.run_attempt(CODE_INDEX, 1)
            first_calls = list(context.calls)
            context.calls.clear()
            second = await plan.run_attempt(CODE_INDEX, 2)

    assert repair.checks == [SYNTHETIC_DATABASE_URL]
    assert owner.code_index_bm25_verification["healthy"] is healthy
    assert [first_calls, list(context.calls)] == (expected if healthy else [[], []])
    assert ("code_index_bm25" in owner.degraded_services) is not healthy
    assert [reply["ok"] for reply in (*first, *second)] == [True, True]
    assert second[-1]["next_delay_ms"] == CODE_INDEX_INTERVAL_SECONDS * 1000


@pytest.mark.parametrize("healthy", [True, False], ids=["record-healthy", "record-unhealthy"])
async def test_an_existing_bm25_record_gates_maintenance_without_a_repair(
    healthy: bool,
) -> None:
    expected = await original_code_index_calls(2)
    context = CodeIndexContext()
    record = {**HEALTHY_BM25_VERIFICATION, "healthy": healthy}
    owner = owner_of(config=code_index_config(), code_indexer=context, bm25_verification=record)
    repair = Bm25Repair(healthy=True)

    with mock.patch.object(bm25_health, "repair_bm25_indexes", repair):
        async with scheduled(owner) as plan:
            first = await plan.run_attempt(CODE_INDEX, 1)
            first_calls = list(context.calls)
            context.calls.clear()
            second = await plan.run_attempt(CODE_INDEX, 2)

    assert repair.checks == []
    assert owner.code_index_bm25_verification == record
    assert [first_calls, list(context.calls)] == (expected if healthy else [[], []])
    assert "code_index_bm25" not in owner.degraded_services
    assert [reply["ok"] for reply in (*first, *second)] == [True, True]
    assert second[-1]["next_delay_ms"] == CODE_INDEX_INTERVAL_SECONDS * 1000
