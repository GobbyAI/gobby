"""A case whose seed leaves a terminal-context session row runs on a daemon of its own.

The liveness monitor (src/gobby/sessions/liveness_monitor.py) expires, on each 30 s poll once
the daemon is ready, an active session row whose terminal_context names no live owning process.
On a shared daemon a seeded row of that shape outlives its case, and the poll expires it inside
a later case's window, where every sessions db_delta records the change.
"""

from __future__ import annotations

import json
import time
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any, cast

import pytest

from gobby.sessions import liveness_monitor
from tests.contracts import corpus_v3, pilot_replay
from tests.contracts.recorder_v3 import SEED_DIR, TEMPLATE_DIR, read_template
from tests.contracts.recorder_v3_redact import SecretRegistry

FAMILY = "pilot_probe"
GHOST_SQL = (
    "INSERT INTO sessions (id, status, terminal_context)\n"
    "VALUES ('synthetic-ghost', 'active', '{\"parent_pid\": 424242}');\n"
)
PLAIN_SQL = "INSERT INTO sessions (id, status) VALUES ('synthetic-plain', 'active');\n"


def _shared_manifest() -> dict[str, Any]:
    return {"shared_families": [FAMILY]}


def test_a_seed_naming_a_terminal_context_puts_its_case_on_its_own_daemon(
    tmp_path: Path,
) -> None:
    (tmp_path / "ghost.sql").write_text(GHOST_SQL)
    (tmp_path / "plain.sql").write_text(PLAIN_SQL)
    ghost = {"family": FAMILY, "name": "pilot_probe_ghost", "seed": [{"sql": "ghost.sql"}]}
    hook = {
        "family": FAMILY,
        "name": "pilot_probe_hook",
        "seed": [{"http": {"body": {"input_data": {"terminal_context": {}}}}}],
    }
    plain = {"family": FAMILY, "name": "pilot_probe_plain", "seed": [{"sql": "plain.sql"}]}
    manifest = _shared_manifest()

    assert pilot_replay.group_key(ghost, manifest, seed_dir=tmp_path) == "own:pilot_probe_ghost", (
        "a case whose SQL seed inserts a terminal-context session shares the family daemon"
    )
    assert pilot_replay.group_key(hook, manifest, seed_dir=tmp_path) == "own:pilot_probe_hook", (
        "a case whose http seed sends a terminal context shares the family daemon"
    )
    assert pilot_replay.group_key(plain, manifest, seed_dir=tmp_path) == FAMILY, (
        "a case with no terminal-context seed left the family daemon"
    )


def _seed_texts(template: dict[str, Any]) -> list[str]:
    texts = []
    for step in template.get("seed") or []:
        if "sql" in step:
            texts.append((SEED_DIR / str(step["sql"])).read_text())
        else:
            texts.append(json.dumps(step))
    return texts


def test_no_manifest_case_with_a_terminal_context_seed_shares_a_daemon() -> None:
    manifest = corpus_v3.load_manifest(corpus_v3.V3_DIR)
    seeded = [
        template
        for template in (read_template(TEMPLATE_DIR / str(name)) for name in manifest["cases"])
        if any("terminal_context" in text for text in _seed_texts(template))
    ]
    assert seeded, "no manifest case seeds a terminal context, so this gate checks nothing"

    on_shared = sorted(
        str(template["name"])
        for template in seeded
        if not pilot_replay.group_key(template, manifest).startswith(pilot_replay.OWN_PREFIX)
    )
    assert on_shared == [], (
        f"{len(on_shared)} cases seed a terminal-context session on a shared daemon: {on_shared}"
    )


# The monitor sleeps one whole interval before its first check, so no poll on an isolated daemon
# lands before spawn + one interval. A case that finishes later is refused by name.
LIVENESS_HOOK: dict[str, Any] = {
    "family": FAMILY,
    "name": "pilot_probe_hook",
    "seed": [{"http": {"body": {"terminal_context": {}}}}],
}
PLAIN: dict[str, Any] = {"family": FAMILY, "name": "pilot_probe_plain", "seed": []}
POLL = liveness_monitor._DEFAULT_POLL_INTERVAL


def test_the_harness_bound_is_the_monitor_first_poll_delay() -> None:
    bound = pilot_replay.LIVENESS_POLL_SECONDS
    assert bound == POLL, f"the harness bound {bound} s is not the monitor's first-poll delay"


