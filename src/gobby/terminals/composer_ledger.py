"""Composer state per terminal from input provenance, without reading the screen.

Every observation takes the next number on one ledger sequence. A terminal's
composer is clean when nothing human arrived after its clean point: the newest
submit-flagged input that a later provider submit record (``BEFORE_AGENT``, a manual
``PRE_COMPACT``, ``SESSION_START(clear)``) proved consumed. Human input is gterm
``input_activity`` and operator/attention writes; daemon writes are held text the
daemon typed itself. An interrupt key, a host event gap and a provider limit block
until a later submit is recorded or an operator releases the terminal. A terminal
the ledger never tracked reads blocked, so nothing types into a composer whose
history is unknown, until an adopting submit record (for a terminal whose input the
ledger observes) or an operator release starts it clean; a new host epoch drops the
old host's terminals.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import re
import tempfile
import threading
from collections.abc import Callable, Mapping
from contextlib import suppress
from dataclasses import asdict, dataclass, replace
from datetime import datetime
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal, Protocol

from gobby.agents.idle_detector import ComposerRead
from gobby.paths import get_gobby_home
from gobby.terminals.composer import COMPOSER_CLEAR_KEYS, composer_clear_sequence
from gobby.terminals.composer_edits import ComposerEdit, reduce_edit, summarize_write
from gobby.terminals.host_events import ControlWriteEvent, HostEvent, InputActivityEvent
from gobby.terminals.runtime import NamedKey
from gobby.utils.datetime import to_aware_utc, utc_now

if TYPE_CHECKING:
    from gobby.storage.terminals import Terminal

__all__ = [
    "ComposerLedger",
    "ComposerReleaseError",
    "LedgerRead",
    "LedgerState",
    "UnsafeReason",
    "WaitOutcome",
    "WriteOrigin",
    "bind_composer_ledger",
    "composer_drain_keys",
    "composer_ledger_path",
    "composer_unconsumed_submit_at",
    "load_ledger",
    "persist_ledger",
    "read_composer",
    "record_composer_drain",
    "record_composer_local_command",
    "record_composer_submit",
    "record_composer_wipe",
    "record_composer_command_consumed",
    "release_composer",
    "write_ledger",
]

logger = logging.getLogger(__name__)

# The daemon's ledger, bound at terminal wiring; composer gates read it.
_bound: ComposerLedger | None = None

LedgerState = Literal["blocked", "draft", "held", "empty"]
UnsafeReason = Literal["interrupt", "gap", "provider_limit"]
WaitOutcome = Literal["resumed", "abandoned", "ambiguous"]
WriteOrigin = Literal["operator", "automatic", "attention", "daemon"]
WriteKind = Literal["text", "key", "paste", "input"]

STATE_VERSION = 1
_HUMAN_ORIGINS = frozenset({"operator", "attention"})
_INTERRUPT_KEYS = frozenset({"escape", "ctrl_c"})
# The reason a composer read gives when its only human input moved the cursor or sent control
# keys: the draft holds no typed text, so an idle empty pane frame can confirm it empty.
CURSOR_DRAFT_REASON = "cursor"
# The reason a composer read gives when daemon text is held although its Enter was pressed longer
# ago than a submit record may wait for a worker: nothing is left that would settle it.
UNRECORDED_SUBMIT_REASON = "unrecorded_submit"
# Terminal replies are answers the viewer gives to the program's own queries (cursor
# position, device attributes, DSR, DECRPM, kitty flags, DCS, OSC). They edit nothing,
# so a composer holding only replies stays empty.
_TERMINAL_REPLIES = (
    r"\x1b\[\d+;\d+R|\x1b\[0n|\x1b\[>[\d;]*c|\x1b\[\?[\d;]*c|\x1b\[\?[\d;]*\$y|"
    r"\x1b\[\?\d+u|\x1bP[^\x1b]*\x1b\\|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"
)
_INPUT_CONTROLS = re.compile(
    r"\x1b\[M[\s\S]{3}|\x1b\[<\d+;\d+;\d+[Mm]|\x1b\[[IO]|"
    rf"{_TERMINAL_REPLIES}|"
    r"(?P<cursor>\x1b\[[\d;]*[ABCD]|\x1bO[ABCD])"
)


def _moves_cursor(payload: str) -> bool:
    return any(match.group("cursor") is not None for match in _INPUT_CONTROLS.finditer(payload))


_CONTROL_CHARS = re.compile(r"[\x00-\x1f\x7f]")
# Named keys that add no text: submits, interrupts, cursor and erase keys, and screen clears.
_UNTYPED_KEYS = frozenset(
    {
        "enter",
        "kpenter",
        "escape",
        "ctrl_c",
        "ctrl_k",
        "ctrl_l",
        "ctrl_u",
        "backspace",
        "delete",
        "up",
        "down",
        "left",
        "right",
    }
)


def _types_text(kind: WriteKind, payload: str, text: str) -> bool:
    """Whether a human write can put typed text in the composer; control-only input cannot."""
    if kind == "key":
        return payload not in _UNTYPED_KEYS
    return bool(_CONTROL_CHARS.sub("", text))


@dataclass(frozen=True)
class LedgerRead:
    """``blocked`` and ``draft`` refuse typing; ``held`` is daemon text (``pending``,
    ``None`` when unknown); ``empty`` admits typing without a drain.

    ``unsubmitted`` marks known held text that no Enter followed: a write the daemon
    stopped between its text and its submit."""

    state: LedgerState
    reason: str | None = None
    pending: str | None = None
    unsubmitted: bool = False

    def holds(self, payload: str) -> bool:
        """Whether the held daemon text is exactly ``payload``, ignoring whitespace runs."""
        return (
            self.state == "held"
            and self.pending is not None
            and " ".join(self.pending.split()) == " ".join(payload.split())
        )


@dataclass
class _Entry:
    clean_seq: int
    human_seq: int = 0
    typed_seq: int = 0
    unsafe: str | None = None
    unsafe_seq: int = 0
    flagged_seq: int = 0
    unflagged_seq: int = 0
    pending_seq: int = 0
    pending_text: str | None = None
    wait_clean: bool | None = None
    dialog_seq: int = 0
    dialog_interrupt: bool = False
    interrupt_prior_human_seq: int | None = None
    interrupt_at: float | None = None
    flagged_at: float | None = None
    # When the daemon last pressed Enter, unless a person pressed it since.
    daemon_enter_at: float | None = None
    edit_count: int | None = None
    edit_anchor: int = 0
    edit_source: str | None = None


@dataclass(frozen=True)
class WriteReceipt:
    """Provisional accounting, valid only while this terminal's entry is unchanged."""

    terminal_id: str
    entry: _Entry
    expected: _Entry
    human_seq: int
    edit_count: int | None
    edit_anchor: int
    edit_source: str | None


