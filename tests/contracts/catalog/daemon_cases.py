"""The catalog harness wired into v3 daemon case recording and replay.

``harness_startup`` applies a startup entry's harness keys (``catalog.harness_startup``) around
one recorder daemon: it writes the stubs into the run's ``path-bin``, starts the loopback fakes,
and puts each fake's base URL in place of its ``@loopback:<name>@`` config placeholder. A
``qdrant`` key starts a disposable docker Qdrant behind a holdable proxy and points the daemon's
Qdrant URL at the proxy. The rest of the entry goes on to the startup applier. ``with_fakes``
hands what was started to the cases on the daemon itself, and the case sequence then calls the
rest. With ``startup_git``, ``with_fakes`` replaces the daemon's temporary startup checkout
with pinned history for one case. That case names the repository ``.`` in ``git_delta``:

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
  With ``match.new_commits: ordinal``, new commit and annotated tag IDs use ordinal names.
  ``match.ordinal_response_paths`` applies the new commit names at declared response leaves.
"""

from __future__ import annotations

import json
import re
import tempfile
import uuid
from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass, field, fields
from pathlib import Path
from subprocess import TimeoutExpired
from typing import Any

from tests.contracts.catalog.fakes.provider_http import (
    LoopbackProvider,
    ProviderLoopbackCapture,
    ScriptedReply,
)
from tests.contracts.catalog.fakes.qdrant import (
    HoldableProxy,
    QdrantContainer,
    QdrantStateCapture,
    docker_precondition,
)
from tests.contracts.catalog.fakes.stubs import (
    STUB_LOG_NAME,
    StubCallsCapture,
    StubExecutable,
    StubReply,
    StubTrigger,
    stdio_steps,
)
from tests.contracts.catalog.harness_startup import (
    HARNESS_STARTUP_KEYS,
    LOOPBACK_PLACEHOLDER,
    QDRANT_KEY,
    QDRANT_URL_KEY,
    STARTUP_GIT_KEY,
    harness_startup_problem,
    loopback_placeholders,
    qdrant_hold_problem,
)
from tests.contracts.normalizers_v3 import NormalizationError, _parent_and_token
from tests.contracts.recorder_daemon_v3 import RecorderDaemon
from tests.contracts.recorder_v3_captures import git_state, git_state_delta
from tests.contracts.recorder_v3_git import (
    GitHistoryError,
    _git,
    apply_git_steps,
    build_history,
    check_shas,
)
from tests.contracts.recorder_v3_isolation import (
    DAEMON_WRITE_LOG_NAME,
    RemovalRefusedError,
    install_stub_executables,
    real_home,
    stub_call_log,
)
from tests.contracts.recorder_v3_startup import StartupError
from tests.contracts.recorder_v3_support import RecorderError

CHECKOUT_REPO = "checkout"
_LAUNCHER_DIRS = (
    ".gobby",
    ".gobby-home",
    "git-histories",
    "loopback-triggers",
    "native-bin",
    "path-bin",
)
_LAUNCHER_FILES = (DAEMON_WRITE_LOG_NAME, STUB_LOG_NAME)
_LAUNCHER_PATHS = (*_LAUNCHER_FILES, *_LAUNCHER_DIRS)
_LAUNCHER_EXCLUDES = (
    *(f"/{name}" for name in _LAUNCHER_FILES),
    *(f"/{name}/" for name in _LAUNCHER_DIRS),
)


@dataclass
class StartupGit:
    run_root: Path
    seed: Mapping[str, Any]
    history: Mapping[str, Any]
    case_started: bool = False


@dataclass(frozen=True)
class StartedHarness:
    """What one daemon's harness startup started: its loopback fakes, its disposable Qdrant
    with the proxy in front of it when the entry names ``qdrant``, and the names of the stub
    executables it wrote into the run's ``path-bin``."""

    fakes: Mapping[str, LoopbackProvider] = field(default_factory=dict)
    qdrant_container: QdrantContainer | None = None
    qdrant_proxy: HoldableProxy | None = None
    stub_names: tuple[str, ...] = ()
    startup_git: StartupGit | None = None

    @property
    def loopback_urls(self) -> tuple[str, ...]:
        """The base URLs of the loopback fakes and the Qdrant proxy this startup started: the
        run-issued endpoints a daemon config value may name."""
        proxy = () if self.qdrant_proxy is None else (self.qdrant_proxy.base_url,)
        return (*(fake.base_url for fake in self.fakes.values()), *proxy)


