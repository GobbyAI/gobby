"""Shared-family driver and the one collect, redact and normalize pipeline.

A daemon group is a family with its startup entry; a named group adds its own startup, and each
``daemon: own`` case is a group of one. Recording and replay run the same sequence through
``collect_redact_normalize``: collect the raw answer (capturing returned secrets before anything
else), redact every registered form, normalize, then compare or write. For a case named in the
after-pass observation block the collect step reads one window of the daemon's MCP log and keeps
only a derived marker.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass, field
from datetime import UTC, datetime
from functools import partial
from pathlib import Path
from typing import TYPE_CHECKING, Any, Protocol

from gobby.sessions.liveness_monitor import _DEFAULT_POLL_INTERVAL
from tests.contracts import b64json_placeholder, pilot_large_body, pilot_policy
from tests.contracts.comms.fake_edge import FakeEdge as FakeEdge
from tests.contracts.normalizers_v3 import Window
from tests.contracts.recorder_v3_redact import (
    SecretRegistry,
    capture_grant_files,
    capture_response_secrets,
    registry_places,
)

if TYPE_CHECKING:
    from tests.contracts.recorder_daemon_v3 import RecorderDaemon
    from tests.contracts.recorder_v3 import RunDatabase
    from tests.contracts.recorder_v3_support import ProviderEdgeLog

MCP_LOG_NAME = "mcp.log"
REPO_ROOT = Path(__file__).resolve().parents[2]
OWN_PREFIX = "own:"
OBSERVED_TAG_PREFIX = "observed:after_tool_raised:"
_HEAD_LINE = re.compile(
    rb"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}(?:[,.]\d+)? - [A-Z]+ +- \S+ - (?P<message>.*)$"
)
_RAISED = re.compile(rb"^(?P<name>[A-Za-z_][\w.]*): ")


class ReplayMismatchError(AssertionError):
    """A replayed case differs from its recording; the message holds redacted text only."""


class MarkerWindowError(RuntimeError):
    """The log window cannot be read as one case's: rotated, or more than one record matched."""


class CaseDaemon(Protocol):
    """What the pipeline needs from a running group daemon."""

    run_home: Path
    registry: SecretRegistry

    def send(self, case: Mapping[str, Any]) -> Any:
        """Send the case's materialized request and return its raw answer."""
        ...


@dataclass(frozen=True)
class Collected:
    """A case's answer after collect, redact and normalize, with its derived tags.

    ``db_delta`` and ``side_effects`` are None while the collecting daemon gathers neither; a
    replay of a case that recorded one then fails rather than passing on the response alone.
    """

    response: Any
    tags: tuple[str, ...] = ()
    window: Window | None = field(default=None, compare=False)
    db_delta: list[Any] | None = None
    side_effects: list[Any] | None = None


@dataclass(frozen=True)
class RecordedCase:
    """One recorded case, the group it ran in and the pid of that group's daemon."""

    name: str
    group: str
    daemon_pid: int
    case: dict[str, Any]


@dataclass(frozen=True)
class FamilyRecording:
    """What one family recording produced, and what the write audits saw while it ran."""

    cases: tuple[RecordedCase, ...] = ()
    in_process_writes: tuple[str, ...] = ()
    daemon_writes: tuple[str, ...] = ()


@dataclass(frozen=True)
class RecordHooks:
    """Callbacks run while a group daemon is up: once after its start, once after each case."""

    on_started: Callable[[RecorderDaemon, SecretRegistry], None] | None = None
    on_case: Callable[[RecordedCase, RecorderDaemon], None] | None = None


@dataclass(frozen=True)
class GroupPlan:
    """The groups of one family in manifest order, each with its case names."""

    groups: dict[str, list[str]] = field(default_factory=dict)


# The liveness monitor (src/gobby/sessions/liveness_monitor.py) expires, on each 30 s poll once
# the daemon is ready, an active session row whose terminal_context names no live owning process.
# A row of that shape that a seed leaves on a shared daemon is expired inside a later case's
# window, so a case whose seed names a terminal context runs on a daemon of its own.
TERMINAL_CONTEXT_KEY = "terminal_context"