class ComposerLedger:
    """Thread-safe composer ledger; hooks call it from threads, the host reader from the loop."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._input_changed = threading.Condition(self._lock)
        self._seq = 0
        self._entries: dict[str, _Entry] = {}
        self._host: tuple[str, int] | None = None
        # On restore or reconnect await a subscription (None), then its last replay
        # sequence. Zero means delivery can use the ledger again.
        self._replay_until: int | None = 0
        self.version = 0
        # Seconds a submit record may wait for a worker; terminal wiring binds the live value.
        self.submit_wait: Callable[[], float] = _default_submit_wait

    @property
    def host_cursor(self) -> tuple[str, int] | None:
        return self._host

    @property
    def has_open_waits(self) -> bool:
        with self._lock:
            return any(entry.wait_clean is not None for entry in self._entries.values())

    def read(self, terminal_id: str) -> LedgerRead:
        with self._lock:
            entry = self._entries.get(terminal_id)
            return LedgerRead("blocked", "untracked") if entry is None else _read(entry)

    def read_for_delivery(self, terminal_id: str) -> ComposerRead:
        """Never authorize typing or retrying Enter from an unreconciled snapshot."""
        with self._lock:
            if self._replay_until != 0:
                return ComposerRead("unknown")
            entry = self._entries.get(terminal_id)
            if entry is None:
                return ComposerRead("unknown", reason="untracked")
            read = _read(entry)
            if read.state == "blocked":
                return ComposerRead("unknown", reason=read.reason)
            if read.state == "draft" and _cursor_only(entry):
                return ComposerRead("draft", reason=CURSOR_DRAFT_REASON)
            entered_at = (
                _unsettled_enter_at(entry)
                if read.state == "held" and not read.unsubmitted
                else None
            )
        reason = None
        if entered_at is not None and utc_now().timestamp() - entered_at >= self.submit_wait():
            reason = UNRECORDED_SUBMIT_REASON
        return ComposerRead(read.state, read.pending, reason, read.unsubmitted)

    def release(self, terminal_id: str) -> None:
        """Start ``terminal_id`` clean now: an operator vouching for its composer."""
        with self._lock:
            self._entries[terminal_id] = _Entry(clean_seq=self._next())

    def cursor_mark(self, terminal_id: str) -> int | None:
        """The human input mark of a cursor-only draft; ``None`` for any other composer state.

        The mark is the draft's last human input. A wake's drain keys clear a cursor-only
        draft before it types, so this is the one draft a wake may type over.
        """
        with self._lock:
            entry = self._entries.get(terminal_id)
            if self._replay_until != 0 or entry is None or not _cursor_only(entry):
                return None
            return entry.human_seq

    def record_spawn(self, terminal_id: str, epoch: str) -> None:
        """A terminal committed on host ``epoch`` starts with an empty composer.

        A spawn can commit on a new host before the event reader resubscribes. The ledger
        moves to that host from before its first event, so the reader replays it from the
        start; the old host's terminals died with it. An empty ``epoch`` moves nothing.
        """
        with self._lock:
            if epoch and (self._host is None or self._host[0] != epoch):
                self._entries.clear()
                self._host = (epoch, 0)
                self._replay_until = 0
            self._entries[terminal_id] = _Entry(clean_seq=self._next())

    def await_subscription(self) -> None:
        """Withhold delivery before opening or replacing an event stream."""
        with self._lock:
            self._replay_until = None

    def observe_host_event(self, event: HostEvent, *, writer_connection: str | None = None) -> None:
        """Advance the host cursor; edits are human, an exit drops its terminal.

        Another host's event is ignored: the reader resumes on the live host, and a spawn
        may have moved the ledger there while a dead host's stream drained.
        """
        with self._lock:
            if self._host is not None and (
                self._host[0] != event.epoch or event.seq <= self._host[1]
            ):
                return
            restoring = self._replay_until != 0
            if self._replay_until and self._host is not None:
                if event.seq != self._host[1] + 1:
                    self._mark_gap()
                if event.seq >= self._replay_until:
                    self._replay_until = 0
            self._host = (event.epoch, event.seq)
            self.version += 1
            if isinstance(event, ControlWriteEvent):
                # This daemon records its own writes before dispatch. A replayed
                # or foreign write has no such guarantee in the saved ledger.
                if restoring or writer_connection != event.connection_id:
                    self._mark_gap(frozenset((event.terminal_id,)))
                return
            if not isinstance(event, InputActivityEvent):
                self._entries.pop(event.terminal_id, None)
                return
            entry = self._entries.get(event.terminal_id)
            if entry is not None:
                # A viewer report (focus, mouse, reply) edits nothing; every other host
                # input may edit the composer, so it drafts it.
                if not event.submit and event.interrupt is None and event.effect == "control":
                    return
                self._human(
                    entry,
                    submit=event.submit,
                    interrupt=event.interrupt is not None,
                    typed=event.effect == "edit",
                    edits=event.edits,
                    summarized=event.edit_summary_present,
                )

    def observe_write(
        self,
        terminal_id: str,
        *,
        origin: WriteOrigin,
        kind: WriteKind,
        payload: str,
        submit: bool = False,
        confirmed: bool = True,
    ) -> WriteReceipt | None:
        with self._lock:
            entry = self._entries.get(terminal_id)
            if entry is None:
                return None
            if origin in _HUMAN_ORIGINS:
                text = _INPUT_CONTROLS.sub("", payload)
                is_submit = (
                    submit
                    or (kind == "key" and payload in {"enter", "kpenter"})
                    or (
                        kind == "input"
                        and ("\r" in text or "\x1bOM" in text)
                        and "\x1b[200~" not in payload
                    )
                )
                is_interrupt = kind == "key" and payload in _INTERRUPT_KEYS
                # A viewer report (focus, mouse, reply) edits nothing and never comes from a
                # person, so a pane click cannot block every wake. Any other human input
                # fails closed: a cursor key recalls history and control-only input may
                # delete or rewrite the composer, so it stays a draft until a submit or
                # drain confirms it empty.
                viewer_report = kind == "input" and not text and not _moves_cursor(payload)
                if is_submit or is_interrupt or not viewer_report:
                    self._human(
                        entry,
                        submit=is_submit,
                        interrupt=is_interrupt,
                        typed=_types_text(kind, payload, text),
                        edits=summarize_write(kind, payload, submit=submit),
                        summarized=True,
                        source="operator",
                    )
                    if not confirmed:
                        human_seq, count = entry.human_seq, entry.edit_count
                        entry.human_seq = self._next()
                        entry.edit_count = None
                        return WriteReceipt(
                            terminal_id,
                            entry,
                            replace(entry),
                            human_seq,
                            count,
                            entry.edit_anchor,
                            entry.edit_source,
                        )
                return None
            seq = self._next()
            entry.edit_count = None
            if kind == "key":
                if payload == "enter":
                    entry.flagged_seq = seq
                    entry.daemon_enter_at = utc_now().timestamp()
                elif payload in COMPOSER_CLEAR_KEYS:
                    # A clear key removes an unknown amount (one Codex backspace is one
                    # character), so only a sized drain's record empties the entry.
                    if entry.pending_seq > entry.clean_seq:
                        entry.pending_text = None
                else:
                    # An interrupt may restore the prompt; another key may edit it.
                    entry.pending_seq, entry.pending_text = seq, None
                return None
            prior = entry.pending_text if entry.pending_seq > entry.clean_seq else ""
            known = prior is not None and kind != "input"
            entry.pending_seq = seq
            entry.pending_text = f"{prior}{payload}" if known else None
            if submit or (kind == "input" and "\r" in payload):
                entry.flagged_seq = seq
                entry.daemon_enter_at = utc_now().timestamp()
        return None

    def confirm_write(self, receipt: WriteReceipt | None) -> None:
        """Accept reversible accounting only for delivered, uninterrupted writes."""
        if receipt is None:
            return
        with self._lock:
            entry = self._entries.get(receipt.terminal_id)
            if entry is receipt.entry and entry == receipt.expected:
                entry.human_seq = receipt.human_seq
                entry.edit_count = receipt.edit_count
                entry.edit_anchor = receipt.edit_anchor
                entry.edit_source = receipt.edit_source
                self._next()

    def record_drain(self, terminal_id: str) -> None:
        """The caller drained every character of the held daemon text it read."""
        with self._lock:
            entry = self._entries.get(terminal_id)
            if entry is not None:
                entry.pending_seq, entry.pending_text = 0, None

    def record_command_consumed(self, terminal_id: str, command: str) -> None:
        """A provider boundary consumed this exact daemon command, preserving later input."""
        with self._lock:
            entry = self._entries.get(terminal_id)
            if (
                entry is not None
                and entry.pending_text is not None
                and entry.pending_text.rstrip("\r\n") == command
                and entry.pending_seq > entry.clean_seq
            ):
                entry.clean_seq = entry.pending_seq
                self._next()

    def record_submit(
        self, terminal_id: str, *, adopt: bool = False, input_timeout: float = 0.0
    ) -> None:
        """A provider recorded a submit: flagged input up to now left the composer.

        The prompt reached the composer, so no dialog held the input before it. With
        ``adopt``, an untracked terminal whose input the ledger observes, such as one
        bound before the ledger existed, starts clean at the submit: the provider just
        consumed its composer.

        A native hook worker may wait briefly for input still in the host event
        stream. Wait only for an observed submit; the hook never leaves a credit
        that could consume unrelated future input after a timeout.
        """
        with self._lock:
            entry = self._entries.get(terminal_id)
            if entry is None and adopt:
                # Observe the native Enter while waiting, even for a pre-existing seat.
                entry = _Entry(clean_seq=self._next())
                self._entries[terminal_id] = entry
            if entry is not None and input_timeout > 0:
                observed = entry
                self._input_changed.wait_for(
                    lambda: (
                        self._entries.get(terminal_id) is not observed
                        or observed.flagged_seq > observed.clean_seq
                        or observed.unflagged_seq > observed.clean_seq
                    ),
                    timeout=input_timeout,
                )
                entry = self._entries.get(terminal_id)
            if entry is None:
                return
            _close_wait(entry, "resumed")
            seq = self._next()
            if entry.unflagged_seq > entry.clean_seq:
                # A host without the submit flag cannot say which chunk submitted.
                entry.clean_seq = seq
            elif entry.flagged_seq > entry.clean_seq:
                entry.clean_seq = entry.flagged_seq

    def record_late_submit(self, terminal_id: str, *, submitted_at: datetime) -> None:
        """A submit record that waited for a worker settles an Enter no newer than itself.

        Input typed after that Enter stays a draft, and a later interrupt or gap still
        blocks. The record is not of the present, so it adopts no untracked terminal, waits
        for no input and leaves an open dialog wait open. An Enter without a known time
        stays unsettled.
        """
        with self._lock:
            entry = self._entries.get(terminal_id)
            entered_at = None if entry is None else _unsettled_enter_at(entry)
            if (
                entry is None
                or entered_at is None
                or to_aware_utc(submitted_at).timestamp() < entered_at
            ):
                return
            entry.clean_seq = entry.flagged_seq
            self._next()

    def record_queued_submit(self, terminal_id: str, *, consumed_at: datetime) -> None:
        """A consumed queued prompt settles its flagged submit and any live interrupt.

        The queued prompt was submitted while a turn ran, so no submit record saw its
        Enter. Without a live block, consume only its flagged submit: unflagged input
        is never proven to be the prompt, so it stays a draft. A live interrupt
        consumes only a flagged submit before that boundary; later input and
        unsubmitted edits on either side remain drafts. An unknown or newer interrupt
        stays blocked. Interrupt time is daemon receipt time: a delayed host event
        received after transcript consumption fails safe until the next submit.
        """
        with self._lock:
            entry = self._entries.get(terminal_id)
            if entry is None:
                return
            if entry.unsafe is None or entry.unsafe_seq <= entry.clean_seq:
                entry.clean_seq = max(entry.clean_seq, entry.flagged_seq)
                self._next()
                return
            if (
                entry.unsafe != "interrupt"
                or entry.interrupt_prior_human_seq is None
                or entry.interrupt_at is None
                or entry.interrupt_at >= to_aware_utc(consumed_at).timestamp()
            ):
                return
            if entry.flagged_seq <= entry.unsafe_seq:
                entry.clean_seq = max(entry.clean_seq, entry.flagged_seq)
            if entry.human_seq == entry.unsafe_seq:
                entry.human_seq = entry.interrupt_prior_human_seq
            entry.unsafe = None
            entry.interrupt_prior_human_seq = None
            self._next()

    def unconsumed_submit_at(self, terminal_id: str) -> float | None:
        """Receipt time of a flagged submit that no provider record has settled, or ``None``."""
        with self._lock:
            entry = self._entries.get(terminal_id)
            return None if entry is None else _unconsumed_flagged_at(entry)

    def record_local_command(self, terminal_id: str, *, row_at: datetime) -> None:
        """A local slash command row written at or after the flagged submit settles it.

        Claude runs typed slash commands natively, so no hook records their submit. The
        command's transcript row proves the flagged input left the composer when it was
        written at or after the submit's receipt time. An older row, input typed after
        the submit, or a live interrupt or gap block leaves the draft.
        """
        with self._lock:
            entry = self._entries.get(terminal_id)
            if entry is None:
                return
            flagged_at = _unconsumed_flagged_at(entry)
            if flagged_at is None or to_aware_utc(row_at).timestamp() < flagged_at:
                return
            entry.clean_seq = entry.flagged_seq
            self._next()

    def open_wait(self, terminal_id: str) -> None:
        with self._lock:
            entry = self._entries.get(terminal_id)
            if entry is None:
                return
            self.version += 1
            entry.wait_clean = _read(entry).state in {"empty", "held"}
            entry.dialog_seq, entry.dialog_interrupt = 0, False

    def close_wait(self, terminal_id: str, outcome: WaitOutcome) -> None:
        """A resumed wait consumed its dialog input; any other outcome leaves it human."""
        with self._lock:
            entry = self._entries.get(terminal_id)
            if entry is not None and _close_wait(entry, outcome):
                self.version += 1

    def block(self, terminal_id: str, reason: UnsafeReason) -> None:
        with self._lock:
            entry = self._entries.get(terminal_id)
            if entry is not None:
                entry.unsafe, entry.unsafe_seq = reason, self._next()
                entry.edit_count = None

    def resume_host(
        self,
        epoch: str,
        seq: int,
        *,
        since: int | None,
        gap: bool,
        composer_gap: frozenset[str] | None = None,
        composer_floor: int | None = None,
    ) -> None:
        """Re-anchor on a host subscription at ``(epoch, seq)`` that replays after ``since``.

        A new epoch is a new host, whose predecessor's terminals died with it. In the
        same epoch, a gap blocks all terminals unless the host can account for every
        change since our saved cursor. Ordinary replay leaves the cursor in place
        until each event has been observed.
        """
        with self._lock:
            cursor = self._host
            if cursor is not None and cursor[0] != epoch:
                self._entries.clear()
            elif cursor is None or seq < cursor[1]:
                self._mark_gap()
            elif gap:
                complete = (
                    since == cursor[1]
                    and seq > cursor[1]
                    and composer_floor is not None
                    and composer_floor <= cursor[1]
                )
                self._mark_gap(composer_gap if complete else None)
            elif cursor[1] < seq and (since is None or since > cursor[1]):
                self._mark_gap()
            else:
                # A replayable ring need not cover earlier control writes.
                # Keep reading that replay even if the snapshot is unusable.
                if composer_floor is None or cursor[1] < composer_floor:
                    self._mark_gap()
                self._replay_until = seq if seq > cursor[1] else 0
                return
            self._replay_until = 0
            self._host = (epoch, seq)
            self.version += 1

    def to_state(self) -> dict[str, Any]:
        with self._lock:
            return {
                "version": STATE_VERSION,
                "seq": self._seq,
                "host": list(self._host) if self._host is not None else None,
                "terminals": {key: asdict(entry) for key, entry in self._entries.items()},
            }

    @classmethod
    def from_state(cls, state: Mapping[str, Any]) -> ComposerLedger:
        if state.get("version") != STATE_VERSION:
            raise ValueError(f"unsupported composer ledger version: {state.get('version')!r}")
        ledger = cls()
        ledger._seq = int(state["seq"])
        host = state["host"]
        if host is not None:
            if (
                not isinstance(host, list)
                or len(host) != 2
                or not isinstance(host[0], str)
                or not host[0]
                or type(host[1]) is not int
                or host[1] < 0
            ):
                raise ValueError("invalid saved composer host cursor")
            ledger._host = (host[0], host[1])
        ledger._replay_until = None
        # Editing history is process-local. In particular, never infer history for old
        # dirty entries. A confirmed-empty read can establish a fresh anchor on input.
        ledger._entries = {
            str(key): _Entry(
                **{
                    k: v
                    for k, v in value.items()
                    if k not in {"edit_count", "edit_anchor", "edit_source"}
                }
            )
            for key, value in state["terminals"].items()
        }
        return ledger

    def _next(self) -> int:
        self._seq += 1
        self.version += 1
        self._input_changed.notify_all()
        return self._seq

    def _human(
        self,
        entry: _Entry,
        *,
        submit: bool | None,
        interrupt: bool,
        typed: bool,
        edits: tuple[ComposerEdit, ...] | None = None,
        summarized: bool = False,
        source: str = "host",
    ) -> None:
        if _read(entry).state == "empty":
            entry.edit_count, entry.edit_anchor = 0, entry.clean_seq
        elif entry.edit_source != source:
            # Host events and daemon writes have different receipt paths. Until they
            # share a PTY ordering receipt, never cancel edits across those paths.
            entry.edit_count = None
        entry.edit_source = source
        if edits is None or interrupt or entry.wait_clean:
            entry.edit_count = None
            self._human_activity(entry, submit=submit, interrupt=interrupt, typed=typed)
            if summarized and submit and not entry.wait_clean:
                # A summary that cannot locate Enter cannot prove that nothing followed
                # it in the same PTY chunk. A later confirmed submit can settle this.
                self._human_activity(entry, submit=False, interrupt=False, typed=True)
            return
        for edit in edits:
            self._human_activity(
                entry, submit=edit.op == "submit", interrupt=False, typed=edit.op == "insert"
            )
            if edit.op == "submit":
                entry.edit_anchor = entry.flagged_seq
                entry.unflagged_seq = 0
            entry.edit_count = reduce_edit(entry.edit_count, edit)
            if entry.edit_count == 0:
                entry.human_seq = entry.edit_anchor

    def _human_activity(
        self, entry: _Entry, *, submit: bool | None, interrupt: bool, typed: bool
    ) -> None:
        seq = self._next()
        if typed:
            entry.typed_seq = seq
        if entry.wait_clean:
            entry.dialog_seq = seq
            entry.dialog_interrupt = entry.dialog_interrupt or interrupt
            return
        if interrupt and entry.unsafe in {None, "interrupt"}:
            if entry.unsafe != "interrupt" or entry.human_seq != entry.unsafe_seq:
                entry.interrupt_prior_human_seq = entry.human_seq
            entry.unsafe, entry.unsafe_seq = "interrupt", seq
            entry.interrupt_at = utc_now().timestamp()
        entry.human_seq = seq
        if submit is None:
            entry.unflagged_seq = seq
        elif submit:
            entry.flagged_seq = seq
            entry.flagged_at = utc_now().timestamp()
            entry.daemon_enter_at = None

    def _mark_gap(self, changed: frozenset[str] | None = None) -> None:
        seq = self._next()
        for terminal_id, entry in self._entries.items():
            if changed is not None and terminal_id not in changed:
                continue
            entry.unsafe, entry.unsafe_seq = "gap", seq
            entry.edit_count = None


def _close_wait(entry: _Entry, outcome: WaitOutcome) -> bool:
    """Close ``entry``'s open wait; whether one was open."""
    if entry.wait_clean is None:
        return False
    if entry.dialog_seq and outcome != "resumed":
        entry.human_seq = max(entry.human_seq, entry.dialog_seq)
        if entry.dialog_interrupt:
            entry.unsafe, entry.unsafe_seq = "interrupt", entry.dialog_seq
    entry.wait_clean, entry.dialog_seq, entry.dialog_interrupt = None, 0, False
    return True