@dataclass(frozen=True)
class CatalogRecorderDaemon(RecorderDaemon):
    """A recorder daemon that also holds the loopback fakes, and the disposable Qdrant with its
    proxy, that its startup started."""

    loopback_fakes: Mapping[str, LoopbackProvider] = field(default_factory=dict)
    qdrant_container: QdrantContainer | None = None
    qdrant_proxy: HoldableProxy | None = None
    startup_git: StartupGit | None = None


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
                    stdio=stdio_steps(reply.get("stdio") or ()),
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
            before_case=bool(reply.get("before_case", False)),
            delay_ms=int(reply.get("delay_ms", 0)),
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


def map_request_loopbacks(
    case: Mapping[str, Any], replace: Callable[[re.Match[str]], str]
) -> Mapping[str, Any]:
    """Visit loopback placeholders in the HTTP request fields on a copy of the case."""
    request = case.get("request")
    if not isinstance(request, Mapping):
        return case

    def expand(value: Any) -> Any:
        if isinstance(value, str):
            return LOOPBACK_PLACEHOLDER.sub(replace, value)
        if isinstance(value, Mapping):
            return {key: expand(item) for key, item in value.items()}
        if isinstance(value, list):
            return [expand(item) for item in value]
        return value

    request_fields = ("path", "query", "headers", "body")
    expanded = {
        key: expand(value) if key in request_fields else value for key, value in request.items()
    }
    return {**case, "request": expanded}


def expand_request_loopbacks(case: Mapping[str, Any], daemon: object) -> Mapping[str, Any]:
    """Resolve the request's placeholders against fakes started with this daemon."""
    fakes: Mapping[str, LoopbackProvider] = getattr(daemon, "loopback_fakes", {})

    def fake_url(found: re.Match[str]) -> str:
        name = found.group(1)
        if name not in fakes:
            raise RecorderError(
                f"{case['name']}: request names the undeclared loopback fake {name}"
            )
        return fakes[name].base_url

    return map_request_loopbacks(case, fake_url)


def _start_qdrant(
    stack: ExitStack, fixture: Mapping[str, Any]
) -> tuple[QdrantContainer, HoldableProxy]:
    """Start a disposable Qdrant container, and a holdable proxy in front of it, on ``stack``.

    The container is removed when the stack closes, also when the daemon's scope raises.
    """
    precondition = docker_precondition()
    if not precondition.available:
        raise StartupError(f"the {QDRANT_KEY} startup key needs docker: {precondition.reason}")
    container = stack.enter_context(QdrantContainer(run_token=uuid.uuid4().hex[:16]))
    if fixture:
        container.seed(fixture.get("collections", {}), fixture.get("aliases", {}))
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
    startup_git = None
    if STARTUP_GIT_KEY in startup:
        seed = startup[STARTUP_GIT_KEY]
        history = (startup.get("git_histories") or {}).get(seed["history"])
        if history is None:
            raise StartupError(f"no startup git history named {seed['history']!r}")
        startup_git = StartupGit(_disposable_startup_root(run_root), seed, history)
    stub_entries = startup.get("stubs") or []
    fake_entries = startup.get("loopback_fakes") or {}
    triggers = _stub_triggers(fake_entries, stub_entries, run_root)
    written = install_stub_executables(run_root, _stubs(stub_entries, tuple(triggers.values())))
    stub_names = tuple(path.name for path in written)
    with ExitStack() as stack:
        container = proxy = None
        if QDRANT_KEY in startup:
            container, proxy = _start_qdrant(stack, startup[QDRANT_KEY])
        fakes = {
            name: stack.enter_context(_fake(name, entry, triggers.get(name)))
            for name, entry in fake_entries.items()
        }
        rest = {key: value for key, value in startup.items() if key not in HARNESS_STARTUP_KEYS}
        if config:
            rest["config"] = _substituted(config, fakes)
        if proxy is not None:
            rest["config"] = {**rest.get("config", {}), QDRANT_URL_KEY: proxy.base_url}
        yield rest, StartedHarness(fakes, container, proxy, stub_names, startup_git)