def seeds_terminal_context(case: Mapping[str, Any], *, seed_dir: Path | None = None) -> bool:
    """Whether any seed step of ``case`` (its SQL file text, or the step itself) names a
    terminal context."""
    from tests.contracts.recorder_v3 import SEED_DIR
    from tests.contracts.recorder_v3_support import seed_sql_path

    directory = SEED_DIR if seed_dir is None else seed_dir
    for step in case.get("seed") or []:
        if "sql" in step:
            text = seed_sql_path(step["sql"], seed_dir=directory).read_text()
        else:
            text = json.dumps(step)
        if TERMINAL_CONTEXT_KEY in text:
            return True
    return False


def group_key(
    case: Mapping[str, Any], manifest: Mapping[str, Any], *, seed_dir: Path | None = None
) -> str:
    """The daemon group a case runs in: its family, a named group, or its own daemon.

    A case on its own daemon cannot also name a group: its startup is looked up by case name,
    so the named group's setup would be dropped without a word.
    """
    family = str(case.get("family", ""))
    if (
        case.get("daemon") == "own"
        or family not in manifest.get("shared_families", [])
        or seeds_terminal_context(case, seed_dir=seed_dir)
    ):
        if "group" in case:
            from tests.contracts.recorder_v3_startup import StartupError

            raise StartupError(
                f"{case['name']} runs on its own daemon, so its group {case['group']!r} would "
                "not apply; move that group's setup into a groups entry named by the case"
            )
        return f"{OWN_PREFIX}{case['name']}"
    if "group" in case:
        return f"{family}/{case['group']}"
    return family


# The monitor sleeps one whole interval before its first check, and that sleep starts at
# SessionLivenessMonitor.start(), which logs LIVENESS_START_MESSAGE. On a daemon of its own a
# terminal-context case is out of a poll's reach only while it ends before that logged start +
# one interval. The log stamps whole local seconds, so the start read is never later than the
# real one, and the case end is read on the same host's local wall clock.
LIVENESS_POLL_SECONDS = _DEFAULT_POLL_INTERVAL
LIVENESS_START_MESSAGE = "SessionLivenessMonitor started"
LIVENESS_START_MESSAGES = (LIVENESS_START_MESSAGE, "session liveness monitor started")
DAEMON_LOG_NAME = "daemon.log"
LOG_TIME_FORMAT = "%Y-%m-%d %H:%M:%S"
_LOG_TIME_WIDTH = len("YYYY-MM-DD HH:MM:SS")
_CROSSED = "liveness poll may have crossed this case window"


class LivenessWindowError(RuntimeError):
    """An isolated terminal-context case ended at or after its daemon's first liveness poll, or
    its daemon log names no readable monitor start to bound it by."""


def monitor_start(log_text: str, *, case_name: str) -> datetime:
    """The local wall time of the last monitor start ``log_text`` records.

    A log with no start line, or one whose time cannot be read, is refused with the named error
    and its reason; no other anchor stands in for it.
    """
    lines = [
        line
        for line in log_text.splitlines()
        if any(marker in line for marker in LIVENESS_START_MESSAGES)
    ]
    if not lines:
        raise LivenessWindowError(
            f"{case_name}: {_CROSSED} (the daemon log records no monitor start)"
        )
    stamp = lines[-1][:_LOG_TIME_WIDTH]
    try:
        return datetime.strptime(stamp, LOG_TIME_FORMAT)
    except ValueError as error:
        raise LivenessWindowError(
            f"{case_name}: {_CROSSED} (the monitor start time {stamp!r} is unreadable)"
        ) from error


def check_liveness_window(
    case: Mapping[str, Any], *, started_at: datetime, closed_at: datetime
) -> float | None:
    """Seconds from the monitor's start to the end of a terminal-context case; ``None`` for any
    other case. A case ending at or past the first poll is refused."""
    if not seeds_terminal_context(case):
        return None
    elapsed = (closed_at - started_at).total_seconds()
    if elapsed >= LIVENESS_POLL_SECONDS:
        raise LivenessWindowError(
            f"{case.get('name')}: {_CROSSED} (it ended {elapsed:.2f} s after the monitor start; "
            f"the first poll is due at {LIVENESS_POLL_SECONDS:.0f} s)"
        )
    return elapsed


def _closed_case_window(case: Mapping[str, Any], daemon: Any) -> None:
    """Check a terminal-context case that just ended against its daemon's first poll and report
    its duration. The daemon log is read only for such a case."""
    closed_at = datetime.now()
    if not seeds_terminal_context(case):
        return
    log = Path(daemon.home) / "logs" / DAEMON_LOG_NAME
    text = log.read_text(errors="replace") if log.exists() else ""
    started_at = monitor_start(text, case_name=str(case.get("name")))
    elapsed = check_liveness_window(case, started_at=started_at, closed_at=closed_at)
    sys.stderr.write(
        f"liveness window {case.get('name')}: ended {elapsed:.2f} s after the monitor start\n"
    )