def _cursor_only(entry: _Entry) -> bool:
    """A draft that neither typed text nor held daemon text has reached since it was clean.

    Held daemon text under a cursor key is still daemon text, which no wake replaces.
    """
    return (
        _read(entry).state == "draft"
        and entry.typed_seq <= entry.clean_seq
        and entry.pending_seq <= entry.clean_seq
    )


def _read(entry: _Entry) -> LedgerRead:
    if entry.unsafe is not None and entry.unsafe_seq > entry.clean_seq:
        return LedgerRead("blocked", entry.unsafe)
    if entry.human_seq > entry.clean_seq:
        return LedgerRead("draft")
    if entry.pending_seq > entry.clean_seq:
        return LedgerRead(
            "held",
            pending=entry.pending_text,
            unsubmitted=entry.pending_text is not None and entry.pending_seq > entry.flagged_seq,
        )
    return LedgerRead("empty")


def _default_submit_wait() -> float:
    from gobby.config.hooks import HookTimeoutConfig

    return HookTimeoutConfig().composer_submit_wait_seconds


def _unsettled_enter_at(entry: _Entry) -> float | None:
    """When the Enter no submit record has settled was pressed, or ``None`` when unknown."""
    if entry.flagged_seq <= entry.clean_seq:
        return None
    if entry.human_seq == entry.flagged_seq:
        return entry.flagged_at
    return entry.daemon_enter_at