def test_an_isolated_case_closing_at_the_first_poll_raises_the_named_error() -> None:
    with pytest.raises(pilot_replay.LivenessWindowError) as raised:
        pilot_replay.check_liveness_window(LIVENESS_HOOK, spawned_at=100.0, closed_at=100.0 + POLL)
    assert "liveness poll may have crossed this case window" in str(raised.value), (
        f"the harness error does not name the liveness poll: {raised.value}"
    )


def test_an_isolated_case_closing_before_the_first_poll_returns_its_duration() -> None:
    elapsed = pilot_replay.check_liveness_window(
        LIVENESS_HOOK, spawned_at=100.0, closed_at=100.0 + POLL - 0.5
    )
    assert elapsed == POLL - 0.5, f"the measured spawn to close time is {elapsed}"


def test_a_case_without_a_terminal_context_seed_is_not_bounded() -> None:
    elapsed = pilot_replay.check_liveness_window(
        PLAIN, spawned_at=100.0, closed_at=100.0 + 3 * POLL
    )
    assert elapsed is None, f"a plain case was measured against the liveness bound: {elapsed}"


class _SpawnedDaemon:
    pid = 4343

    def __init__(self, spawned_at: float) -> None:
        self.spawned_at = spawned_at

    def operator_headers(self) -> dict[str, str]:
        return {}


def _late_spawn() -> float:
    """A spawn time more than one poll interval in the past, read from the clock, never slept."""
    return time.monotonic() - POLL - 1.0


def _record_probe(
    root: Path, monkeypatch: pytest.MonkeyPatch, spawned_at: float
) -> pilot_replay.FamilyRecording:
    """Record a one-case probe corpus through the family recorder on a daemon spawned then."""
    from tests.contracts import recorder_v3, recorder_v3_isolation

    corpus = root / "corpus"
    (corpus / "templates").mkdir(parents=True)
    template = {**LIVENESS_HOOK, "schema_version": 3, "kind": "http", "mask": []}
    (corpus / "templates" / "pilot_probe_hook.json").write_text(json.dumps(template))
    manifest = {"schema_version": 3, "cases": ["pilot_probe_hook.json"], "shared_families": []}
    (corpus / "manifest.json").write_text(json.dumps(manifest))

    @contextmanager
    def spawned_daemon(run: object, **_: Any) -> Iterator[Any]:
        yield _SpawnedDaemon(spawned_at)

    @contextmanager
    def nothing(*_: Any, **__: Any) -> Iterator[Any]:
        yield None

    def record(run: object, daemon: object, case: Any, **_: Any) -> Any:
        return dict(case)

    monkeypatch.setattr(recorder_v3_isolation, "isolated_recorder_daemon", spawned_daemon)
    monkeypatch.setattr(recorder_v3_isolation, "observed_writes", nothing)
    monkeypatch.setattr(recorder_v3, "open_run_database", nothing)
    monkeypatch.setattr(recorder_v3, "record_template", record)
    monkeypatch.setattr(pilot_replay, "_seed_registry", lambda registry, daemon, run: None)
    monkeypatch.setattr(pilot_replay, "_recording_head", lambda: "3" * 40)
    return pilot_replay.record_family(
        FAMILY,
        corpus_dir=corpus,
        scratch=root / "scratch",
        real_home=root / "home",
        edge=pilot_replay.FakeEdge(root / "edge"),
    )


def test_the_family_recorder_refuses_an_isolated_case_past_the_first_poll(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    timely = _record_probe(tmp_path / "timely", monkeypatch, time.monotonic())
    assert [entry.name for entry in timely.cases] == ["pilot_probe_hook"], (
        f"a case closing before the first poll was not recorded: {timely.cases}"
    )
    with pytest.raises(pilot_replay.LivenessWindowError) as raised:
        _record_probe(tmp_path / "late", monkeypatch, _late_spawn())
    assert "pilot_probe_hook" in str(raised.value), (
        f"the recorder's liveness error does not name its case: {raised.value}"
    )


def test_a_replay_group_daemon_refuses_an_isolated_case_past_the_first_poll(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from tests.contracts import recorder_v3

    def observe(*_: Any, **__: Any) -> tuple[dict[str, Any], tuple[str, ...]]:
        return {}, ()

    group = object.__new__(pilot_replay.GroupDaemon)
    group.run, group.scratch, group.edge = cast("Any", object()), tmp_path, None
    group.daemon = cast("Any", _SpawnedDaemon(_late_spawn()))
    group.registry = SecretRegistry()
    monkeypatch.setattr(recorder_v3, "observe_template", observe)

    with pytest.raises(pilot_replay.LivenessWindowError):
        group.run_case(LIVENESS_HOOK)
