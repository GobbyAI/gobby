"""Replay targets for the capability refresh coordinator and the model metadata refresh cases.

The coordinator runs over a recording store that keeps one snapshot per provider and logs every
call the coordinator makes into it, in order. Store calls run inline (the coordinator's
``run_db`` seam), so a case's call order is the coordinator's own. Collectors are scripted
from the case: a provider name, its declared sources and an outcome (the model names of a
successful snapshot, an error with or without a source key, or a collection that never
finishes). No case uses a built-in collector, so nothing runs a CLI or fetches a document.

The model metadata refresh fetches the case's registry payload through an in-process HTTP
transport and hands the parsed rows to a recording writer instead of the hub database.
"""

from __future__ import annotations

import asyncio
from collections.abc import Callable, Mapping, Sequence
from typing import Any, cast

import httpx
import pytest
from psycopg.types.json import Jsonb

import gobby.runner_model_metadata_refresh as metadata_refresh
from gobby.llm.model_registry import OPENROUTER_MODELS_URL, ModelInfo, fetch_models_async
from gobby.providers.capabilities.collectors import CapabilityCollector, SourceSpec
from gobby.providers.capabilities.models import (
    FactProvenance,
    ModelCapability,
    ProviderSnapshot,
    ReasoningSupport,
    SourceHealth,
    SourceState,
)
from gobby.providers.capabilities.refresh import CapabilityRefreshCoordinator
from gobby.storage.hub.protocol import HubDatabase
from tests.contracts.catalog.catalog_ai.plain import failure, instant, plain

OBSERVED_AT = "2026-08-04T12:00:00+00:00"
_FACTS = (
    "canonical_model",
    "display_name",
    "aliases",
    "available",
    "hidden",
    "is_default",
    "reasoning",
    "context_length",
)


class SourceFailure(RuntimeError):
    """A scripted collector failure that names the source it came from."""

    def __init__(self, message: str, source_key: str) -> None:
        super().__init__(message)
        self.source_key = source_key


def _summary(snapshot: ProviderSnapshot) -> dict[str, Any]:
    return {
        "provider": snapshot.provider,
        "models": [model.canonical_model for model in snapshot.models],
        "sources": [
            {
                "source_key": source.source_key,
                "state": str(source.state),
                "attempts": source.attempts,
                "last_error": source.last_error,
            }
            for source in snapshot.sources
        ],
    }


class RecordingStore:
    """One snapshot per provider; every coordinator call is logged in order."""

    def __init__(self, snapshots: Sequence[ProviderSnapshot] = ()) -> None:
        self.snapshots = {snapshot.provider: snapshot for snapshot in snapshots}
        self.calls: list[dict[str, Any]] = []

    def prune_unsupported_providers(self) -> int:
        self.calls.append({"call": "prune_unsupported_providers"})
        return 0

    def has_rows(self, provider: str) -> bool:
        self.calls.append({"call": "has_rows", "provider": provider})
        return provider in self.snapshots

    def get_provider_snapshot(self, provider: str) -> ProviderSnapshot | None:
        self.calls.append({"call": "get_provider_snapshot", "provider": provider})
        return self.snapshots.get(provider)

    def get_all_snapshots(self) -> tuple[ProviderSnapshot, ...]:
        self.calls.append({"call": "get_all_snapshots"})
        return tuple(self.snapshots[name] for name in sorted(self.snapshots))

    def replace_provider_snapshot(self, snapshot: ProviderSnapshot) -> None:
        self.calls.append({"call": "replace_provider_snapshot", "snapshot": _summary(snapshot)})
        self.snapshots[snapshot.provider] = snapshot

    def record_source_failure(self, provider: str, source_key: str, error: str) -> None:
        self.calls.append(
            {
                "call": "record_source_failure",
                "provider": provider,
                "source_key": source_key,
                "error": error,
            }
        )

    def state(self) -> list[dict[str, Any]]:
        return [_summary(self.snapshots[name]) for name in sorted(self.snapshots)]


class AuditorSpy:
    """Counts coverage audits; ``raises`` makes every audit fail."""

    def __init__(self, *, raises: bool = False) -> None:
        self.raises = raises
        self.sync_calls = 0
        self.async_calls = 0

    def audit(self) -> None:
        self.sync_calls += 1
        if self.raises:
            raise RuntimeError("coverage audit failed")

    async def audit_async(self) -> None:
        self.async_calls += 1
        if self.raises:
            raise RuntimeError("coverage audit failed")

    def counts(self) -> dict[str, int]:
        return {"sync": self.sync_calls, "async": self.async_calls}


