"""Wake focus for a Python worker serving terminals with Rust-owned viewers."""

from collections.abc import Callable

NATIVE_FOCUS_BINDING_ENV = "GOBBY_NATIVE_FOCUS_BINDING"


class WorkerTerminalFocus:
    """Combine the worker's leases and the native registry's ordered focus reports."""

    def __init__(
        self,
        epoch: str,
        generation: int,
        local_focus_held: Callable[[str], bool],
        release: Callable[[str], None],
    ) -> None:
        self._epoch = epoch
        self._generation = generation
        self._local_focus_held = local_focus_held
        self._release = release
        self._sequence = 0
        self._pending = True
        self._focused: set[str] = set()
        self._pending_holds: set[str] = set()

    def focus_held(self, terminal_id: str) -> bool:
        if self._pending:
            self._pending_holds.add(terminal_id)
            return True
        return terminal_id in self._focused or self._local_focus_held(terminal_id)

    def local_focus_lost(self, terminal_id: str) -> None:
        if not self.focus_held(terminal_id):
            self._release(terminal_id)

    def _newer(self, epoch: str, generation: int, sequence: int) -> bool:
        return epoch == self._epoch and generation == self._generation and sequence > self._sequence

    def begin_refill(self, epoch: str, generation: int, sequence: int) -> bool:
        if self._sequence == 0 or not self._newer(epoch, generation, sequence):
            return False
        self._sequence = sequence
        self._pending = True
        return True

    def replace(
        self, epoch: str, generation: int, sequence: int, terminals: tuple[str, ...]
    ) -> bool:
        if not self._newer(epoch, generation, sequence):
            return False
        previous = self._focused | self._pending_holds
        self._sequence = sequence
        self._focused = set(terminals)
        self._pending = False
        self._pending_holds.clear()
        for terminal_id in previous - self._focused:
            self.local_focus_lost(terminal_id)
        return True

    def change(
        self, epoch: str, generation: int, sequence: int, terminal_id: str, focused: bool
    ) -> bool:
        if self._pending or not self._newer(epoch, generation, sequence):
            return False
        self._sequence = sequence
        if focused:
            self._focused.add(terminal_id)
        elif terminal_id in self._focused:
            self._focused.remove(terminal_id)
            self.local_focus_lost(terminal_id)
        return True