def _disposable_startup_root(run_root: Path) -> Path:
    root = run_root.resolve()
    temp_bases = (Path(tempfile.gettempdir()).resolve(), Path("/tmp").resolve())
    checkout = Path(__file__).resolve().parents[3]
    account_home = real_home().resolve()
    real_gobby = (account_home / ".gobby").resolve()
    if (
        not any(root != base and root.is_relative_to(base) for base in temp_bases)
        or root.is_relative_to(account_home)
        or root.is_relative_to(real_gobby)
        or root.is_relative_to(checkout)
        or checkout.is_relative_to(root)
        or any((parent / ".git").exists() for parent in root.parents)
    ):
        raise RecorderError("the startup checkout must be inside a disposable temporary directory")
    return root


def _startup_checkout_root(daemon: RecorderDaemon, run_root: Path) -> Path:
    root = _disposable_startup_root(run_root)
    if (
        root != daemon.project_dir.resolve()
        or root != daemon.home.parent.resolve()
        or not daemon.home.resolve().is_relative_to(root)
    ):
        raise RecorderError("the startup checkout must be the daemon's run root")
    git_dir = root / ".git"
    if (
        git_dir.is_symlink()
        or git_dir.resolve() != git_dir
        or (git_dir.exists() and not git_dir.is_dir())
    ):
        raise RecorderError("the startup checkout must have its own .git directory")
    return root


def _startup_file(root: Path, relative: str) -> Path:
    path = Path(relative)
    file = root / path
    target = file.resolve()
    reserved = (".git", *_LAUNCHER_PATHS)
    if (
        not path.parts
        or path.is_absolute()
        or ".." in path.parts
        or path.parts[0] in reserved
        or target == root
        or not target.is_relative_to(root)
        or target.relative_to(root).parts[0] in reserved
    ):
        raise RecorderError(f"invalid startup checkout file {relative!r}")
    return file


def _refuse_startup_residue(root: Path) -> None:
    if (root / ".git").is_dir():
        listed = _git(
            root,
            "ls-files",
            "--others",
            "-t",
            "-z",
            *(f"--exclude={pattern}" for pattern in _LAUNCHER_EXCLUDES),
            home=root,
        )
        # The -t status prefix protects spaces in the first path from _git's strip.
        residue = listed.split("\0", 1)[0][2:]
    else:
        residue = next(
            (path.name for path in sorted(root.iterdir()) if path.name not in _LAUNCHER_PATHS), ""
        )
    if residue:
        raise RecorderError(f"the startup checkout has untracked residue {residue!r}")


def _seed_startup_checkout(daemon: RecorderDaemon, startup: StartupGit) -> None:
    seed = startup.seed
    history = startup.history
    paths = set(seed.get("staged", {}))
    for commit in history.get("commits") or []:
        paths.update(commit.get("files") or {})
    try:
        root = _startup_checkout_root(daemon, startup.run_root)
        for relative in sorted(paths):
            _startup_file(root, relative)
        _refuse_startup_residue(root)
        if (root / ".git").is_dir():
            # Prefix each NUL-delimited record so _git's strip preserves leading spaces.
            listed = _git(root, "ls-files", "-z", "--format=:%(path)", home=root)
            tracked = [
                _startup_file(root, entry[1:])
                for entry in listed.split("\0")
                if entry and entry[1:].split("/", 1)[0] not in _LAUNCHER_PATHS
            ]
            for path in tracked:
                path.unlink(missing_ok=True)
        built = build_history(root, history, run_root=root)
        check_shas(seed["history"], built, history)
        (root / ".git/info/exclude").write_text(
            "".join(f"{pattern}\n" for pattern in _LAUNCHER_EXCLUDES), encoding="utf-8"
        )
        if seed.get("detach"):
            _git(root, "checkout", "--detach", home=root)
        apply_git_steps({"staged": seed.get("staged", {})}, checkout=root, run_root=root)
    except (GitHistoryError, OSError, RemovalRefusedError, TimeoutExpired) as error:
        raise RecorderError(f"could not seed the startup checkout: {error}") from error