def _unconsumed_flagged_at(entry: _Entry) -> float | None:
    """Receipt time of a flagged submit that is the composer's last human input.

    Input typed after the submit, or a live interrupt or gap block, leaves no proof that
    the submitted text is the only text that left the composer. A state written before
    ``flagged_at`` existed carries no receipt time and stays unsettled.
    """
    if entry.flagged_seq <= entry.clean_seq or entry.human_seq != entry.flagged_seq:
        return None
    if entry.unsafe is not None and entry.unsafe_seq > entry.clean_seq:
        return None
    return entry.flagged_at


def bind_composer_ledger(ledger: ComposerLedger | None) -> None:
    """Bind the daemon's ledger for composer gates; ``None`` unbinds it."""
    global _bound
    _bound = ledger


def read_composer(terminal_id: str) -> ComposerRead:
    """The bound ledger's composer read; blocked, untracked and unbound read ``unknown``.

    A blocked or untracked entry carries its block reason; an unbound ledger has none. A
    cursor-only draft reads ``draft`` with the cursor reason, which withholds a wake and
    raises the seat's attention item.
    """
    if _bound is None:
        return ComposerRead("unknown")
    return _bound.read_for_delivery(terminal_id)


def composer_drain_keys(terminal_id: str, cli_source: str | None) -> tuple[NamedKey, ...]:
    """The standard drain pass, led by one backspace per character of held daemon text.

    Codex binds no line-clear key and one backspace removes one character, so only a
    drain sized to the text the ledger holds can empty it. Read it before sending:
    the first backspace makes the held text unknown.
    """
    read = read_composer(terminal_id)
    backspace: NamedKey = "backspace"
    sized = (backspace,) * len(read.line) if read.state == "held" and read.line else ()
    return (*sized, *composer_clear_sequence(cli_source))


