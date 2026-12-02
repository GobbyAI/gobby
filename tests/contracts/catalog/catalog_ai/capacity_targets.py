"""Replay targets for the provider capacity service and operator quota alert cases.

``capacity_scenario`` runs one ``ProviderCapacityService`` through the case's steps on a
fixed clock that each step may move. The service stores rows in an in-memory storage that
keeps the row compare-and-set contract, and can lose a number of races: a lost race installs
a concurrent writer's row at the next revision before the write is refused, so a retry reads
it. Usage reporters answer the case's scripted readings, or a transient failure. Store calls
run inline. Each step answers the snapshot the service returned (``to_dict``), or the error
it raised; the case answers the steps plus the reporter calls, the writes and the final row.

``quota_alerts`` runs ``observe`` steps with an operator alert sink that either records each
edge with the row revision visible when the edge was delivered (so an edge delivered before
the write committed would show no row) or fails, plus the warnings the service logged.
"""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Mapping, Sequence
from dataclasses import replace
from datetime import datetime, timedelta
from typing import Any

from gobby.providers.capacity_service import ProviderCapacityService
from gobby.providers.quota_alerts import AlertEdge
from gobby.providers.quota_observations import QuotaComponent, QuotaObservation, component_key
from gobby.providers.usage import (
    ProviderUsageReporter,
    ProviderUsageSnapshot,
    TransientUsageRefreshError,
    UsageWindow,
)
from gobby.storage.provider_capacity import PersistedCapacityState, ProviderCapacityRecord
from tests.contracts.catalog.catalog_ai.plain import instant, plain, raised

MACHINE_ID = "dddddddd-dddd-4ddd-8ddd-00000000a1a1"
_REVISION_STEP = timedelta(microseconds=1)


class Clock:
    """The service clock; steps move it."""

    def __init__(self, now: datetime) -> None:
        self.now = now

    def __call__(self) -> datetime:
        return self.now


class RaceStorage:
    """In-memory provider capacity rows with the compare-and-set contract.

    The first ``lose_races`` writes lose to a concurrent writer: its row (no components) is
    installed one revision after the current one, and the write is refused.
    """

    machine_id = MACHINE_ID

    def __init__(self, clock: Clock, *, lose_races: int = 0) -> None:
        self._clock = clock
        self._records: dict[str, ProviderCapacityRecord] = {}
        self._lose_races = lose_races
        self.writes: list[dict[str, Any]] = []

    def get(self, provider: str) -> ProviderCapacityRecord | None:
        record = self._records.get(provider)
        if record is None:
            return None
        age = max(0.0, (self._clock() - record.observed_at).total_seconds())
        return replace(record, age_seconds=age)

    def upsert(
        self,
        *,
        provider: str,
        state: PersistedCapacityState,
        observed_at: datetime,
        windows: Sequence[Mapping[str, object]],
        reason: str | None,
        source_version: str,
        details: Mapping[str, object],
        expected_observed_at: datetime | None,
    ) -> bool:
        current = self._records.get(provider)
        current_revision = None if current is None else current.observed_at
        if len(self.writes) < self._lose_races:
            concurrent = (
                self._clock() if current_revision is None else current_revision + _REVISION_STEP
            )
            self._records[provider] = self._record(
                provider, "available", concurrent, (), None, "concurrent", {}
            )
            self.writes.append({"observed_at": observed_at, "written": False})
            return False
        written = current_revision == expected_observed_at
        self.writes.append({"observed_at": observed_at, "written": written})
        if written:
            self._records[provider] = self._record(
                provider, state, observed_at, windows, reason, source_version, details
            )
        return written

    def _record(
        self,
        provider: str,
        state: PersistedCapacityState,
        observed_at: datetime,
        windows: Sequence[Mapping[str, object]],
        reason: str | None,
        source_version: str,
        details: Mapping[str, object],
    ) -> ProviderCapacityRecord:
        return ProviderCapacityRecord(
            machine_id=self.machine_id,
            provider=provider,
            state=state,
            observed_at=observed_at,
            windows=tuple(dict(window) for window in windows),
            reason=reason,
            source_version=source_version,
            age_seconds=0.0,
            details=dict(details),
        )

    def row(self, provider: str) -> dict[str, Any] | None:
        record = self._records.get(provider)
        if record is None:
            return None
        answer: dict[str, Any] = plain(
            {
                "state": record.state,
                "observed_at": record.observed_at,
                "windows": record.windows,
                "reason": record.reason,
                "source_version": record.source_version,
                "details": record.details,
            }
        )
        return answer