def plan_groups(cases: Sequence[Mapping[str, Any]], manifest: Mapping[str, Any]) -> GroupPlan:
    """Group a family's cases by daemon, keeping manifest order inside each group."""
    groups: dict[str, list[str]] = {}
    for case in cases:
        groups.setdefault(group_key(case, manifest), []).append(str(case["name"]))
    return GroupPlan(groups=groups)


class SubsetError(ValueError):
    """A named case is unknown or belongs to another family; no daemon was started."""


def select_plan(
    templates: Sequence[Mapping[str, Any]],
    manifest: Mapping[str, Any],
    *,
    family: str,
    cases: Sequence[str] | None = None,
    reverse: bool = False,
) -> GroupPlan:
    """The groups to record for ``family``, each with its case names in recording order.

    ``templates`` are the manifest's templates of every family. With ``cases`` only the named
    cases are kept, in manifest order, and a group none of whose cases is named is left out; a
    name that is unknown or belongs to another family raises SubsetError. ``reverse`` reverses
    the order inside each group.
    """
    own = [template for template in templates if template.get("family") == family]
    if cases is not None:
        known = {str(template["name"]) for template in own}
        stray = [name for name in cases if name not in known]
        if stray:
            raise SubsetError(f"not cases of family {family}: {', '.join(stray)}")
        named = set(cases)
        own = [template for template in own if str(template["name"]) in named]
    groups = plan_groups(own, manifest).groups
    if reverse:
        groups = {group: list(reversed(names)) for group, names in groups.items()}
    return GroupPlan(groups=groups)


def group_startup(group: str, family: str, manifest: Mapping[str, Any]) -> Mapping[str, Any] | None:
    """The startup a group's daemon applies: the family startup plus the group's additions.

    A group's definitions are added to the family's, kind by kind. An own daemon looks up
    its case name in the family's groups and appends any case SQL after the family SQL.
    Other keys named by the group replace the family's values.
    """
    startup: Mapping[str, Any] | None = manifest.get("startup", {}).get(family)
    own = group.startswith(OWN_PREFIX)
    name = group.removeprefix(OWN_PREFIX) if own else group.partition("/")[2]
    if not name:
        return startup
    named = manifest.get("groups", {}).get(family, {}).get(name, {})
    if own and not named:
        return startup
    merged: dict[str, Any] = {**(startup or {}), **dict(named)}
    if own and "sql" in named:
        from tests.contracts.recorder_v3_startup import StartupError

        family_sql = (startup or {}).get("sql") or []
        case_sql = named["sql"] or []
        if not isinstance(family_sql, list) or not isinstance(case_sql, list):
            raise StartupError("the sql startup key lists .sql file names")
        merged["sql"] = [*family_sql, *case_sql]
    if "definitions" in named:
        base = dict((startup or {}).get("definitions") or {})
        for kind, items in (named.get("definitions") or {}).items():
            base[kind] = [*(base.get(kind) or []), *items]
        merged["definitions"] = base
    return merged or None


def after_tool_raise_marker(
    log_path: Path, start: int, end: int, *, server: str, tool: str
) -> dict[str, Any]:
    """Whether exactly one after-tool failure for ``server``/``tool`` lies in the byte window.

    Returns ``{"present": bool, "exception_class": str | None}`` and nothing else: no log text
    leaves this function.
    """
    if end < start or start < 0:
        raise MarkerWindowError("the log window ends before it starts")
    if not log_path.is_file():
        raise MarkerWindowError("the daemon wrote no MCP log to read the window from")
    size = log_path.stat().st_size
    if size < end:
        raise MarkerWindowError("the log is shorter than the window; it was rotated")
    with log_path.open("rb") as stream:
        stream.seek(start)
        window = stream.read(end - start)
    wanted = f"Workflow after_tool evaluation failed for {server}/{tool}:".encode()
    records: list[list[bytes]] = []
    for line in window.splitlines():
        head = _HEAD_LINE.match(line)
        if head is not None:
            records.append([head.group("message")])
        elif records:
            records[-1].append(line)
    matching = [record for record in records if record[0].startswith(wanted)]
    if len(matching) > 1:
        raise MarkerWindowError(f"{len(matching)} matching records lie in the window")
    if not matching:
        return {"present": False, "exception_class": None}
    raised: str | None = None
    for line in reversed(matching[0][1:]):
        found = _RAISED.match(line)
        if found is not None:
            raised = found.group("name").decode().rsplit(".", 1)[-1]
            break
    return {"present": True, "exception_class": raised}


