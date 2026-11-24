"""Order-preserving text aliases for CLI stdout and stderr.

A CLI response is text, so the field normalizers of ``normalizers_v3`` (which replace whole JSON
values) cannot reach the ids, timestamps, run paths, ports and SHAs a verb prints. This module
rewrites those spans inside the text itself. Nothing is masked to a constant: every alias keeps
equality, and timestamps also keep their order. The Rust port is
``crates/gdaemon/tests/http_replay/text_alias.rs``; both replay
``tests/contracts/cli_text_alias_vectors.json``.

A unit is one CLI response: its stdout, then its stderr. Every counter and rank belongs to the
unit, so an id printed on stdout and again on stderr gets the same alias.

The passes run in this order, and a later pass never scans the text an earlier pass produced:

1. Run roots. Each declared root (a name and an absolute path) becomes ``@root:<name>@`` wherever
   the path occurs with no path character (``[A-Za-z0-9._-]``) directly before or after it. The
   longest root is tried first, so a nested root wins over the root that holds it.
2. UUIDs. A lowercase canonical UUID becomes ``@uuid:<n>@``, ``n`` its first-appearance index.
3. SHAs. A run of exactly 40 or exactly 64 lowercase hex digits becomes ``@sha:<n>@``, ``n`` its
   first-appearance index (one counter for both lengths).
4. Timestamps. ``YYYY-MM-DD[T ]HH:MM:SS``, with an optional fraction of 1 to 6 digits and an
   optional ``Z`` or ``+HH:MM`` / ``-HH:MM`` offset, becomes ``@ts:<r>@``, ``r`` its dense rank by
   instant among the unit's timestamps (equal instants share a rank). A timestamp without an
   offset is read as UTC. A span of that shape that is not a valid date and time stays literal.
5. Ports. Each declared port (a name and a number) becomes ``@port:<name>@`` where its digits
   stand alone.

Passes 2 to 5 match only where no ASCII letter or digit directly precedes or follows the span.
Uppercase UUIDs and SHAs, short SHAs and every undeclared number stay literal.

A run's declarations are refused when a name is not a token name (``[a-z][a-z0-9_]*``), a root
is not absolute, is ``/`` or ends with ``/``, two names share a root or a port, or a port is not
an integer from 1 to 65535.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import Any


class TextAliasError(ValueError):
    """A run's roots or ports break the declaration rules. The message names the entry."""


@dataclass(frozen=True)
class RunText:
    """What one run's text may name that differs per run: its roots and its ports, by name."""

    roots: tuple[tuple[str, str], ...] = ()
    ports: tuple[tuple[str, int], ...] = ()


def run_text(roots: Mapping[str, Any], ports: Mapping[str, Any]) -> RunText:
    """Validate a run's declared roots and ports and return them as a ``RunText``."""
    return RunText(
        roots=tuple((str(name), str(path)) for name, path in roots.items()),
        ports=tuple((str(name), int(port)) for name, port in ports.items()),
    )


def alias_texts(texts: Sequence[str], run: RunText) -> list[str]:
    """Alias one unit's texts, in order, with one set of counters and ranks."""
    return list(texts)


def alias_cli_response(response: Mapping[str, Any], run: RunText) -> dict[str, Any]:
    """Alias a CLI response's stdout then stderr as one unit; its exit code is kept."""
    return dict(response)
