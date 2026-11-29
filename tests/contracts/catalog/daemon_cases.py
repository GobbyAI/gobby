"""The catalog harness wired into v3 daemon case recording and replay.

``harness_startup`` applies a startup entry's harness keys (``catalog.harness_startup``) around
one recorder daemon: it writes the stubs into the run's ``path-bin``, starts the loopback fakes,
and puts each fake's base URL in place of its ``@loopback:<name>@`` config placeholder. A
``qdrant`` key starts a disposable docker Qdrant behind a holdable proxy and points the daemon's
Qdrant URL at the proxy. The rest of the entry goes on to the startup applier. ``with_fakes``
hands what was started to the cases on the daemon itself, and the case sequence then calls the
rest:

- ``case_scope`` around each whole case, seeds included, in every case loop that goes on after a
  failed case: however the case ends, every fake's held replies are released when it ends, also
  when it fails before any capture opens;
- ``case_boundary`` once per case, after its seeds: every fake's log and reply sequences restart,
  and each ``git_delta`` effect's repositories are snapshotted. A case whose ``provider_loopback``
  effects leave out a fake that scripts a held reply is refused, since no capture of that fake
  would release its holds when the case ends;
- ``loopback_capture`` for each ``provider_loopback`` effect, around the send;
- ``git_delta_items`` for each ``git_delta`` effect, after the send: one ``{repo, delta}`` item
  per listed repository, ``checkout`` meaning the case's seeded checkout and any other name a
  path under the run root. The effect's optional ``match.paths`` are hashed in each state, so a
  changed tracked file shows in ``delta.files`` even when its refs and status lines do not change.
"""

from __future__ import annotations

import json
import uuid
from collections.abc import Iterator, Mapping, Sequence
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass, field, fields
from pathlib import Path
from typing import Any

from tests.contracts.catalog.fakes.provider_http import (
    LoopbackProvider,
    ProviderLoopbackCapture,
    ScriptedReply,
)
from tests.contracts.catalog.fakes.qdrant import (
    HoldableProxy,
    QdrantContainer,
    docker_precondition,
)
from tests.contracts.catalog.fakes.stubs import StubExecutable, StubReply, StubTrigger
from tests.contracts.catalog.harness_startup import (
    HARNESS_STARTUP_KEYS,
    LOOPBACK_PLACEHOLDER,
    QDRANT_KEY,
    QDRANT_URL_KEY,
    harness_startup_problem,
    loopback_placeholders,
)
from tests.contracts.recorder_daemon_v3 import RecorderDaemon
from tests.contracts.recorder_v3_captures import git_state, git_state_delta
from tests.contracts.recorder_v3_isolation import install_stub_executables
from tests.contracts.recorder_v3_startup import StartupError
from tests.contracts.recorder_v3_support import RecorderError

CHECKOUT_REPO = "checkout"


@dataclass(frozen=True)
class StartedHarness:
    """What one daemon's harness startup started: its loopback fakes, its disposable Qdrant
    with the proxy in front of it when the entry names ``qdrant``, and the names of the stub
    executables it wrote into the run's ``path-bin``."""

    fakes: Mapping[str, LoopbackProvider] = field(default_factory=dict)
    qdrant_container: QdrantContainer | None = None
    qdrant_proxy: HoldableProxy | None = None
    stub_names: tuple[str, ...] = ()


@dataclass(frozen=True)
class CatalogRecorderDaemon(RecorderDaemon):
    """A recorder daemon that also holds the loopback fakes, and the disposable Qdrant with its
    proxy, that its startup started."""

    loopback_fakes: Mapping[str, LoopbackProvider] = field(default_factory=dict)
    qdrant_container: QdrantContainer | None = None
    qdrant_proxy: HoldableProxy | None = None


def _stub_triggers(
    entries: Mapping[str, Any], stubs: Sequence[Mapping[str, Any]], run_root: Path
) -> dict[str, StubTrigger]:
    stub_names = {stub["name"] for stub in stubs}
    triggers: dict[str, StubTrigger] = {}
    for name, entry in entries.items():
        if "down_until_stub" not in entry:
            continue
        trigger = entry["down_until_stub"]
        if trigger["name"] not in stub_names:
            raise StartupError(f"the {name} fake names undeclared stub {trigger['name']!r}")
        directory = run_root / "loopback-triggers" / name
        directory.mkdir(parents=True, exist_ok=True)
        triggers[name] = StubTrigger(
            trigger["name"],
            tuple(trigger["argv"]),
            directory / "requested",
            directory / "listening",
        )
    return triggers