def _route(case: Mapping[str, Any]) -> str:
    request = case.get("request")
    if isinstance(request, Mapping):
        return f"{request.get('method')} {request.get('path')}"
    invocation = case.get("invocation") or {}
    return f"POST /api/mcp/{invocation.get('server')}/tools/{invocation.get('tool')}"


def _grant_file_leaves() -> list[str]:
    return [str(leaf) for leaf in pilot_policy.load_policy()["GRANT_FILE_SECRET_LEAVES"]]


def _confined_fields() -> list[Mapping[str, Any]]:
    fields: list[Mapping[str, Any]] = pilot_policy.load_policy()["CONFINED_FIELDS"]
    return fields


def collect_redact_normalize(
    case: Mapping[str, Any],
    *,
    daemon: CaseDaemon,
    after_pass_observation: Mapping[str, Any] | None,
    response_secret_fields: Sequence[Mapping[str, Any]] | None = None,
    log_size: Callable[[Path], int] | None = None,
    window_start: datetime | None = None,
) -> Collected:
    """Collect one case's raw answer from ``daemon``, redact it, normalize it.

    A daemon that runs whole cases (a replay group daemon) runs this same pipeline around its
    own send and returns what it collected, with the case's observed deltas. ``window_start``
    opens the window earlier than the send, for a case whose seeds run inside it.
    """
    from tests.contracts.recorder_v3 import _normalize_response

    runner = getattr(daemon, "run_case", None)
    if runner is not None:
        collected: Collected = runner(
            case,
            after_pass_observation=after_pass_observation,
            response_secret_fields=response_secret_fields,
        )
        return collected
    observed = after_pass_observation is not None and case.get(
        "name"
    ) in after_pass_observation.get("cases", [])
    log = daemon.run_home / "logs" / MCP_LOG_NAME
    size = log_size or (lambda path: path.stat().st_size if path.exists() else 0)
    tags: tuple[str, ...] = ()
    started = window_start or datetime.now(UTC)
    if observed:
        assert after_pass_observation is not None
        before = size(log)
        raw = daemon.send(case)
        after = size(log)
        marker = after_tool_raise_marker(
            log,
            before,
            after,
            server=str(after_pass_observation["server"]),
            tool=str(after_pass_observation["tool"]),
        )
        if marker["present"]:
            tags = (f"{OBSERVED_TAG_PREFIX}{marker['exception_class']}",)
    else:
        raw = daemon.send(case)
    window = Window(start=started, end=datetime.now(UTC))
    # A grant file the send made or rewrote holds secrets the answer may echo; its declared
    # leaves are registered before anything is redacted, compared or written.
    capture_grant_files(daemon.registry, daemon.run_home, leaves=_grant_file_leaves())
    # The sender expanded the case's large-body placeholders; every exact echo becomes one again.
    raw = pilot_large_body.contract(raw, pilot_large_body.sizes(case))
    # It also encoded the case's base64url-JSON placeholders; each declared answer is made clear.
    raw = b64json_placeholder.contract_answer(case, raw)
    # The raw answer is not yet name redacted: declared fields are captured from their values, a
    # listed confined place is written as its placeholder, and name redaction then leaves every
    # place the registry wrote.
    route, fields, confined = _route(case), response_secret_fields or (), _confined_fields()
    capture_response_secrets(daemon.registry, raw, route=route, fields=fields)
    redacted = daemon.registry.redact(daemon.registry.redact_confined(raw, confined))
    keep = registry_places(redacted, route=route, fields=fields, confined=confined)
    response = _normalize_response(case, redacted, window, keep)
    return Collected(response=response, tags=tags, window=window)


def _differing_pointers(left: Any, right: Any, prefix: str = "") -> list[str]:
    """The JSON pointers at which two documents differ; no value is named."""
    if isinstance(left, Mapping) and isinstance(right, Mapping):
        found: list[str] = []
        for key in sorted(set(left) | set(right), key=str):
            if key not in left or key not in right:
                found.append(f"{prefix}/{key}")
            else:
                found.extend(_differing_pointers(left[key], right[key], f"{prefix}/{key}"))
        return found
    if isinstance(left, list) and isinstance(right, list) and len(left) == len(right):
        found = []
        for index, (one, two) in enumerate(zip(left, right, strict=True)):
            found.extend(_differing_pointers(one, two, f"{prefix}/{index}"))
        return found
    return [] if left == right else [prefix or "/"]