def with_fakes(daemon: RecorderDaemon, started: StartedHarness) -> RecorderDaemon:
    """The daemon as the cases see it: holding what its startup started, when it started any."""
    if started.startup_git is not None:
        if started.startup_git.case_started:
            raise RecorderError("the seeded startup checkout's case already started")
        _seed_startup_checkout(daemon, started.startup_git)
    if not (started.fakes or started.qdrant_container or started.startup_git):
        return daemon
    values = {item.name: getattr(daemon, item.name) for item in fields(RecorderDaemon)}
    return CatalogRecorderDaemon(
        **values,
        loopback_fakes=dict(started.fakes),
        qdrant_container=started.qdrant_container,
        qdrant_proxy=started.qdrant_proxy,
        startup_git=started.startup_git,
    )


def _fakes_of(daemon: Any) -> Mapping[str, LoopbackProvider]:
    return daemon.loopback_fakes if isinstance(daemon, CatalogRecorderDaemon) else {}


def qdrant_proxy_of(daemon: object) -> HoldableProxy | None:
    return daemon.qdrant_proxy if isinstance(daemon, CatalogRecorderDaemon) else None


def arm_qdrant_hold(step: Any, proxy: HoldableProxy | None) -> None:
    if (problem := qdrant_hold_problem(step)) is not None:
        raise RecorderError(f"a hold_qdrant seed {problem}")
    if proxy is None:
        raise RecorderError("a hold_qdrant seed needs a disposable Qdrant proxy")
    proxy.hold(step["method"], step["path_prefix"], nth=step["nth"])


def stub_calls_capture(daemon: Any, match: Mapping[str, Any], *, seeded: Any) -> StubCallsCapture:
    """Capture the listed stubs' calls from the case boundary, with the run root and the seeded
    checkout (``seeded``, the case's ``SeededCase``) written as placeholders."""
    from tests.contracts.recorder_v3_seeds import response_paths_as_placeholders

    run_root = daemon.home.parent

    def placeholders(value: Any) -> Any:
        return response_paths_as_placeholders(value, seeded=seeded, run_root=run_root)

    return StubCallsCapture(stub_call_log(run_root), match, placeholders=placeholders)


def qdrant_state_capture(
    daemon: object,
    match: Mapping[str, Any] | None = None,
    *,
    case_name: str = "",
    run_url: str | None = None,
) -> QdrantStateCapture:
    proxy = qdrant_proxy_of(daemon)
    if proxy is None:
        raise RecorderError("a qdrant_state capture needs a disposable Qdrant proxy")
    if not match:
        return QdrantStateCapture(proxy.upstream)
    wait = match["wait_for_absent"]
    graph_state = None
    if "switch_graph" in match:
        from tests.contracts.catalog.fakes.switch_graph import prepare_switch_graph

        if run_url is None:
            raise RecorderError("switch_graph needs the run database configuration")
        graph_state = prepare_switch_graph(run_url, match["switch_graph"]).snapshot
    return QdrantStateCapture(
        proxy.upstream,
        wait_for_absent=wait["collection"],
        deadline_seconds=float(wait["deadline_seconds"]),
        case_name=case_name,
        read_graph_state=graph_state,
    )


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
def _case_cleanup() -> Iterator[ExitStack]:
    with ExitStack() as cleanup:
        try:
            yield cleanup
        except BaseException as case_error:
            try:
                cleanup.close()
            except Exception as cleanup_error:
                case_error.add_note(f"case cleanup failed: {cleanup_error}")
            raise


