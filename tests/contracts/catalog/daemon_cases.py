"""The catalog harness wired into v3 daemon case recording and replay.

``harness_startup`` applies a startup entry's harness keys (``catalog.harness_startup``) around
one recorder daemon: it writes the stubs into the run's ``path-bin``, starts the loopback fakes,
and puts each fake's base URL in place of its ``@loopback:<name>@`` config placeholder. The rest
of the entry goes on to the startup applier. ``with_fakes`` hands the started fakes to the cases
on the daemon itself, and the case sequence then calls the rest:

- ``case_boundary`` once per case, after its seeds: every fake's log and reply sequences restart,
  and each ``git_delta`` effect's repositories are snapshotted;
- ``loopback_capture`` for each ``provider_loopback`` effect, around the send;
- ``git_delta_items`` for each ``git_delta`` effect, after the send: one ``{repo, delta}`` item
  per listed repository, ``checkout`` meaning the case's seeded checkout and any other name a
  path under the run root.
"""

from __future__ import annotations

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
from tests.contracts.catalog.fakes.qdrant import HoldableProxy, QdrantContainer
from tests.contracts.catalog.fakes.stubs import StubExecutable, StubReply
from tests.contracts.catalog.harness_startup import (
    HARNESS_STARTUP_KEYS,
    LOOPBACK_PLACEHOLDER,
    QDRANT_KEY,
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
class CatalogRecorderDaemon(RecorderDaemon):
    """A recorder daemon that also holds the loopback fakes, and the disposable Qdrant with its
    proxy, that its startup started."""

    loopback_fakes: Mapping[str, LoopbackProvider] = field(default_factory=dict)
    qdrant_container: QdrantContainer | None = None
    qdrant_proxy: HoldableProxy | None = None


def _stubs(entries: Sequence[Mapping[str, Any]]) -> tuple[StubExecutable, ...]:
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
        )
        for entry in entries
    )


def _fake(name: str, entry: Mapping[str, Any]) -> LoopbackProvider:
    replies = [
        ScriptedReply(
            method=str(reply["method"]),
            path=str(reply["path"]),
            status=int(reply.get("status", 200)),
            body=reply.get("body"),
            headers=dict(reply.get("headers") or {}),
        )
        for reply in entry["replies"]
    ]
    return LoopbackProvider(name, replies, port=int(entry.get("port", 0)))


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


@contextmanager
def harness_startup(
    startup: Mapping[str, Any] | None, run_root: Path
) -> Iterator[tuple[Mapping[str, Any] | None, dict[str, LoopbackProvider]]]:
    """Apply the entry's harness keys for one daemon; yield the rest and the started fakes.

    An entry with no harness key and no loopback placeholder passes through unchanged. The fakes
    stop when the scope ends.
    """
    config = dict((startup or {}).get("config") or {})
    if startup is None or not (
        HARNESS_STARTUP_KEYS & set(startup) or loopback_placeholders(config)
    ):
        yield startup, {}
        return
    problem = harness_startup_problem(startup)
    if problem is not None:
        raise StartupError(problem)
    if QDRANT_KEY in startup:
        # Refused before any daemon starts: a daemon with no Qdrant URL opens the host's own.
        raise StartupError(f"the {QDRANT_KEY} startup key is not applied yet")
    install_stub_executables(run_root, _stubs(startup.get("stubs") or []))
    with ExitStack() as stack:
        fakes = {
            name: stack.enter_context(_fake(name, entry))
            for name, entry in (startup.get("loopback_fakes") or {}).items()
        }
        rest = {key: value for key, value in startup.items() if key not in HARNESS_STARTUP_KEYS}
        if config:
            rest["config"] = _substituted(config, fakes)
        yield rest, fakes


def with_fakes(daemon: RecorderDaemon, fakes: Mapping[str, LoopbackProvider]) -> RecorderDaemon:
    """The daemon as the cases see it: holding ``fakes`` when its startup started any."""
    if not fakes:
        return daemon
    values = {item.name: getattr(daemon, item.name) for item in fields(daemon)}
    return CatalogRecorderDaemon(**values, loopback_fakes=dict(fakes))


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
    return {
        repo: git_state(_repo(daemon, repo, checkout), run_root=run_root)
        for repo in effect["match"]["repos"]
    }


def case_boundary(
    daemon: Any, effects: Sequence[Mapping[str, Any]], checkout: Path | None
) -> dict[int, dict[str, Any]]:
    """Open one case: restart every fake, and snapshot each ``git_delta`` effect's repositories.

    Returns the before states by effect index, for ``git_delta_items``.
    """
    for fake in _fakes_of(daemon).values():
        fake.clear()
    return {
        index: _states(daemon, effect, checkout)
        for index, effect in enumerate(effects)
        if effect["channel"] == "git_delta"
    }


def loopback_capture(daemon: Any, effect: Mapping[str, Any]) -> ProviderLoopbackCapture:
    """The capture of one ``provider_loopback`` effect over the daemon's started fakes."""
    try:
        return ProviderLoopbackCapture(_fakes_of(daemon), effect["match"]["fakes"])
    except ValueError as error:
        raise RecorderError(f"a provider_loopback side effect: {error}") from error


def git_delta_items(
    daemon: Any, effect: Mapping[str, Any], before: Mapping[str, Any], checkout: Path | None
) -> list[dict[str, Any]]:
    """One ``{repo, delta}`` item per listed repository, in the order the effect lists them."""
    after = _states(daemon, effect, checkout)
    return [
        {"repo": repo, "delta": git_state_delta(before[repo], after[repo])}
        for repo in effect["match"]["repos"]
    ]
