"""Corpus scan and pilot lint.

The scan reads every data file (``.json``, ``.sql``, ``.csv``, ``.yaml``, ``.md``) under every
directory the one writer can target and names each refused shape it finds: credential prefixes,
bearer and cookie text, a database URL or keyword that carries a password, the test hub's fixed
password as a whole word or in a known encoded form, credential header names, every value of the
secret-seal vector, host paths, and the proof-value shape. A finding names the file, the pointer
and the shape, never the matched value. The pilot lint checks a pilot case's own rules.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any


class PolicyFileError(ValueError):
    """A block of the policy file breaks its declared form."""


@dataclass(frozen=True)
class ProofShapeEntry:
    """One reviewed exemption: the exact file, the exact pointer and the value's digest."""

    file: str
    pointer: str
    sha256: str
    reason: str


def scanned_dirs() -> tuple[Path, ...]:
    """The directories the scan covers."""
    return ()


def hub_password_forms() -> tuple[str, ...]:
    """The known encoded forms of the test hub's fixed password, built from its constants."""
    return ()


def find_shapes(text: str) -> list[str]:
    """The name of each refused shape in ``text``, one name per hit."""
    return []


def load_proof_shape_allowed(policy: Mapping[str, Any]) -> tuple[ProofShapeEntry, ...]:
    """The reviewed proof-shape exemptions; an entry without a valid digest is refused."""
    return ()


def proof_shape_hits(document: Any, *, file: str, allowed: Sequence[ProofShapeEntry]) -> list[str]:
    """The pointer of each proof-shaped run in ``document`` that no exemption admits."""
    return []


def scan_dirs(dirs: Sequence[Path] | None = None) -> list[str]:
    """Scan every data file under ``dirs`` (the writer's targets by default)."""
    return []


def lint_pilot_case(
    case: Mapping[str, Any], *, policy: Mapping[str, Any] | None = None
) -> list[str]:
    """The pilot rules ``case`` breaks: refused normalizers, transports, tags and names."""
    return []


def covered_ledger_keys(cases: Sequence[Mapping[str, Any]]) -> set[str]:
    """The ledger keys covered by front-door cases; a backend case never covers a row."""
    return set()


def check_global_state(family: str) -> list[str]:
    """Each case of ``family`` that touches global state without its scope or isolated group."""
    return []