def _sources(spec: Mapping[str, Any]) -> tuple[SourceSpec, ...]:
    return tuple(
        SourceSpec(str(source["source_key"]), source.get("url"), required=bool(source["required"]))
        for source in spec["sources"]
    )


def snapshot(
    provider: str,
    sources: Sequence[SourceSpec],
    models: Sequence[str],
    *,
    attempts: int = 1,
    observed_at: str = OBSERVED_AT,
) -> ProviderSnapshot:
    """A valid snapshot whose every fact comes from the first declared source."""
    at = instant(observed_at)
    first = sources[0]
    fact = FactProvenance(source_key=first.source_key, source_url=first.url, observed_at=at)
    return ProviderSnapshot(
        provider=provider,
        generation=0,
        models=tuple(
            ModelCapability(
                canonical_model=name,
                display_name=name,
                aliases=(),
                available=True,
                hidden=False,
                is_default=index == 0,
                context_length=128_000,
                max_output_tokens=None,
                reasoning=ReasoningSupport.UNSUPPORTED,
                supported_efforts=None,
                default_effort=None,
                latency_class=None,
                input_modalities=None,
                supports_tools=None,
                provenance=dict.fromkeys(_FACTS, fact),
            )
            for index, name in enumerate(models)
        ),
        sources=tuple(
            SourceHealth(
                source_key=source.source_key,
                source_url=source.url,
                required=source.required,
                state=SourceState.OK,
                attempts=attempts,
                last_attempt_at=at,
                last_success_at=at,
                last_error=None,
            )
            for source in sources
        ),
    )


class ScriptedCollector:
    """A collector answering the case's outcome; counts its collections."""

    def __init__(self, spec: Mapping[str, Any]) -> None:
        self.provider = str(spec["provider"])
        self.sources = _sources(spec)
        self._outcome: Mapping[str, Any] = spec["outcome"]
        self.collections = 0

    async def collect(self) -> ProviderSnapshot:
        self.collections += 1
        outcome = self._outcome
        if outcome.get("hang"):
            await asyncio.Event().wait()
        if "error" in outcome:
            error = outcome["error"]
            if "source_key" in error:
                raise SourceFailure(str(error["message"]), str(error["source_key"]))
            raise failure(error)
        return snapshot(self.provider, self.sources, outcome["models"])


async def _inline(operation: Callable[..., object], *args: object) -> object:
    return operation(*args)


def _coordinator(
    store: RecordingStore,
    collectors: Sequence[ScriptedCollector],
    *,
    auditor: AuditorSpy | None = None,
    source_timeout_seconds: float = 30.0,
    monotonic: Callable[[], float] = lambda: 0.0,
    cooldown: float = 60.0,
) -> CapabilityRefreshCoordinator:
    return CapabilityRefreshCoordinator(
        store,
        {collector.provider: cast(CapabilityCollector, collector) for collector in collectors},
        source_timeout_seconds=source_timeout_seconds,
        run_db=_inline,
        coverage_auditor=auditor,
        recollect_cooldown_seconds=cooldown,
        monotonic=monotonic,
    )


def _priors(priors: Sequence[Mapping[str, Any]]) -> list[ProviderSnapshot]:
    return [
        snapshot(
            str(prior["provider"]),
            _sources(prior),
            prior["models"],
            attempts=int(prior.get("attempts", 1)),
        )
        for prior in priors
    ]