class SupportRecord:
    """The provider support answer a case scripts."""

    def __init__(self, spec: Mapping[str, Any]) -> None:
        self.installed_version: str | None = spec.get("installed_version")
        self.supported = bool(spec.get("supported", True))
        self.reason = str(spec.get("reason", "supported"))


def _window(spec: Mapping[str, Any]) -> UsageWindow:
    return UsageWindow(
        label=str(spec["label"]),
        used=float(spec["used"]),
        limit=float(spec.get("limit", 100.0)),
        unit=str(spec.get("unit", "percent")),
        resets_at=spec.get("resets_at"),
    )


class ScriptedReporter:
    """Answers each report from the case's readings in turn; the last one repeats."""

    def __init__(self, provider: str, readings: Sequence[Mapping[str, Any]], clock: Clock) -> None:
        self.provider = provider
        self._readings = list(readings)
        self._clock = clock
        self.calls = 0
        self.release: asyncio.Event | None = None

    async def report(self) -> ProviderUsageSnapshot:
        reading = self._readings[min(self.calls, len(self._readings) - 1)]
        self.calls += 1
        if self.release is not None:
            await self.release.wait()
        if "transient" in reading:
            failure = reading["transient"]
            raise TransientUsageRefreshError(
                self.provider, str(failure["code"]), str(failure["reason"])
            )
        return ProviderUsageSnapshot(
            provider=self.provider,
            observed_at=self._clock(),
            supported=True,
            windows=tuple(_window(window) for window in reading["windows"]),
            raw={},
        )


def _component(provider: str, spec: Mapping[str, Any], at: datetime) -> QuotaComponent:
    window = _window({**spec, "label": spec["limit_id"]})
    resets_at = instant(str(spec["resets_at"]))
    return QuotaComponent(
        key=component_key(provider, "provider", str(spec["limit_id"]), "window:percent"),
        provider=provider,
        limit_id=str(spec["limit_id"]),
        scope="provider",
        scope_known=True,
        state="exhausted" if window.used >= window.limit else "available",
        source_observed_at=at,
        occurrence=f"{spec['limit_id']}@{at.isoformat()}:{window.used:g}",
        resets_at=resets_at,
        window=window,
    )


async def _inline(operation: Any, *args: object, **kwargs: object) -> object:
    return operation(*args, **kwargs)


async def _settle() -> None:
    """Let the alert task the service scheduled after its write run to completion."""
    for _ in range(5):
        await asyncio.sleep(0)


def _observation(step: Mapping[str, Any], at: datetime) -> QuotaObservation:
    provider = str(step["provider"])
    return QuotaObservation(
        provider=provider,
        components=tuple(_component(provider, spec, at) for spec in step["windows"]),
        source_version=str(step.get("source_version", "1.0.0")),
    )


async def _step(
    service: ProviderCapacityService,
    reporters: Mapping[str, ScriptedReporter],
    step: Mapping[str, Any],
    clock: Clock,
) -> Any:
    op = step["op"]
    if op == "get":
        return (await service.get(str(step["provider"]))).to_dict()
    if op == "refresh":
        return (await service.refresh(str(step["provider"]))).to_dict()
    if op == "observe":
        return (await service.observe(_observation(step, clock()))).to_dict()
    if op == "concurrent_get":
        reporter = reporters[str(step["provider"])]
        reporter.release = asyncio.Event()
        tasks = [
            asyncio.create_task(service.get(str(step["provider"])))
            for _ in range(int(step["callers"]))
        ]
        await _settle()
        started = reporter.calls
        reporter.release.set()
        results = await asyncio.gather(*tasks)
        reporter.release = None
        return {
            "reporter_calls_while_waiting": started,
            "results": [result.to_dict() for result in results],
            "identical": all(result == results[0] for result in results),
        }
    raise ValueError(f"unknown step op {op!r}")