@contextmanager
def case_scope(daemon: Any) -> Iterator[ExitStack]:
    """Clean up holds and triggers even when a case fails before capture starts."""
    with _case_cleanup() as cleanup:
        for fake in reversed(tuple(_fakes_of(daemon).values())):
            cleanup.callback(fake.reset_stub_trigger)
            cleanup.callback(fake.release_held)
        if (proxy := qdrant_proxy_of(daemon)) is not None:
            cleanup.callback(proxy.drop_holds)
        yield cleanup


def case_boundary(
    daemon: Any, effects: Sequence[Mapping[str, Any]], checkout: Path | None
) -> dict[int, dict[str, Any]]:
    """Clear replies and logs after the seeds, then snapshot the ``git_delta`` repositories.

    Held and stub-triggered fakes need a ``provider_loopback`` capture to clean up at case end.
    A stub that ran during a seed keeps its listener up through the case's captured request.
    """
    if isinstance(daemon, CatalogRecorderDaemon) and daemon.startup_git is not None:
        if daemon.startup_git.case_started:
            raise RecorderError("a seeded startup checkout may serve only one case")
        daemon.startup_git.case_started = True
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
    with _case_cleanup() as cleanup:
        for name in reversed(names):
            cleanup.callback(fakes[name].reset_stub_trigger)
        yield cleanup.enter_context(capture)


_GIT_SHA = re.compile(r"(?<![0-9a-zA-Z])[0-9a-f]{7,40}(?![0-9a-zA-Z])")


def _commit_tips(state: Mapping[str, Any]) -> list[str]:
    head = state["head"]["sha"]
    refs = state["refs"].values()
    return list(dict.fromkeys([head, *refs])) if head else list(dict.fromkeys(refs))


def _new_git_commits(
    repo: Path, before: Mapping[str, Any], after: Mapping[str, Any], run_root: Path
) -> dict[str, tuple[str, list[str], str]]:
    tips = _commit_tips(after)
    previous_tips = _commit_tips(before)
    if not tips or tips == previous_tips:
        return {}
    output = _git(
        repo,
        "log",
        "-z",
        "--format=%H%x00%T%x00%P%x00%B",
        *tips,
        "--not",
        *previous_tips,
        "--",
        home=run_root,
    )
    if not output:
        return {}
    fields = output.removesuffix("\0").split("\0")
    return {
        sha: (tree, parents.split(), message.removesuffix("\n"))
        for sha, tree, parents, message in zip(
            fields[::4], fields[1::4], fields[2::4], fields[3::4], strict=True
        )
    }


def _new_git_tags(
    repo: Path, before: Mapping[str, Any], after: Mapping[str, Any], run_root: Path
) -> dict[str, str]:
    previous = set(before["refs"].values())
    if set(after["refs"].values()) <= previous:
        return {}
    rows = _git(
        repo,
        "for-each-ref",
        "--format=%(objecttype) %(objectname) %(*objectname)",
        home=run_root,
    )
    tags = {}
    for row in rows.splitlines():
        kind, _, values = row.partition(" ")
        if kind != "tag":
            continue
        sha, target = values.split(" ", 1)
        if sha not in previous:
            tags[sha] = _git(repo, "rev-parse", "--verify", f"{target}^{{commit}}", home=run_root)
    return tags


