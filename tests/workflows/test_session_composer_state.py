"""The rule helper that reads a target session's composer from the keystroke ledger."""

from types import SimpleNamespace
from typing import Literal

import pytest

from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.terminals.composer_ledger import ComposerLedger
from gobby.workflows import condition_helpers_sessions
from gobby.workflows.condition_helpers_sessions import (
    session_composer_state,
    session_condition_helpers,
)

pytestmark = pytest.mark.unit

TERMINAL_ID = "term-composer-state"


class _Terminals:
    """Stands in for the terminal store: one live terminal for one session."""

    live_session_id: str | None = None

    def __init__(self, _db: object) -> None:
        pass

    def resolve_live_for_session_id(self, session_id: str) -> SimpleNamespace | None:
        if session_id == self.live_session_id:
            return SimpleNamespace(id=TERMINAL_ID)
        return None


@pytest.fixture
def seats(temp_db: HubDatabase, monkeypatch: pytest.MonkeyPatch) -> tuple[SessionManager, str, str]:
    sessions = SessionManager(temp_db)
    caller, target = (
        sessions.register_session(
            external_id=external_id, machine_id=None, source="claude", project_id=None
        )
        for external_id in ("composer-caller", "composer-target")
    )
    monkeypatch.setattr(_Terminals, "live_session_id", target)
    monkeypatch.setattr(condition_helpers_sessions, "TerminalManager", _Terminals)
    return sessions, caller, target


def test_an_unseeded_terminal_reads_unknown(
    seats: tuple[SessionManager, str, str], composer_ledger: ComposerLedger
) -> None:
    sessions, caller, target = seats

    assert session_composer_state(sessions, caller, target) == "unknown"


def test_a_clean_seat_reads_empty(
    seats: tuple[SessionManager, str, str], composer_ledger: ComposerLedger
) -> None:
    sessions, caller, target = seats
    composer_ledger.record_spawn(TERMINAL_ID, "")

    assert session_composer_state(sessions, caller, target) == "empty"


@pytest.mark.parametrize(("origin", "state"), [("operator", "draft"), ("daemon", "held")])
def test_unsubmitted_text_reads_as_its_writer_left_it(
    seats: tuple[SessionManager, str, str],
    composer_ledger: ComposerLedger,
    origin: Literal["operator", "daemon"],
    state: str,
) -> None:
    sessions, caller, target = seats
    composer_ledger.record_spawn(TERMINAL_ID, "")
    composer_ledger.observe_write(TERMINAL_ID, origin=origin, kind="text", payload="half a line")

    assert session_composer_state(sessions, caller, target) == state


def test_the_table_entry_reads_the_same_state(
    seats: tuple[SessionManager, str, str], composer_ledger: ComposerLedger
) -> None:
    sessions, caller, target = seats
    composer_ledger.record_spawn(TERMINAL_ID, "")

    helper = session_condition_helpers(sessions)["session_composer_state"]

    assert helper(caller, target) == "empty"


def test_a_session_without_a_live_terminal_reads_none(
    seats: tuple[SessionManager, str, str], composer_ledger: ComposerLedger
) -> None:
    sessions, caller, _target = seats

    assert session_composer_state(sessions, caller, caller) == "none"


@pytest.mark.parametrize(
    ("caller_ref", "target_ref"),
    [
        (None, "target"),
        ("caller", None),
        ("", "target"),
        ("caller", 7),
        ("no-such-session", "target"),
    ],
)
def test_a_missing_or_unresolvable_reference_reads_none(
    seats: tuple[SessionManager, str, str],
    composer_ledger: ComposerLedger,
    caller_ref: object,
    target_ref: object,
) -> None:
    sessions, caller, target = seats
    refs = {"caller": caller, "target": target}
    resolved = [
        refs.get(ref, ref) if isinstance(ref, str) else ref for ref in (caller_ref, target_ref)
    ]

    assert session_composer_state(sessions, resolved[0], resolved[1]) == "none"


def test_without_a_session_manager_the_helper_raises() -> None:
    with pytest.raises(RuntimeError, match="session manager"):
        session_composer_state(None, "caller", "target")
