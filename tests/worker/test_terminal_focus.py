"""The worker's projection of Rust-owned viewer focus."""

from uuid import uuid4

from gobby.worker.terminal_focus import WorkerTerminalFocus


def test_refill_replaces_focus_and_releases_pending_wakes_once() -> None:
    epoch, terminal, other = (str(uuid4()) for _ in range(3))
    released: list[str] = []
    local: set[str] = set()
    focus = WorkerTerminalFocus(epoch, 7, local.__contains__, released.append)

    assert focus.focus_held(terminal)
    assert focus.focus_held(other)
    assert not focus.replace(epoch, 6, 1, ())
    assert not focus.change(epoch, 7, 1, terminal, False)
    assert focus.replace(epoch, 7, 1, (terminal,))
    assert not focus.change(epoch, 6, 2, terminal, False)
    assert released == [other]
    assert focus.focus_held(terminal)

    assert focus.begin_refill(epoch, 7, 2)
    assert focus.focus_held(other)
    assert not focus.replace(str(uuid4()), 7, 3, ())
    assert not focus.replace(epoch, 6, 3, ())
    assert not focus.replace(epoch, 7, 2, ())
    assert focus.focus_held(other)
    local.add(terminal)
    assert focus.replace(epoch, 7, 3, ())
    assert released == [other, other]
    assert focus.focus_held(terminal)
    local.remove(terminal)
    focus.local_focus_lost(terminal)
    assert released == [other, other, terminal]


def test_late_focus_report_cannot_restore_or_clear_a_hold() -> None:
    epoch, terminal = str(uuid4()), str(uuid4())
    released: list[str] = []
    focus = WorkerTerminalFocus(epoch, 4, set[str]().__contains__, released.append)
    assert focus.replace(epoch, 4, 1, ())
    assert focus.change(epoch, 4, 3, terminal, True)
    assert not focus.change(epoch, 4, 2, terminal, False)
    assert focus.focus_held(terminal)
    assert focus.change(epoch, 4, 5, terminal, False)
    assert not focus.change(epoch, 4, 4, terminal, True)
    assert not focus.focus_held(terminal)
    assert released == [terminal]