def replay_case(
    case: Mapping[str, Any],
    *,
    daemon: CaseDaemon,
    after_pass_observation: Mapping[str, Any] | None = None,
    response_secret_fields: Sequence[Mapping[str, Any]] | None = None,
) -> None:
    """Replay one committed case on ``daemon``; raise ReplayMismatchError on a difference."""
    from tests.contracts import pilot_scan

    collected = collect_redact_normalize(
        case,
        daemon=daemon,
        after_pass_observation=after_pass_observation,
        response_secret_fields=response_secret_fields,
    )
    text = json.dumps(collected.response, sort_keys=True)
    # Each remaining value is named by its registered kind or its shape, never by the value.
    hits = [f"registered {kind}" for kind in daemon.registry.remaining_hits(text)]
    hits.extend(pilot_scan.find_shapes(text))
    pointers = _differing_pointers(collected.response, case.get("response"))
    if hits or pointers:
        raise ReplayMismatchError(
            f"{case.get('name')}: {len(hits)} secret-shaped value(s) remain after redaction "
            f"{hits}; the answer differs at {pointers[:20]}"
        )
    for part, replayed in (
        ("db_delta", collected.db_delta),
        ("side_effects", collected.side_effects),
    ):
        recorded = [entry.get("recorded") for entry in case.get(part, []) or []]
        if recorded and replayed is None:
            raise ReplayMismatchError(f"{case.get('name')}: the recorded {part} was not collected")
        if replayed is not None and replayed != recorded:
            pointers = _differing_pointers(replayed, recorded)
            raise ReplayMismatchError(f"{case.get('name')}: the {part} differs at {pointers[:20]}")
    observed = after_pass_observation is not None and case.get(
        "name"
    ) in after_pass_observation.get("cases", [])
    if observed:
        recorded_tags = sorted(
            str(tag) for tag in case.get("tags", []) if str(tag).startswith(OBSERVED_TAG_PREFIX)
        )
        if sorted(collected.tags) != recorded_tags:
            raise ReplayMismatchError(
                f"{case.get('name')}: the derived after_tool_raised marker {list(collected.tags)} "
                f"differs from the recorded {recorded_tags}"
            )