async def capacity_scenario(
    *,
    start: str,
    steps: Sequence[Mapping[str, Any]],
    reporters: Mapping[str, Sequence[Mapping[str, Any]]] | None = None,
    support: Mapping[str, Mapping[str, Any]] | None = None,
    lose_races: int = 0,
    freshness_seconds: float = 60.0,
) -> dict[str, Any]:
    """Run the steps on one service; answer each step, the reporter calls and the final rows."""
    clock = Clock(instant(start))
    storage = RaceStorage(clock, lose_races=lose_races)
    scripted = {
        provider: ScriptedReporter(provider, readings, clock)
        for provider, readings in (reporters or {}).items()
    }
    resolved = {provider: SupportRecord(spec) for provider, spec in (support or {}).items()}

    def resolver(record: SupportRecord) -> Any:
        async def resolve() -> SupportRecord:
            return record

        return resolve

    usage_reporters: dict[str, ProviderUsageReporter] = dict(scripted)
    service = ProviderCapacityService(
        storage,
        reporters=usage_reporters,
        support_resolvers={provider: resolver(record) for provider, record in resolved.items()},
        freshness_seconds=freshness_seconds,
        clock=clock,
        run_db=_inline,
    )
    answers = []
    for step in steps:
        if "at" in step:
            clock.now = instant(str(step["at"]))
        try:
            answers.append(
                {"step": dict(step), "answer": plain(await _step(service, scripted, step, clock))}
            )
        except Exception as error:
            answers.append({"step": dict(step), "raised": raised(error)})
    providers = sorted({str(step["provider"]) for step in steps})
    return {
        "steps": answers,
        "reporter_calls": {name: reporter.calls for name, reporter in sorted(scripted.items())},
        "writes": plain(storage.writes),
        "rows": {provider: storage.row(provider) for provider in providers},
    }


class _Warnings(logging.Handler):
    def __init__(self) -> None:
        super().__init__(logging.WARNING)
        self.messages: list[str] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.messages.append(record.getMessage())


async def quota_alerts(
    *, start: str, steps: Sequence[Mapping[str, Any]], sink: str
) -> dict[str, Any]:
    """``observe`` each step with a recording or failing alert sink; answer the deliveries."""
    clock = Clock(instant(start))
    storage = RaceStorage(clock)
    deliveries: list[dict[str, Any]] = []

    async def deliver(edge: AlertEdge) -> None:
        row = storage.get(edge.provider)
        deliveries.append(
            {
                "edge": plain(edge),
                "row_observed_at": None if row is None else row.observed_at.isoformat(),
            }
        )
        if sink == "fail":
            raise RuntimeError("operator channel unavailable")

    service = ProviderCapacityService(
        storage,
        reporters={},
        support_resolvers={},
        clock=clock,
        run_db=_inline,
        alert_sink=deliver,
    )
    warnings = _Warnings()
    service_logger = logging.getLogger("gobby.providers.capacity_service")
    service_logger.addHandler(warnings)
    answers = []
    try:
        for step in steps:
            clock.now = instant(str(step["at"]))
            delivered = len(deliveries)
            snapshot = await service.observe(_observation(step, clock()))
            committed = storage.row(str(step["provider"]))
            await _settle()
            answers.append(
                {
                    "at": step["at"],
                    "answer": plain(snapshot.to_dict()),
                    "row_observed_at_after_observe": None
                    if committed is None
                    else committed["observed_at"],
                    "delivered": deliveries[delivered:],
                }
            )
    finally:
        service_logger.removeHandler(warnings)
    return {"steps": answers, "warnings": warnings.messages}
