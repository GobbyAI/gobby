"""Composer clear sequences."""

from __future__ import annotations

import pytest

from gobby.terminals.composer import (
    COMPOSER_CLEAR_KEYS,
    COMPOSER_DRAIN_LINES,
    composer_clear_sequence,
)


@pytest.mark.parametrize("cli_source", ["claude", "droid", "grok", None])
def test_clear_sequence_drains_lines_without_cancel_keys(cli_source: str | None) -> None:
    sequence = composer_clear_sequence(cli_source)

    assert len(sequence) == 4 * COMPOSER_DRAIN_LINES
    assert set(sequence) == {"ctrl_u", "ctrl_k", "backspace", "delete"}
    assert sequence[:4] == ("ctrl_u", "ctrl_k", "backspace", "delete")


def test_codex_clear_sequence_is_delete_and_backspace_pairs() -> None:
    """Codex's standard drain pass sends delete and backspace only, not its line kills.

    Delete erases right of the cursor and backspace left of it, so the pass clears
    wherever the cursor sits.
    """
    assert composer_clear_sequence("codex") == ("delete", "backspace") * COMPOSER_DRAIN_LINES


def test_clear_keys_still_classify_every_drain_key() -> None:
    """The ledger and send_keys classify operator keys with the full set."""
    assert {"ctrl_u", "ctrl_k", "backspace", "delete"} == COMPOSER_CLEAR_KEYS
