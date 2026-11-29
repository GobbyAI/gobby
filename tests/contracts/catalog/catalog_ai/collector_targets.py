"""Replay targets for the provider capability collector cases.

Each target builds one collector with its source seams answered from the case's plain JSON:
the CLI output, the fetched documents or the discovered model rows, and a fixed observation
instant. A source entry ``{"error": {"type", "message"}}`` raises that error from the seam.
The target answers the validated snapshot, or the error the collector raised with its source
key and code, plus every source call the collector made, in order. Nothing touches the host:
no command runs and no document is fetched.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

from gobby.providers.capabilities.collectors import SourceSpec, validate_snapshot
from gobby.providers.capabilities.collectors.agy import AgyCollector
from gobby.providers.capabilities.collectors.claude import ClaudeCollector
from gobby.providers.capabilities.collectors.codex import CodexCollector
from gobby.providers.capabilities.collectors.droid import DroidCollector
from gobby.providers.capabilities.collectors.grok import GrokCollector
from gobby.providers.capabilities.models import ProviderSnapshot
from gobby.providers.version_gate import AgySupportRecord
from tests.contracts.catalog.catalog_ai.plain import failure, instant, plain, raised

type Source = Mapping[str, Any]


def _answer(source: Source) -> Any:
    """A seam's scripted answer, or the error it names raised."""
    if "error" in source:
        raise failure(source["error"])
    return source["result"]


async def _outcome(
    collector: Any, calls: list[Any], sources: tuple[SourceSpec, ...]
) -> dict[str, Any]:
    try:
        snapshot: ProviderSnapshot = await collector.collect()
        validated = validate_snapshot(snapshot, sources)
    except Exception as error:
        return {"calls": plain(calls), "raised": raised(error)}
    document = validated.to_dict()
    for model in document["models"]:
        model["provenance"] = dict(sorted(model["provenance"].items()))
    return {"calls": plain(calls), "snapshot": plain(document)}


async def collect_agy(
    *, observed_at: str, support: Mapping[str, Any], command: Source
) -> dict[str, Any]:
    """``AgyCollector.collect`` with the support record and ``agy models`` answer scripted."""
    calls: list[Any] = []
    record = AgySupportRecord(
        installed_version=support.get("installed_version"),
        required_version=str(support["required_version"]),
        supported=bool(support["supported"]),
        reason=str(support["reason"]),
        identity=None,
    )

    async def run_command(argv: tuple[str, ...]) -> tuple[int, str, str]:
        calls.append({"run": list(argv)})
        answer = _answer(command)
        return int(answer["exit_code"]), str(answer["stdout"]), str(answer["stderr"])

    collector = AgyCollector(
        run_command=run_command,
        support_record=lambda: record,
        clock=lambda: instant(observed_at),
    )
    return await _outcome(collector, calls, collector.sources)


async def collect_claude(*, observed_at: str, documents: Mapping[str, Source]) -> dict[str, Any]:
    """``ClaudeCollector.collect`` with each documentation source answered by source key."""
    calls: list[Any] = []
    collector = ClaudeCollector(clock=lambda: instant(observed_at))
    keys = {source.url: source.source_key for source in collector.sources}

    async def fetch_text(url: str) -> str:
        key = keys[url]
        calls.append({"fetch": key, "url": url})
        return str(_answer(documents[key]))

    collector = ClaudeCollector(fetch_text=fetch_text, clock=lambda: instant(observed_at))
    outcome = await _outcome(collector, calls, collector.sources)
    # The three documents are fetched concurrently; their order carries no behaviour.
    outcome["calls"] = sorted(outcome["calls"], key=lambda call: str(call["fetch"]))
    return outcome


async def collect_codex(
    *, observed_at: str, models: Source, models_cache: Source
) -> dict[str, Any]:
    """``CodexCollector.collect`` with the app-server model list and models cache scripted."""
    calls: list[Any] = []

    async def fetch_models() -> Sequence[Mapping[str, object]]:
        calls.append({"fetch": "app-server-model-list"})
        return list(_answer(models))

    async def fetch_models_cache() -> Mapping[str, int]:
        calls.append({"fetch": "models-cache"})
        return dict(_answer(models_cache))

    collector = CodexCollector(
        fetch_models=fetch_models,
        fetch_models_cache=fetch_models_cache,
        clock=lambda: instant(observed_at),
    )
    return await _outcome(collector, calls, collector.sources)


async def collect_droid(*, observed_at: str, document: Source) -> dict[str, Any]:
    """``DroidCollector.collect`` with the published models document scripted."""
    calls: list[Any] = []

    async def fetch_text(url: str) -> str:
        calls.append({"fetch": "factory-models", "url": url})
        return str(_answer(document))

    collector = DroidCollector(fetch_text=fetch_text, clock=lambda: instant(observed_at))
    return await _outcome(collector, calls, collector.sources)


async def collect_grok(*, observed_at: str, models: Source, models_cache: Source) -> dict[str, Any]:
    """``GrokCollector.collect`` with local model discovery and the models cache scripted."""
    calls: list[Any] = []

    async def discover_models() -> Sequence[Mapping[str, object]]:
        calls.append({"fetch": "local-model-discovery"})
        return list(_answer(models))

    async def fetch_models_cache() -> Sequence[Mapping[str, object]]:
        calls.append({"fetch": "models-cache"})
        return list(_answer(models_cache))

    collector = GrokCollector(
        discover_models=discover_models,
        fetch_models_cache=fetch_models_cache,
        clock=lambda: instant(observed_at),
    )
    return await _outcome(collector, calls, collector.sources)
