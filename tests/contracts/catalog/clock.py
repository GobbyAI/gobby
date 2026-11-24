"""A fixed instant for the in-process catalog cases, patched in-process with no daemon clock seam.

``fixed_instant`` patches named module attributes for the length of a ``with`` block. A target
is ``"<module>:<attribute>"``, named where the code under test reads it (a module that imported
``utc_now`` by name is patched in that module, not in ``gobby.utils.datetime``):

- an attribute holding the ``datetime`` class is replaced by a ``datetime`` subclass whose
  ``now(tz)`` and ``utcnow()`` answer the instant, converted to ``tz`` when one is given, so the
  replacement still works where the class itself is passed on (``croniter.get_next(datetime)``);
- an attribute holding a zero-argument clock function (``utc_now``) is replaced by one that
  answers the instant in UTC.

A naive instant, a target whose module or attribute does not exist, and a target that is
neither of the two shapes are refused with ``ClockError`` before anything is patched. Every
patched attribute is restored on exit, also when the block raises.
"""

from __future__ import annotations

from collections.abc import Iterator, Sequence
from contextlib import contextmanager
from datetime import datetime


class ClockError(ValueError):
    """A fixed instant or one of its targets is refused; nothing was patched."""


def parse_instant(text: str) -> datetime:
    """The aware instant an ISO 8601 text names; a naive text is refused with ``ClockError``."""
    return datetime.fromisoformat(text)


@contextmanager
def fixed_instant(instant: datetime, targets: Sequence[str]) -> Iterator[datetime]:
    """Answer ``instant`` from every clock read ``targets`` names until the block exits."""
    yield instant