def prepare_seed(*, present: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
    """``prepare`` on a store already holding ``present``: prune, seed the rest, audit once."""
    store = RecordingStore(_priors(present))
    auditor = AuditorSpy()
    _coordinator(store, (), auditor=auditor).prepare()
    seeded = [
        {
            "provider": call["snapshot"]["provider"],
            "models": call["snapshot"]["models"],
            "sources": call["snapshot"]["sources"],
        }
        for call in store.calls
        if call["call"] == "replace_provider_snapshot"
    ]
    return {
        "calls": [call["call"] for call in store.calls],
        "has_rows": [call["provider"] for call in store.calls if call["call"] == "has_rows"],
        "seeded": seeded,
        "audits": auditor.counts(),
    }


async def refresh_all(
    *, priors: Sequence[Mapping[str, Any]], collectors: Sequence[Mapping[str, Any]]
) -> dict[str, Any]:
    """``refresh_all`` over every scripted collector; one failure leaves the others' writes."""
    store = RecordingStore(_priors(priors))
    scripted = [ScriptedCollector(spec) for spec in collectors]
    auditor = AuditorSpy()
    await _coordinator(store, scripted, auditor=auditor).refresh_all()
    by_provider: dict[str, list[dict[str, Any]]] = {}
    for call in store.calls:
        provider = call.get("provider") or call.get("snapshot", {}).get("provider")
        by_provider.setdefault(str(provider), []).append(call)
    return {
        "calls": {name: by_provider[name] for name in sorted(by_provider)},
        "collections": {collector.provider: collector.collections for collector in scripted},
        "audits": auditor.counts(),
        "state": store.state(),
    }


async def refresh_provider_cooldown(
    *, collector: Mapping[str, Any], requests: Sequence[Mapping[str, Any]], cooldown: float
) -> dict[str, Any]:
    """``refresh_provider`` at each request's monotonic second; only one run per cooldown."""
    store = RecordingStore()
    scripted = ScriptedCollector(collector)
    clock = {"now": 0.0}
    coordinator = _coordinator(store, [scripted], monotonic=lambda: clock["now"], cooldown=cooldown)
    answers = []
    for request in requests:
        clock["now"] = float(request["at"])
        ran = await coordinator.refresh_provider(str(request["provider"]))
        answers.append({**request, "ran": ran, "collections": scripted.collections})
    return {"requests": answers, "state": store.state()}


async def refresh_failed_sources(
    *, priors: Sequence[Mapping[str, Any]], runs: Sequence[Mapping[str, Any]]
) -> list[dict[str, Any]]:
    """One refresh per run on a fresh coordinator: which sources each failure is charged to."""
    answers = []
    for run in runs:
        store = RecordingStore(_priors(priors))
        scripted = ScriptedCollector(run["collector"])
        coordinator = _coordinator(
            store, [scripted], source_timeout_seconds=float(run.get("timeout", 30.0))
        )
        await coordinator.refresh_all()
        answers.append(
            {
                "run": run["name"],
                "failures": [
                    {key: call[key] for key in ("source_key", "error")}
                    for call in store.calls
                    if call["call"] == "record_source_failure"
                ],
                "replaced": any(
                    call["call"] == "replace_provider_snapshot" for call in store.calls
                ),
                "state": store.state(),
            }
        )
    return answers


async def refresh_coverage_audit(*, runs: Sequence[Mapping[str, Any]]) -> list[dict[str, Any]]:
    """The coverage audit after each refresh: run on success, skipped on failure, never fatal."""
    answers = []
    for run in runs:
        store = RecordingStore()
        auditor = AuditorSpy(raises=bool(run.get("audit_raises")))
        coordinator = _coordinator(store, [ScriptedCollector(run["collector"])], auditor=auditor)
        await coordinator.refresh_all()
        answers.append({"run": run["name"], "audits": auditor.counts(), "state": store.state()})
    return answers


def _row(row: tuple[object, ...]) -> list[object]:
    return [value.obj if isinstance(value, Jsonb) else value for value in row]


async def model_metadata_refresh(*, payload: object, status: int = 200) -> dict[str, Any]:
    """``refresh_model_metadata_once`` against the case's registry answer.

    The registry fetch goes through an in-process transport that answers ``payload`` with
    ``status``; the writer records the rows it would replace the cache with.
    """
    requests: list[str] = []
    written: list[list[object]] = []

    def answer(request: httpx.Request) -> httpx.Response:
        requests.append(f"{request.method} {request.url}")
        return httpx.Response(status, json=payload)

    async def fetch(timeout: float = 10.0) -> list[ModelInfo]:
        async with httpx.AsyncClient(transport=httpx.MockTransport(answer)) as client:
            return await fetch_models_async(timeout, client=client)

    async def replace(database: HubDatabase, models: list[ModelInfo]) -> int:
        rows = metadata_refresh._metadata_rows(models)
        written.extend(_row(row) for row in rows)
        return len(rows)

    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(metadata_refresh, "fetch_models_async", fetch)
        patch.setattr(metadata_refresh, "replace_model_metadata_async", replace)
        refreshed = await metadata_refresh.refresh_model_metadata_once(cast(HubDatabase, object()))
    return {
        "refreshed": refreshed,
        "requests": requests,
        "registry_url": OPENROUTER_MODELS_URL,
        "rows": plain(written),
    }
