"""Backend-neutral TerminalRuntime contract (plan 2.2)."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from typing import Literal, Protocol, TypeIs, get_args
from uuid import UUID

from gobby.storage.terminals import AttachLocator, Terminal

NamedKey = Literal[
    "enter",
    "escape",
    "tab",
    "backspace",
    "delete",
    "insert",
    "ctrl_c",
    "ctrl_k",
    "ctrl_l",
    "ctrl_u",
    "up",
    "down",
    "left",
    "right",
    "kp0",
    "kp1",
    "kp2",
    "kp3",
    "kp4",
    "kp5",
    "kp6",
    "kp7",
    "kp8",
    "kp9",
    "kpdecimal",
    "kpplus",
    "kpminus",
    "kpmul",
    "kpdiv",
    "kpenter",
]

MAX_INPUT_PAYLOAD_BYTES = 1024 * 1024
MAX_RAW_INPUT_PAYLOAD_BYTES = 64 * 1024


def is_named_key(value: str) -> TypeIs[NamedKey]:
    """Narrow a write payload to the NamedKey contract."""
    return value in get_args(NamedKey)


@dataclass(frozen=True)
class ProcessIdentity:
    """Native process identity recorded after prepare_spawn."""

    pgid: int
    start_time: int


@dataclass
class PreparedSpawn:
    """Staged handoff between backend effect and caller acknowledgements."""

    terminal_id: UUID
    spawn_key: str
    locator: AttachLocator | None
    process: ProcessIdentity | None
    host_terminal_id: str | None
    persist_acknowledged: bool = False
    observer_bound: bool = False
    stored_locator: dict[str, object] | None = None
    locator_key: str | None = None
    pid: int | None = None
    rows: int | None = None
    cols: int | None = None

    def acknowledge_persist(self) -> None:
        self.persist_acknowledged = True

    def acknowledge_observer(self) -> None:
        self.observer_bound = True


@dataclass(frozen=True)
class TerminalHandle:
    """Committed terminal identity plus the backend locator."""

    terminal_id: UUID
    locator: AttachLocator


@dataclass
class TerminalSpawnRequest:
    """Caller-allocated spawn identity plus command payload."""

    terminal_id: UUID
    spawn_key: str
    command: list[str]
    cwd: str | None = None
    env: dict[str, str] | None = None
    rows: int | None = None
    cols: int | None = None
    title: str | None = None
    labels: dict[str, str] | None = None
    reservation_id: str | None = None
    reserve_key: str | None = None
    auth_cli: str | None = None
    # The requesting client's colours, as the gterm host's ThemeDeclaration
    # JSON. Only the native host reads it; the host validates it.
    terminal_theme: dict[str, object] | None = None
    # The spawning session's own native pane as (host_epoch, host_terminal_id).
    # A request without terminal_theme starts on that pane's current ground.
    theme_from: tuple[str, str] | None = None


# Snapshot representations every backend implements. ``text`` is plain unwrapped
# history; ``ansi`` keeps the styling escapes. Positional readers need ``text``.
SnapshotMode = Literal["text", "ansi"]


@dataclass(frozen=True)
class SnapshotResult:
    """Captured text plus UTF-8 byte counters; None means the backend cannot know."""

    text: str
    truncated: bool
    dropped_bytes: int | None
    total_bytes: int | None


@dataclass(frozen=True)
class Delivered:
    """Write reached the backend and a definitive success reply arrived."""


class IndeterminateWrite(Exception):
    """Backend effect may have landed; the reply was lost or timed out."""

    def __init__(self, detail: str = "") -> None:
        super().__init__(detail)
        self.detail = detail


@dataclass(frozen=True)
class Suppressed:
    """Automatic write skipped because this action_key is already unresolved."""

    action_key: str
    reason: str = "unresolved_write"


@dataclass(frozen=True)
class AutomaticWriteQuarantined:
    """Automatic write refused because the terminal is quarantined."""

    action_key: str
    reason: str = "automatic_write_quarantined"


@dataclass(frozen=True)
class LoopMisuse:
    """Sync bridge called on the runner loop thread; nothing was dispatched."""

    code: Literal["loop_misuse"] = "loop_misuse"


WriteOutcome = Delivered | IndeterminateWrite | Suppressed | AutomaticWriteQuarantined


class AutomaticWriteDeclined(RuntimeError):
    """The coordinator refused an automatic write before dispatch; nothing landed.

    ``reason`` is the outcome's own reason, so a caller that needs the refusal
    as an exception can report it structurally instead of as a traceback.
    """

    def __init__(self, outcome: Suppressed | AutomaticWriteQuarantined) -> None:
        super().__init__(f"automatic write declined: {outcome.reason} ({outcome.action_key})")
        self.outcome = outcome
        self.reason = outcome.reason


class UnregisteredBackendError(KeyError):
    """Raised when the runtime registry has no implementation for a backend."""

    def __init__(self, backend: str) -> None:
        super().__init__(backend)
        self.backend = backend


class CommitSpawnRefusedError(RuntimeError):
    """commit_spawn called before the caller acknowledged persist."""


class TerminalSpawnFailed(RuntimeError):
    """Backend spawn failed with a definitive, no-effect outcome."""


class InvalidSpawnKeyError(ValueError):
    """Caller-supplied spawn_key would need rewriting to be a backend name."""


class InputPayloadTooLargeError(ValueError):
    """Write payload exceeded MAX_INPUT_PAYLOAD_BYTES."""


class TerminalWriteError(RuntimeError):
    """Typed write failure that did not lose its injection stage."""

    def __init__(
        self,
        *,
        stage: Literal["none", "partial"],
        delivered_bytes: int | None = None,
    ) -> None:
        super().__init__(f"terminal write failed at stage {stage}")
        self.stage = stage
        self.delivered_bytes = delivered_bytes


class TerminalRuntime(Protocol):
    """Lifecycle, snapshot, input, resize, and attach-locator resolution.

    Continuous output streaming is deliberately outside this contract.
    """

    backend: Literal["native"]

    async def prepare_spawn(self, request: TerminalSpawnRequest) -> PreparedSpawn: ...

    async def commit_spawn(self, prepared: PreparedSpawn) -> TerminalHandle: ...

    async def is_live(self, terminal: Terminal) -> bool: ...

    async def session_present(self, terminal: Terminal) -> bool: ...

    async def snapshot(
        self, terminal: Terminal, lines: int = 50, *, mode: SnapshotMode = "text"
    ) -> SnapshotResult: ...

    async def snapshot_full(self, terminal: Terminal) -> SnapshotResult: ...

    async def write_text(self, terminal: Terminal, text: str, submit: bool) -> WriteOutcome: ...

    async def write_key(self, terminal: Terminal, key: NamedKey) -> WriteOutcome: ...

    async def write_input(self, terminal: Terminal, data: bytes) -> WriteOutcome: ...

    async def write_paste(self, terminal: Terminal, text: str) -> WriteOutcome: ...

    async def resize(self, terminal: Terminal, rows: int, cols: int) -> None: ...

    async def terminate(self, terminal: Terminal, grace_seconds: float) -> None: ...

    async def attach_locator(self, terminal: Terminal) -> AttachLocator: ...


class ObserverReservingRuntime(Protocol):
    """Native runtimes that hold an observer slot before prepare_spawn."""

    async def reserve_observer(self, terminal_id: UUID) -> Mapping[str, str]: ...


def can_reserve_observer(runtime: object) -> TypeIs[ObserverReservingRuntime]:
    """Narrow a runtime that implements native observer reservation."""
    reserve = getattr(runtime, "reserve_observer", None)
    return callable(reserve)


class TerminalRuntimeRegistry:
    """Resolves Terminal.backend to a TerminalRuntime implementation."""

    def __init__(self) -> None:
        self._runtimes: dict[str, TerminalRuntime] = {}

    def register(self, runtime: TerminalRuntime) -> None:
        self._runtimes[runtime.backend] = runtime

    def resolve(self, backend: str) -> TerminalRuntime:
        try:
            return self._runtimes[backend]
        except KeyError as exc:
            raise UnregisteredBackendError(backend) from exc