def _stubs(
    entries: Sequence[Mapping[str, Any]], triggers: Sequence[StubTrigger]
) -> tuple[StubExecutable, ...]:
    return tuple(
        StubExecutable(
            name=str(entry["name"]),
            replies=tuple(
                StubReply(
                    argv=None if reply.get("argv") is None else tuple(reply["argv"]),
                    stdout=str(reply.get("stdout", "")),
                    stderr=str(reply.get("stderr", "")),
                    exit_code=int(reply.get("exit_code", 0)),
                )
                for reply in entry["replies"]
            ),
            triggers=tuple(trigger for trigger in triggers if trigger.name == entry["name"]),
        )
        for entry in entries
    )


def _fake(name: str, entry: Mapping[str, Any], trigger: StubTrigger | None) -> LoopbackProvider:
    replies = [
        ScriptedReply(
            method=str(reply["method"]),
            path=str(reply["path"]),
            status=int(reply.get("status", 200)),
            body=reply.get("body"),
            headers=dict(reply.get("headers") or {}),
            hold=bool(reply.get("hold", False)),
        )
        for reply in entry["replies"]
    ]
    return LoopbackProvider(name, replies, port=int(entry.get("port", 0)), trigger=trigger)


def _substituted(
    config: Mapping[str, Any], fakes: Mapping[str, LoopbackProvider]
) -> dict[str, Any]:
    unknown = sorted(loopback_placeholders(config) - set(fakes))
    if unknown:
        raise StartupError(
            f"a startup config value names the undeclared loopback fake {unknown[0]}"
        )
    return {
        key: LOOPBACK_PLACEHOLDER.sub(lambda found: fakes[found.group(1)].base_url, value)
        if isinstance(value, str)
        else value
        for key, value in config.items()
    }


def _start_qdrant(stack: ExitStack) -> tuple[QdrantContainer, HoldableProxy]:
    """Start a disposable Qdrant container, and a holdable proxy in front of it, on ``stack``.

    The container is removed when the stack closes, also when the daemon's scope raises.
    """
    precondition = docker_precondition()
    if not precondition.available:
        raise StartupError(f"the {QDRANT_KEY} startup key needs docker: {precondition.reason}")
    container = stack.enter_context(QdrantContainer(run_token=uuid.uuid4().hex[:16]))
    proxy = stack.enter_context(HoldableProxy(container.url))
    return container, proxy


@contextmanager
def harness_startup(
    startup: Mapping[str, Any] | None, run_root: Path
) -> Iterator[tuple[Mapping[str, Any] | None, StartedHarness]]:
    """Apply the entry's harness keys for one daemon; yield the rest and what was started.

    An entry with no harness key and no loopback placeholder passes through unchanged. The fakes
    and the proxy stop, and the Qdrant container is removed, when the scope ends.
    """
    config = dict((startup or {}).get("config") or {})
    if startup is None or not (
        HARNESS_STARTUP_KEYS & set(startup) or loopback_placeholders(config)
    ):
        yield startup, StartedHarness()
        return
    problem = harness_startup_problem(startup)
    if problem is not None:
        raise StartupError(problem)
    stub_entries = startup.get("stubs") or []
    fake_entries = startup.get("loopback_fakes") or {}
    triggers = _stub_triggers(fake_entries, stub_entries, run_root)
    written = install_stub_executables(run_root, _stubs(stub_entries, tuple(triggers.values())))
    stub_names = tuple(path.name for path in written)
    with ExitStack() as stack:
        container, proxy = _start_qdrant(stack) if QDRANT_KEY in startup else (None, None)
        fakes = {
            name: stack.enter_context(_fake(name, entry, triggers.get(name)))
            for name, entry in fake_entries.items()
        }
        rest = {key: value for key, value in startup.items() if key not in HARNESS_STARTUP_KEYS}
        if config:
            rest["config"] = _substituted(config, fakes)
        if proxy is not None:
            rest["config"] = {**rest.get("config", {}), QDRANT_URL_KEY: proxy.base_url}
        yield rest, StartedHarness(fakes, container, proxy, stub_names)


def with_fakes(daemon: RecorderDaemon, started: StartedHarness) -> RecorderDaemon:
    """The daemon as the cases see it: holding what its startup started, when it started any."""
    if not started.fakes and started.qdrant_container is None:
        return daemon
    values = {item.name: getattr(daemon, item.name) for item in fields(daemon)}
    return CatalogRecorderDaemon(
        **values,
        loopback_fakes=dict(started.fakes),
        qdrant_container=started.qdrant_container,
        qdrant_proxy=started.qdrant_proxy,
    )


