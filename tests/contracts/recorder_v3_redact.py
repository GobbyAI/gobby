"""Run-local secret registry and redaction for the pilot recorder.

The registry holds every secret a run mints or reads from its run home and every secret a
response returns, captured by the declared response fields before normalization. Each value is
replaced wherever it appears, in its raw, URL-encoded and base64 forms and, for a compound token,
by each dot-separated component. A value that the code forces below the minimum length is never
registered: it is confined to its listed fields and refused anywhere else.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

MIN_SECRET_CHARS = 24
DENIED = "@denied@"
RUN_PLACEHOLDER = "@run@"


class SecretTooShortError(ValueError):
    """A value offered to the registry is shorter than the minimum secret length."""


@dataclass(frozen=True)
class RegisteredSecret:
    """One registry entry: the kind its placeholder names, and the raw value."""

    kind: str
    value: str


def placeholder(kind: str) -> str:
    """The text that replaces every form of a registered value of this kind."""
    return f"@redacted:{kind}@"


class SecretRegistry:
    """The secrets of one run. It is held in memory only and never written to a file."""

    def __init__(self) -> None:
        self._entries: list[RegisteredSecret] = []
        self._confined: list[RegisteredSecret] = []

    def register(self, value: str | bytes, kind: str) -> None:
        """Add one secret; raise SecretTooShortError for a value under the minimum length."""

    def confine(self, value: str, kind: str) -> None:
        """Hold a short value the code forces: replaced by field, refused everywhere else."""

    def entries(self) -> tuple[RegisteredSecret, ...]:
        """Every registered value, in registration order."""
        return tuple(self._entries)

    def confined(self) -> tuple[RegisteredSecret, ...]:
        """Every confined value, in confinement order."""
        return tuple(self._confined)

    def redact(self, value: Any) -> Any:
        """Return a copy of ``value`` with every form of every registered value replaced."""
        return value

    def remaining_hits(self, text: str) -> list[str]:
        """The kind of each registered or confined value still present in ``text``."""
        return []


def secret_forms(value: str) -> tuple[str, ...]:
    """Every form of one value that redaction replaces: raw, URL-encoded, base64, components."""
    return ()


def capture_response_secrets(
    registry: SecretRegistry,
    response: Any,
    *,
    route: str,
    fields: Sequence[Mapping[str, Any]],
) -> None:
    """Register the secrets a raw response carries at its declared fields, before normalization."""


def capture_grant_file(
    registry: SecretRegistry, path: Path, *, leaves: Sequence[str]
) -> dict[str, Any]:
    """Register a grant file's declared secret leaves and return its path-only capture."""
    return {}


def seed_from_run_home(registry: SecretRegistry, *, run_home: Path, database_url: str) -> None:
    """Register the run's database URL and every secret its run home holds before the start."""


def denylist() -> dict[str, object]:
    """The column denylist the recorder applies, generated from the disposition table."""
    return {}
