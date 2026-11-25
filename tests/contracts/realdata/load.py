"""Local-only real-data loader: allowlisted CSV exports into a guarded test database.

Commit-10 stub (plan section 10, ruling C1): the signatures are final and every function
returns the empty value of its type, so the contracts in ``test_realdata_load.py`` fail on
their assertions. The loader itself lands in commit 11.
"""

from __future__ import annotations

import os
import sys
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

import psycopg

TARGET_HOST = ""
TARGET_PORT = 0
DATABASE_PREFIX = ""
REFUSED_ENV_PREFIX = ""
REFUSED_ENV_NAMES: tuple[str, ...] = ()
CHILD_PATH = ""
LOAD_TABLES: tuple[tuple[str, str], ...] = ()
MARKER_TABLE = ""


class RealdataError(Exception):
    """The loader stopped; the message names what stopped it."""


class LoadRefused(RealdataError):
    """An input, the environment or the target was refused before any database exists."""


class LoadFailed(RealdataError):
    """A step after the create failed; the database created by this invocation is dropped."""


def guard_environment(env: Mapping[str, str]) -> None:
    """Refuse when any ``PG``-prefixed variable or ``DATABASE_URL`` is set in ``env``."""
    return None


def database_name(suffix: str) -> str:
    """The target database name for ``suffix``, after the suffix check."""
    return ""


def check_database_name(name: str) -> None:
    """Refuse a database name outside the real-data prefix."""
    return None


def child_environment(target_conninfo: str, home: Path) -> dict[str, str]:
    """The environment of the schema build, built from nothing."""
    return {}


def assert_identity(connection: psycopg.Connection[Any], dbname: str) -> None:
    """Refuse a connection whose host, port, user or database differs from the fixed parts."""
    return None


def load(csv_dir: Path, suffix: str, gdaemon: Path) -> str:
    """Check the inputs, create the target, build its schema, copy the CSV files; return its name."""
    return ""


def drop(suffix: str) -> None:
    """Drop one real-data database after the identity assertion."""
    return None


def main(argv: Sequence[str], env: Mapping[str, str]) -> int:
    """The script entry point: the environment guard first, then load or drop."""
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:], os.environ))