def record_composer_drain(terminal_id: str) -> None:
    """Record on the bound ledger that a drain sized to the held text emptied it."""
    if _bound is not None:
        _bound.record_drain(terminal_id)


def record_composer_wipe(terminal_id: str) -> None:
    """Start the composer clean after a wipe that left no draft on screen.

    Only a composer owner that discards whatever it holds (set_handoff) may call this.
    """
    if _bound is not None:
        _bound.release(terminal_id)


def record_composer_submit(terminal_id: str) -> None:
    """Record on the bound ledger that the provider consumed the flagged input."""
    if _bound is not None:
        _bound.record_submit(terminal_id)


def record_composer_command_consumed(terminal_id: str, command: str) -> None:
    """Acknowledge only a matching daemon command on the bound ledger."""
    if _bound is not None:
        _bound.record_command_consumed(terminal_id, command)


def composer_unconsumed_submit_at(terminal_id: str) -> float | None:
    """Receipt time of the bound ledger's unsettled flagged submit, or ``None``."""
    if _bound is None:
        return None
    return _bound.unconsumed_submit_at(terminal_id)


def record_composer_local_command(terminal_id: str, *, row_at: datetime) -> None:
    """Settle the bound ledger's flagged submit with a local command row."""
    if _bound is not None:
        _bound.record_local_command(terminal_id, row_at=row_at)


