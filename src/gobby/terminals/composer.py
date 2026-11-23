"""Composer clearing sequences for Gobby injections.

Gobby types into a CLI's composer for handoff commands (``/clear``, ``/compact``),
wake messages, and the handoff pull prompt. The composer ledger gates every
injection and admits a drain only over daemon text it holds; this standard pass
is the turn-safe tail of that drain, and ``composer_drain_keys`` in
``gobby.terminals.composer_ledger`` leads it with one backspace per held character.
"""

from __future__ import annotations

from gobby.terminals.runtime import NamedKey

__all__ = ["COMPOSER_CLEAR_KEYS", "COMPOSER_DRAIN_LINES", "composer_clear_sequence"]

# Lines one drain pass removes; each pass empties the cursor line and joins its
# neighbours, so this bounds the multi-line draft a drain can clear.
COMPOSER_DRAIN_LINES = 8

# ctrl+u and ctrl+k kill to the line start and end in Claude Code (which ignores
# ctrl+l when driven through terminal input); backspace and delete then join the emptied
# line with its neighbours. Each key is a no-op on an empty buffer. Never escape or
# ctrl+c: those cancel turns, and a doubled ctrl+c exits.
_DRAIN_PASS: tuple[NamedKey, ...] = ("ctrl_u", "ctrl_k", "backspace", "delete")
# Every key a drain pass can send. The ledger and send_keys classify operator and
# daemon keys with it, so it keeps all four although Codex's pass sends two of them.
COMPOSER_CLEAR_KEYS: frozenset[str] = frozenset(_DRAIN_PASS)
# Codex binds ctrl+u and ctrl+k as line kills (keymap.rs, 0.171.0), but its standard
# drain pass sends delete and backspace only. Each delete removes the character at the
# cursor and each backspace the one before it, so the pass clears COMPOSER_DRAIN_LINES
# characters on each side of the cursor.
_CODEX_DRAIN_PAIR: tuple[NamedKey, NamedKey] = ("delete", "backspace")
_CODEX_DRAIN_PASS: tuple[NamedKey, ...] = _CODEX_DRAIN_PAIR * COMPOSER_DRAIN_LINES


def composer_clear_sequence(cli_source: str | None) -> tuple[NamedKey, ...]:
    """The standard turn-safe drain pass for ``cli_source``; Codex gets delete and backspace."""
    if cli_source == "codex":
        return _CODEX_DRAIN_PASS
    return _DRAIN_PASS * COMPOSER_DRAIN_LINES