def _ordinal_git_delta(
    delta: dict[str, Any],
    commits: Mapping[str, tuple[str, list[str], str]],
    tags: Mapping[str, str],
    names: dict[str, dict[str, str]],
) -> dict[str, Any]:
    objects = commits.keys() | tags.keys()
    seen: set[str] = set()
    pending: list[str] = []

    def token(sha: str) -> str:
        if sha not in objects:
            return sha
        if sha not in seen:
            seen.add(sha)
            pending.append(sha)
        kind = "commit" if sha in commits else "tag"
        named = names[kind]
        return named.setdefault(sha, f"<new-{kind}-{len(named) + 1}>")

    def replace(match: re.Match[str]) -> str:
        prefix = match.group()
        if len(prefix) == 40:
            return token(prefix)
        matches = [sha for sha in objects if sha.startswith(prefix)]
        return token(matches[0]) if len(matches) == 1 else prefix

    def walk_mapping(values: dict[str, Any]) -> dict[str, Any]:
        items = {_GIT_SHA.sub(replace, key): walk(item) for key, item in values.items()}
        if len(items) != len(values):
            raise RecorderError("Git delta keys collide after naming new objects")
        return items

    def walk(value: Any) -> Any:
        if isinstance(value, str):
            return _GIT_SHA.sub(replace, value)
        if isinstance(value, list):
            return [walk(item) for item in value]
        if isinstance(value, dict):
            return walk_mapping(value)
        return value

    result = walk_mapping(delta)
    recorded_commits = {}
    recorded_tags = {}
    for sha in pending:
        if sha in tags:
            recorded_tags[token(sha)] = {"target": token(tags[sha])}
            continue
        tree, parents, message = commits[sha]
        recorded_commits[token(sha)] = {
            "tree": tree,
            "parents": [token(parent) for parent in parents],
            "message": walk(message),
        }
    if recorded_commits:
        result["commits"] = recorded_commits
    if recorded_tags:
        result["tags"] = recorded_tags
    return result


def _ordinal_response(
    response: dict[str, Any] | None, paths: Sequence[str], commits: Mapping[str, str]
) -> None:
    def replace(match: re.Match[str]) -> str:
        prefix = match.group()
        tokens = [token for sha, token in commits.items() if sha.startswith(prefix)]
        if len(tokens) > 1:
            raise RecorderError(f"git_delta ambiguous response commit prefix {prefix}")
        return tokens[0] if tokens else prefix

    # Use the recorder's {"response": ...} pointer root. Mutate this body in place:
    # the recorder returns the same object as Observation.response.
    document = {"response": response}
    for path in paths:
        try:
            location = _parent_and_token(document, path)
        except NormalizationError as error:
            raise RecorderError(f"git_delta invalid ordinal response path {path!r}") from error
        if response is None or location is None:
            raise RecorderError(f"git_delta ordinal response path {path!r} is missing")
        parent, key = location
        value = parent[key]
        if not isinstance(value, str):
            raise RecorderError(f"git_delta ordinal response path {path!r} must identify a string")
        parent[key] = _GIT_SHA.sub(replace, value)


def git_delta_items(
    daemon: Any,
    effect: Mapping[str, Any],
    before: Mapping[str, Any],
    checkout: Path | None,
    *,
    response: dict[str, Any] | None = None,
) -> list[dict[str, Any]]:
    """Compare Git state and optionally apply its commit ordinals at declared response paths."""
    match = effect["match"]
    mode = match.get("new_commits")
    if "new_commits" in match and mode != "ordinal":
        raise RecorderError("git_delta new_commits must be 'ordinal'")
    paths = match.get("ordinal_response_paths", [])
    if "ordinal_response_paths" in match and (
        mode != "ordinal"
        or not isinstance(paths, list)
        or not all(isinstance(p, str) for p in paths)
    ):
        raise RecorderError(
            "git_delta ordinal_response_paths requires ordinal mode and a list of pointers"
        )
    after = _states(daemon, effect, checkout)
    names: dict[str, dict[str, str]] = {"commit": {}, "tag": {}}
    run_root = Path(daemon.home.parent)
    items = []
    for repo in match["repos"]:
        delta = git_state_delta(before[repo], after[repo])
        if mode == "ordinal":
            path = _repo(daemon, repo, checkout)
            try:
                tags = _new_git_tags(path, before[repo], after[repo], run_root)
                commits = _new_git_commits(path, before[repo], after[repo], run_root)
            except GitHistoryError as error:
                raise RecorderError(
                    f"Git delta could not name new objects in {repo}: {error}"
                ) from error
            if commits or tags:
                delta = _ordinal_git_delta(delta, commits, tags, names)
        items.append({"repo": repo, "delta": delta})
    if paths:
        _ordinal_response(response, paths, names["commit"])
    return items