def _fakes_of(daemon: Any) -> Mapping[str, LoopbackProvider]:
    return daemon.loopback_fakes if isinstance(daemon, CatalogRecorderDaemon) else {}


def _repo(daemon: Any, repo: str, checkout: Path | None) -> Path:
    if repo != CHECKOUT_REPO:
        return Path(daemon.home.parent) / repo
    if checkout is None:
        raise RecorderError("a git_delta on the checkout needs a case with a seeded project")
    return checkout


def _states(daemon: Any, effect: Mapping[str, Any], checkout: Path | None) -> dict[str, Any]:
    run_root = Path(daemon.home.parent)
    paths = tuple(str(path) for path in effect["match"].get("paths") or ())
    return {
        repo: git_state(_repo(daemon, repo, checkout), run_root=run_root, paths=paths)
        for repo in effect["match"]["repos"]
    }


@contextmanager
def case_scope(daemon: Any) -> Iterator[None]:
    """Release held replies and reset stub triggers even when a case fails during its seeds."""
    try:
        yield
    finally:
        for fake in _fakes_of(daemon).values():
            fake.release_held()
            fake.reset_stub_trigger()


def case_boundary(
    daemon: Any, effects: Sequence[Mapping[str, Any]], checkout: Path | None
) -> dict[int, dict[str, Any]]:
    """Clear replies and logs after the seeds, then snapshot the ``git_delta`` repositories.

    Held and stub-triggered fakes need a ``provider_loopback`` capture to clean up at case end.
    A stub that ran during a seed keeps its listener up through the case's captured request.
    """
    fakes = _fakes_of(daemon)
    captured = {
        str(name)
        for effect in effects
        if effect["channel"] == "provider_loopback"
        for name in effect["match"]["fakes"]
    }
    left_out = sorted(name for name, fake in fakes.items() if fake.holds and name not in captured)
    if left_out:
        raise RecorderError(
            f"the loopback fake {left_out[0]} scripts a held reply, so a case on this daemon"
            " lists it in a provider_loopback side effect, whose capture releases the hold"
        )
    left_out = sorted(
        name for name, fake in fakes.items() if fake.waits_for_stub and name not in captured
    )
    if left_out:
        raise RecorderError(
            f"the loopback fake {left_out[0]} waits for a stub, so a case on this daemon"
            " lists it in a provider_loopback side effect, whose capture resets the trigger"
        )
    for fake in fakes.values():
        fake.clear()
    return {
        index: _states(daemon, effect, checkout)
        for index, effect in enumerate(effects)
        if effect["channel"] == "git_delta"
    }


class RequestOrderedCapture(ProviderLoopbackCapture):
    """A capture for ``match.order == "request"``: the drained requests are sorted by fake,
    method, path, query and body, so concurrent requests record in one order."""

    def drain(self) -> list[dict[str, Any]]:
        return sorted(super().drain(), key=_request_key)


def _canonical(value: object) -> str:
    return json.dumps(value, sort_keys=True, default=str)


def _request_key(item: Mapping[str, Any]) -> tuple[str, str, str, str, str]:
    return (
        item["fake"],
        item["method"],
        item["path"],
        _canonical(item["query"]),
        _canonical(item["body"]),
    )


@contextmanager
def loopback_capture(daemon: Any, effect: Mapping[str, Any]) -> Iterator[ProviderLoopbackCapture]:
    """Capture the case's requests, then reset listeners activated by a seed or the case send.
    An effect with ``match.order == "request"`` drains in request order, otherwise arrival."""
    fakes = _fakes_of(daemon)
    names = effect["match"]["fakes"]
    ordered = effect["match"].get("order") == "request"
    try:
        capture = (RequestOrderedCapture if ordered else ProviderLoopbackCapture)(fakes, names)
    except ValueError as error:
        raise RecorderError(f"a provider_loopback side effect: {error}") from error
    try:
        with capture:
            yield capture
    finally:
        for name in names:
            fakes[name].reset_stub_trigger()


def git_delta_items(
    daemon: Any, effect: Mapping[str, Any], before: Mapping[str, Any], checkout: Path | None
) -> list[dict[str, Any]]:
    """One ``{repo, delta}`` item per listed repository, in the order the effect lists them."""
    after = _states(daemon, effect, checkout)
    return [
        {"repo": repo, "delta": git_state_delta(before[repo], after[repo])}
        for repo in effect["match"]["repos"]
    ]
