"""The ``llm_edge`` side-effect channel of the v3 recorder, and the settle wait its cases use.

A case that calls the model declares one ``llm_edge`` side effect whose ``match`` names its
script, a file under ``tests/contracts/llm_edge/`` (``llm_edge.load_script``). Before the case's
first seed step, ``prime_llm_edge`` loads the script into the recording process's one loopback
edge and opens a fresh edge log, so the completions and pinned embeddings serve the seeds as well
as the request. The capture drains once every scripted page has been served, the optional settle
predicate holds and the log has been quiet for the capture quiet period; then the edge is left
unscripted again, so no later case is answered from this case's pages. A capture that is still
waiting at its cap is refused, so a short recording is never written.

The capture keeps each completion request, and any refused request, in arrival order: method,
path, the matched route and page, the HTTP status and the request's ``response_format``. A served
embedding request is left out, because how often the daemon embeds is not part of the contract,
and so is every body digest, because the prompts carry ages and run ids.

A settle predicate is a SQL file in the seeds directory whose one row answers true once the
background work it names has finished (a dream run reaching a terminal status). The capture waits
on it after the pages are served, and an http seed step that names ``settle`` waits on it after
its answer, so the next step sees the finished work.
"""

from __future__ import annotations

import time
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

import psycopg

from tests.contracts.llm_edge import EMBEDDINGS_PATH, SCRIPTS_DIR, LlmEdge, load_script
from tests.contracts.recorder_v3_support import CAPTURE_QUIET_SECONDS, RecorderError

LLM_EDGE_CHANNEL = "llm_edge"
# A dream run plans, applies and reverts against the loopback edge in a few seconds; the cap only
# bounds a run that never finishes.
SETTLE_CAP_SECONDS = 120.0
_POLL_SECONDS = 0.05
_KEPT_FIELDS = ("method", "path", "route", "page", "status", "response_format")


def llm_edge_effects(effects: Sequence[Any]) -> list[Mapping[str, Any]]:
    """The ``llm_edge`` side effects of a case, in declaration order."""
    return [
        effect
        for effect in effects
        if isinstance(effect, Mapping) and effect.get("channel") == LLM_EDGE_CHANNEL
    ]


def prime_llm_edge(effects: Sequence[Any]) -> LlmEdge | None:
    """Load the case's edge scripts into the shared edge and open its log, before any seed.

    Returns the edge, or None when the case declares no ``llm_edge`` side effect, in which case
    the edge is not touched.
    """
    from tests.contracts.recorder_v3_engines import shared_edge

    declared = llm_edge_effects(effects)
    if not declared:
        return None
    completions: list[dict[str, Any]] = []
    pins: dict[str, tuple[int, ...]] = {}
    for effect in declared:
        script = load_script(SCRIPTS_DIR / str(effect["match"]["script"]))
        completions.extend(script.completions)
        pins.update(script.embeddings)
    edge = shared_edge()
    edge.script(completions, pins)
    edge.clear()
    return edge


def settle(run_url: str, name: str, *, seed_dir: Path) -> None:
    """Poll the predicate in ``seed_dir/name`` until its one row answers true, or refuse."""
    text = (seed_dir / name).read_text()
    started = time.monotonic()
    with psycopg.connect(run_url, autocommit=True) as connection:
        while True:
            row = connection.execute(text).fetchone()
            if row is not None and row[0] is True:
                return
            if time.monotonic() - started >= SETTLE_CAP_SECONDS:
                raise RecorderError(f"the settle predicate {name} did not hold within the cap")
            time.sleep(_POLL_SECONDS)


def _kept(hit: Mapping[str, Any]) -> bool:
    return hit.get("path") != EMBEDDINGS_PATH or hit.get("status") != 200


class LlmEdgeCapture:
    """The completion requests one case sent the edge, from its first seed step to its end."""

    def __init__(
        self, edge: LlmEdge, match: Mapping[str, Any], *, run_url: str, seed_dir: Path
    ) -> None:
        self._edge = edge
        self._settle = match.get("settle")
        self._run_url = run_url
        self._seed_dir = seed_dir

    def __enter__(self) -> LlmEdgeCapture:
        return self

    def __exit__(self, *exc: object) -> None:
        """Leave the edge unscripted, so no later case is answered from this case's pages."""
        self._edge.script([])

    def drain(self) -> list[dict[str, Any]]:
        """The kept hits once the pages are served, the settle predicate holds and all is quiet."""
        started = time.monotonic()
        while self._edge.pages_left():
            if time.monotonic() - started >= SETTLE_CAP_SECONDS:
                refused = [hit for hit in self._edge.hits() if _kept(hit)]
                raise RecorderError(
                    f"{self._edge.pages_left()} scripted edge pages were never asked for;"
                    f" kept hits: {refused}"
                )
            time.sleep(_POLL_SECONDS)
        if isinstance(self._settle, str):
            settle(self._run_url, self._settle, seed_dir=self._seed_dir)
        count, last_change = len(self._edge.hits()), time.monotonic()
        while time.monotonic() - last_change < CAPTURE_QUIET_SECONDS:
            if time.monotonic() - started >= SETTLE_CAP_SECONDS:
                raise RecorderError("the edge log never went quiet within the cap")
            time.sleep(_POLL_SECONDS)
            current = len(self._edge.hits())
            if current != count:
                count, last_change = current, time.monotonic()
        return [
            {key: hit[key] for key in _KEPT_FIELDS if key in hit}
            for hit in self._edge.hits()
            if _kept(hit)
        ]