def _recording_head() -> str:
    result = subprocess.run(
        ["git", "-C", str(REPO_ROOT), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
        check=True,
    )
    return result.stdout.strip()


def _templates(corpus_dir: Path, manifest: Mapping[str, Any]) -> list[dict[str, Any]]:
    """The template of every manifest case, of every family, in manifest order."""
    from tests.contracts.recorder_v3 import read_template

    return [
        read_template(corpus_dir / "templates" / str(name)) for name in manifest.get("cases", [])
    ]


def _seed_registry(registry: SecretRegistry, daemon: RecorderDaemon, run: Any) -> None:
    """Register every secret the run holds before its first case."""
    from tests.contracts.recorder_v3_redact import seed_from_run_home

    seed_from_run_home(registry, run_home=daemon.home, database_url=run.url)
    with run.connect() as connection:
        rows = connection.execute(
            "SELECT deployment_token, grant_signing_secret FROM deployment_runtime"
        ).fetchall()
    for token, secret in rows:
        if secret:
            registry.register(str(secret), "grant_signing_secret")
        if token:
            registry.confine(str(token), "deployment_token")
    registry.register(daemon.test_user_password, "test_user_password")
    registry.register(daemon.test_user_password_hash, "test_user_password_hash")


def _with_head(case: dict[str, Any], head: str) -> dict[str, Any]:
    from tests.contracts.corpus_v3 import V3_KEY_ORDER

    tags = [tag for tag in case.get("tags", []) if not str(tag).startswith("head:")]
    merged = {**case, "tags": [f"head:{head}", *tags]}
    return {key: merged[key] for key in V3_KEY_ORDER if key in merged}


def _daemon_write_lines(run_root: Path) -> list[str]:
    from tests.contracts.recorder_v3_isolation import daemon_write_log

    log = daemon_write_log(run_root)
    if not log.exists():
        return []
    return [str(json.loads(line)) for line in log.read_text().splitlines() if line.strip()]


def group_run_root(scratch: Path, attempt: int, ordinal: int) -> Path:
    """The run root of a group daemon's start: ``start-<attempt>/group-<ordinal>``.

    The run root is the family project, and a CLI answer can name its directory (a worktree
    path does), so the directory is named by the group's ordinal alone. The start attempt names
    its parent, so a start made again gets a fresh root under the same name.
    """
    return scratch / f"start-{attempt}" / f"group-{ordinal}"


@contextmanager
def _group_run(
    scratch: Path,
    run_roots: list[Path],
    ordinal: int,
    startup: Mapping[str, Any] | None,
    edge: ProviderEdgeLog | None,
) -> Iterator[tuple[RunDatabase, RecorderDaemon]]:
    """One start of a family group's daemon: a fresh run database and the next run root.

    Every start, a retried one too, appends its root to ``run_roots`` before it prepares
    anything, so no two starts share a root and every root's write audit is read afterwards.
    """
    from tests.contracts import recorder_v3, recorder_v3_isolation

    run_root = group_run_root(scratch, len(run_roots), ordinal)
    run_roots.append(run_root)
    with recorder_v3.open_run_database() as run:
        with recorder_v3_isolation.isolated_recorder_daemon(
            run, run_root=run_root, startup=startup, edge=edge
        ) as daemon:
            assert daemon is not None
            yield run, daemon


def record_family(
    family: str,
    *,
    corpus_dir: Path,
    scratch: Path,
    reverse: bool = False,
    real_home: Path | None = None,
    hooks: RecordHooks | None = None,
    cases: Sequence[str] | None = None,
    response_secret_fields: Sequence[Mapping[str, Any]] | None = None,
    edge: ProviderEdgeLog | None = None,
) -> FamilyRecording:
    """Record every template of one family, group by group, in manifest or reverse order.

    With ``cases`` only the named cases are recorded, and no daemon starts for a group none of
    whose cases is named. ``edge`` is the provider edge the group daemons route through; a
    recording without one is refused before any run database or daemon starts.
    ``response_secret_fields``, when given, replaces the pilot policy's answer secret fields;
    a platform family passes the pilot's fields plus its own.

    The roles each case newly records in the run database must match the role issuer block.
    The write audits watch the real ``.gobby``; a write inside this checkout, which a linked
    worktree places under it, is not counted.
    """
    from tests.contracts import corpus_v3, pilot_policy, recorder_v3, recorder_v3_isolation
    from tests.contracts.recorder_daemon_v3 import started_on_fresh_ports

    recorder_v3_isolation.require_provider_edge(edge, "a family recording")
    hooks = hooks or RecordHooks()
    policy = pilot_policy.load_policy()
    # The replay's own loader, so a recording never takes a manifest the replay refuses.
    manifest = corpus_v3.load_manifest(corpus_dir)
    every = _templates(corpus_dir, manifest)
    plan = select_plan(every, manifest, family=family, cases=cases, reverse=reverse)
    templates = {str(t["name"]): t for t in every if t.get("family") == family}
    home = real_home if real_home is not None else recorder_v3_isolation.real_home()
    head = _recording_head()
    issuers = recorder_v3_isolation.role_issuer_block()
    scratch.mkdir(parents=True, exist_ok=True)
    recorded: list[RecordedCase] = []
    in_process: list[str] = []
    daemon_writes: list[str] = []
    run_roots: list[Path] = []
    for index, (group, names) in enumerate(plan.groups.items()):
        audit_log = scratch / f"group-{index}-in-process.log"
        startup = group_startup(group, family, manifest)
        start = partial(_group_run, scratch, run_roots, index, startup, edge)
        with recorder_v3_isolation.observed_writes(home, audit_log) as audit:
            with started_on_fresh_ports(start) as (run, daemon):
                registry = SecretRegistry()
                _seed_registry(registry, daemon, run)
                check_started_inventory(startup, run)
                if hooks.on_started is not None:
                    hooks.on_started(daemon, registry)
                for name in names:
                    case = recorder_v3.record_template(
                        run,
                        daemon,
                        templates[name],
                        operator=daemon.operator_headers(),
                        scratch=scratch,
                        edge=edge,
                        registry=registry,
                        role_issuers=issuers,
                        after_pass_observation=policy["after_pass_observation"],
                        response_secret_fields=(
                            policy["RESPONSE_SECRET_FIELDS"]
                            if response_secret_fields is None
                            else response_secret_fields
                        ),
                    )
                    _closed_case_window(templates[name], daemon)
                    entry = RecordedCase(name, group, daemon.pid, _with_head(case, head))
                    recorded.append(entry)
                    if hooks.on_case is not None:
                        hooks.on_case(entry, daemon)
            if audit is not None:
                in_process.extend(audit.writes)
    for run_root in run_roots:
        daemon_writes.extend(_daemon_write_lines(run_root))
    watched = home / ".gobby"
    by_order = {name: position for position, name in enumerate(templates)}
    recorded.sort(key=lambda entry: by_order[entry.name])
    return FamilyRecording(
        cases=tuple(recorded),
        in_process_writes=recorder_v3_isolation.writes_outside_checkout(
            in_process, watched=watched
        ),
        daemon_writes=recorder_v3_isolation.writes_outside_checkout(daemon_writes, watched=watched),
    )


def record_family_to(
    family: str,
    *,
    out: Path,
    corpus_dir: Path,
    scratch: Path,
    reverse: bool = False,
    cases: Sequence[str] | None = None,
    response_secret_fields: Sequence[Mapping[str, Any]] | None = None,
    edge: ProviderEdgeLog | None = None,
) -> FamilyRecording:
    """Record one family and write each case into ``out`` through the one writer.

    Each case is checked against the registry of the group daemon that recorded it, so a value
    that group minted or returned refuses the write.
    """
    from tests.contracts import pilot_writer

    registries: list[SecretRegistry] = []

    def started(daemon: RecorderDaemon, registry: SecretRegistry) -> None:
        registries[:] = [registry]

    def write(entry: RecordedCase, daemon: RecorderDaemon) -> None:
        path = out / f"{entry.name}.json"
        pilot_writer.write_committed(path, entry.case, registry=registries[0], scratch_root=out)

    return record_family(
        family,
        corpus_dir=corpus_dir,
        scratch=scratch,
        reverse=reverse,
        hooks=RecordHooks(on_started=started, on_case=write),
        cases=cases,
        response_secret_fields=response_secret_fields,
        edge=edge,
    )


class InventoryError(AssertionError):
    """A started group daemon holds a definition row its startup does not declare."""


def check_started_inventory(startup: Mapping[str, Any] | None, run: Any) -> None:
    """Refuse a started daemon whose run database holds an undeclared definition row.

    Only a startup that declares definitions is checked: its rows are then the whole inventory,
    so a row the daemon created at start is named here.
    """
    from gobby.storage.hub.postgres import PostgresHubDatabase
    from tests.contracts import pilot_family, recorder_v3_startup

    if not startup or not startup.get("definitions"):
        return
    database = PostgresHubDatabase(run.url)
    try:
        inventory = recorder_v3_startup.definition_inventory(database)
    finally:
        database.close()
    undeclared = pilot_family.undeclared_rows(startup, inventory)
    if undeclared:
        raise InventoryError(f"the started daemon holds undeclared definitions: {undeclared}")


class GroupDaemon:
    """One running group daemon for replay: its run database, its daemon and its registry.

    ``run_case`` runs a committed case through the recorder's case sequence, which calls the
    one pipeline around its send, and returns the response and the recorded deltas it observed.
    A missing provider edge is refused before the run database opens. ``scratch`` is the case
    scratch, outside the run root; it is the run root's parent when not given.
    """

    def __init__(
        self,
        group: str,
        family: str,
        manifest: Mapping[str, Any],
        run_root: Path,
        *,
        edge: ProviderEdgeLog | None = None,
        scratch: Path | None = None,
    ):
        from contextlib import ExitStack

        from tests.contracts import recorder_v3, recorder_v3_isolation

        recorder_v3_isolation.require_provider_edge(edge, "a replay group daemon")
        self._stack = ExitStack()
        self.startup = group_startup(group, family, manifest)
        # The run root is the daemon's e2e project and git repo; cases get a scratch outside it,
        # as record_family gives them, so a CLI cwd never resolves that project or repo.
        self.scratch = run_root.parent if scratch is None else scratch
        self.edge = edge
        try:
            self.run = self._stack.enter_context(recorder_v3.open_run_database())
            self._daemon_stack = self._stack.enter_context(ExitStack())
            daemon = self._daemon_stack.enter_context(
                recorder_v3_isolation.isolated_recorder_daemon(
                    self.run, run_root=run_root, startup=self.startup, edge=edge
                )
            )
            assert daemon is not None
            self.daemon = daemon
            self.run_home = daemon.home
            self.registry = SecretRegistry()
            _seed_registry(self.registry, daemon, self.run)
            check_started_inventory(self.startup, self.run)
        except BaseException:
            self._stack.close()
            raise

    def send(self, case: Mapping[str, Any]) -> Any:
        raise NotImplementedError("a group daemon runs whole cases through run_case")

    def run_case(
        self,
        case: Mapping[str, Any],
        *,
        after_pass_observation: Mapping[str, Any] | None = None,
        response_secret_fields: Sequence[Mapping[str, Any]] | None = None,
    ) -> Collected:
        from tests.contracts import recorder_v3

        recorded, tags = recorder_v3.observe_template(
            self.run,
            self.daemon,
            case,
            operator=self.daemon.operator_headers(),
            scratch=self.scratch,
            edge=self.edge,
            registry=self.registry,
            after_pass_observation=after_pass_observation,
            response_secret_fields=response_secret_fields,
        )
        # Raised before the replay compares any delta, so a crossed window is named as such.
        _closed_case_window(case, self.daemon)
        return Collected(
            response=recorded.get("response"),
            tags=tags,
            db_delta=[entry.get("recorded") for entry in recorded.get("db_delta", []) or []],
            side_effects=[
                entry.get("recorded") for entry in recorded.get("side_effects", []) or []
            ],
        )

    def stop_daemon(self) -> None:
        """Stop the recorder and its children while keeping the seeded run database open."""
        self._daemon_stack.close()

    def close(self) -> None:
        self._stack.close()


def start_edge(root: Path) -> FakeEdge:
    """A started provider edge whose test authority lives under ``root``."""
    root.mkdir(parents=True, exist_ok=True)
    edge = FakeEdge(root)
    edge.start()
    return edge


@contextmanager
def provider_edge(root: Path) -> Iterator[FakeEdge]:
    """A provider edge started under ``root`` for the scope and stopped at its end."""
    edge = start_edge(root)
    try:
        yield edge
    finally:
        edge.stop()


class ReplayGroups:
    """A module-scoped cache of group daemons for one replay target.

    The first case of a daemon group starts that group's run database and daemon from
    ``group_startup``; ``close`` stops every daemon it started. One provider edge, started with
    the first daemon, serves every group daemon and is stopped after the last one.
    """

    def __init__(self, families: Sequence[str], *, scratch: Path) -> None:
        self.families = tuple(families)
        self.scratch = scratch
        self._daemons: dict[str, GroupDaemon] = {}
        self._edge: FakeEdge | None = None
        # Advanced before every start, so a start that raises never hands its root to the next.
        self._start_attempts = 0

    def _started_edge(self) -> FakeEdge:
        if self._edge is None:
            self._edge = start_edge(self.scratch / "edge")
        return self._edge

    def daemon_for(self, case: Mapping[str, Any]) -> CaseDaemon:
        """The running daemon of the case's group, started on first use."""
        from tests.contracts import corpus_v3
        from tests.contracts.recorder_daemon_v3 import first_start_on_fresh_ports

        family = str(case.get("family", ""))
        if family not in self.families:
            raise ValueError(f"{case.get('name')}: family {family!r} is not replayed here")
        manifest = corpus_v3.load_manifest(corpus_v3.V3_DIR)
        group = group_key(case, manifest)
        daemon = self._daemons.get(group)
        if daemon is None:
            ordinal = len(self._daemons)

            def start() -> GroupDaemon:
                run_root = group_run_root(self.scratch, self._start_attempts, ordinal)
                self._start_attempts += 1
                return GroupDaemon(
                    group,
                    family,
                    manifest,
                    run_root,
                    edge=self._started_edge(),
                    scratch=self.scratch,
                )

            # A start that loses a picked port is made again in a fresh run root of that name.
            daemon = first_start_on_fresh_ports(start)
            self._daemons[group] = daemon
        return daemon

    def close(self) -> None:
        """Stop every group daemon this cache started, then the provider edge."""
        from concurrent.futures import ThreadPoolExecutor

        daemons, self._daemons = list(self._daemons.values()), {}
        edge, self._edge = self._edge, None
        first_error: BaseException | None = None
        try:
            with ThreadPoolExecutor(max_workers=8) as pool:
                closes = [pool.submit(daemon.close) for daemon in daemons]
                for close in closes:
                    error = close.exception()
                    if first_error is None:
                        first_error = error
        finally:
            if edge is not None:
                try:
                    edge.stop()
                except BaseException:
                    if first_error is None:
                        raise
        if first_error is not None:
            raise first_error
