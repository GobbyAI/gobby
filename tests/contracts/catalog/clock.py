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

import importlib
import inspect
from collections.abc import Callable, Iterator, Sequence
from contextlib import contextmanager
from datetime import UTC, datetime, tzinfo
from types import ModuleType
from typing import Any, Self


class ClockError(ValueError):
    """A fixed instant or one of its targets is refused; nothing was patched."""


def _is_aware(instant: datetime) -> bool:
    return instant.tzinfo is not None and instant.utcoffset() is not None


def parse_instant(text: str) -> datetime:
    """The aware instant an ISO 8601 text names; a naive text is refused with ``ClockError``."""
    try:
        instant = datetime.fromisoformat(text)
    except ValueError as error:
        raise ClockError(f"{text!r} is no ISO 8601 instant: {error}") from error
    if not _is_aware(instant):
        raise ClockError(f"{text!r} is a naive instant; a fixed instant needs an offset")
    return instant


class _InstanceOfDatetime(type):
    """Keeps ``isinstance(value, <patched name>)`` true for every real datetime."""

    def __instancecheck__(cls, instance: object) -> bool:
        return isinstance(instance, datetime)


def _fixed_datetime_class(instant: datetime) -> type[datetime]:
    class FixedDatetime(datetime, metaclass=_InstanceOfDatetime):
        @classmethod
        def now(cls, tz: tzinfo | None = None) -> Self:
            moment = instant.astimezone(tz) if tz is not None else instant.astimezone()
            if tz is None:
                moment = moment.replace(tzinfo=None)
            return cls._of(moment)

        @classmethod
        def utcnow(cls) -> Self:
            return cls._of(instant.astimezone(UTC).replace(tzinfo=None))

        @classmethod
        def _of(cls, moment: datetime) -> Self:
            return cls(
                moment.year,
                moment.month,
                moment.day,
                moment.hour,
                moment.minute,
                moment.second,
                moment.microsecond,
                tzinfo=moment.tzinfo,
                fold=moment.fold,
            )

    return FixedDatetime


def _fixed_clock(instant: datetime) -> Callable[[], datetime]:
    def fixed_now() -> datetime:
        return instant.astimezone(UTC)

    return fixed_now


def _is_zero_argument_function(value: object) -> bool:
    if not inspect.isfunction(value):
        return False
    required = (
        parameter
        for parameter in inspect.signature(value).parameters.values()
        if parameter.default is inspect.Parameter.empty
        and parameter.kind not in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD)
    )
    return next(required, None) is None


def _resolve(target: str, instant: datetime) -> tuple[ModuleType, str, Any]:
    """The module, attribute and replacement for one target, or ``ClockError``."""
    module_name, separator, attribute = target.partition(":")
    if not separator or not module_name or not attribute:
        raise ClockError(f"{target!r} is not '<module>:<attribute>'")
    try:
        module = importlib.import_module(module_name)
    except ImportError as error:
        raise ClockError(f"{target!r}: module {module_name} cannot be imported") from error
    if attribute not in vars(module):
        raise ClockError(f"{target!r}: module {module_name} has no attribute {attribute}")
    current = vars(module)[attribute]
    if isinstance(current, type) and issubclass(current, datetime):
        return module, attribute, _fixed_datetime_class(instant)
    if _is_zero_argument_function(current):
        return module, attribute, _fixed_clock(instant)
    raise ClockError(
        f"{target!r}: {attribute} is neither the datetime class nor a zero-argument clock"
    )


@contextmanager
def fixed_instant(instant: datetime, targets: Sequence[str]) -> Iterator[datetime]:
    """Answer ``instant`` from every clock read ``targets`` names until the block exits."""
    if not _is_aware(instant):
        raise ClockError(
            f"{instant.isoformat()} is a naive instant; a fixed instant needs an offset"
        )
    patches = [_resolve(target, instant) for target in targets]
    originals: list[tuple[ModuleType, str, Any]] = []
    try:
        for module, attribute, replacement in patches:
            originals.append((module, attribute, vars(module)[attribute]))
            setattr(module, attribute, replacement)
        yield instant
    finally:
        for module, attribute, original in reversed(originals):
            setattr(module, attribute, original)