class LiveTerminalLookup(Protocol):
    def resolve_live_for_session_id(self, session_id: str) -> Terminal | None: ...


class ComposerReleaseError(Exception):
    """The valve refused; ``code`` is the stable error code callers return."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code


def release_composer(
    terminals: LiveTerminalLookup, session_id: str, *, caller_session_id: str | None
) -> str:
    """The operator valve: vouch that ``session_id``'s composer is empty and start it clean.

    The target session cannot vouch for itself: its own composer is the one in doubt.
    Returns the released terminal id.
    """
    if caller_session_id == session_id:
        raise ComposerReleaseError("self_release", "A session cannot release its own composer")
    ledger = _bound
    if ledger is None:
        raise ComposerReleaseError("ledger_unavailable", "No composer ledger is running")
    terminal = terminals.resolve_live_for_session_id(session_id)
    if terminal is None:
        raise ComposerReleaseError("no_live_terminal", f"Session {session_id} has no live terminal")
    ledger.release(terminal.id)
    logger.info("Released the composer of terminal %s (session %s)", terminal.id, session_id)
    return terminal.id


def composer_ledger_path() -> Path:
    return get_gobby_home() / "runtime" / "composer_ledger.json"


def write_ledger(ledger: ComposerLedger, path: Path) -> None:
    """Replace ``path`` atomically with an owner-only snapshot of ``ledger``."""
    data = json.dumps(ledger.to_state(), separators=(",", ":")).encode()
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.")
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
        os.replace(temporary, path)
    except BaseException:
        with suppress(FileNotFoundError):
            os.unlink(temporary)
        raise


def load_ledger(path: Path) -> ComposerLedger:
    """Restore the state file; an unreadable one restores nothing, so every seat reads blocked."""
    try:
        return ComposerLedger.from_state(json.loads(path.read_text(encoding="utf-8")))
    except FileNotFoundError:
        return ComposerLedger()
    except (OSError, ValueError, TypeError, KeyError, IndexError, AttributeError) as exc:
        logger.warning(
            "Composer ledger state %s unreadable; every seat starts blocked: %s", path, exc
        )
        return ComposerLedger()


async def persist_ledger(ledger: ComposerLedger, path: Path, *, interval: float = 1.0) -> None:
    """Rewrite the state file at most once per ``interval`` while the ledger changes."""
    saved = ledger.version
    try:
        while True:
            await asyncio.sleep(interval)
            version = ledger.version
            if version != saved:
                await asyncio.to_thread(write_ledger, ledger, path)
                saved = version
    finally:
        if ledger.version != saved:
            write_ledger(ledger, path)
