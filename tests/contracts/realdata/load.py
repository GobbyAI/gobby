"""Local-only real-data loader: allowlisted CSV exports into a guarded test database.

The tool takes CSV files only, never a dump archive or an SQL file, and executes nothing its
input defines: every table name and column list comes from the disposition table, and the
input supplies data rows to ``COPY``. It connects to the isolated test hub only, by an
identity built from fixed parts, and it has no code path to any other database.

Run it by explicit checkout path, in isolated mode (the README carries the command)::

    <checkout>/.venv/bin/python -I <checkout>/tests/contracts/realdata/load.py \
        --csv-dir <directory outside any checkout> --suffix <12 hex> --gdaemon <gdaemon>
    <checkout>/.venv/bin/python -I <checkout>/tests/contracts/realdata/load.py \
        --drop --suffix <12 hex>
"""

from __future__ import annotations

import sys
from pathlib import Path

# Isolated mode leaves the working directory and PYTHONPATH out of sys.path, so the script
# names its checkout root itself. Imported as a package module this is a no-op in effect:
# the root is already importable.
sys.path.insert(0, str(Path(__file__).resolve().parents[3]))

import argparse
import hashlib
import os
import re
import stat
import subprocess
import tempfile
from collections.abc import Iterator, Mapping, Sequence
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
from functools import cache
from types import MappingProxyType
from typing import IO, Any

import psycopg
from psycopg import sql
from psycopg.conninfo import make_conninfo

from tests.contracts.secret_dispositions import (
    SELECTING_RULES,
    TABLE_PATH,
    load_dispositions,
)
from tests.fixtures.hub_guard import HubGuardError, check_test_hub

ROOT = Path(__file__).resolve().parents[3]
if (ROOT / "tests" / "contracts" / "realdata" / "load.py").resolve() != Path(__file__).resolve():
    raise ImportError(f"load.py is not at tests/contracts/realdata under {ROOT}")

TARGET_HOST = "127.0.0.1"
TARGET_PORT = 60892
TARGET_USER = "gobby_test"
TARGET_PASSWORD = "gobby_test"
BASE_DATABASE = "gobby_test"
DATABASE_PREFIX = "gobby_realdata_"
REFUSED_ENV_PREFIX = "PG"
REFUSED_ENV_NAMES: tuple[str, ...] = ("DATABASE_URL",)
CHILD_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"
MARKER_TABLE = "realdata_loaded"
SCHEMA_APPLY_TIMEOUT_SECONDS = 600
_SUFFIX = re.compile(r"[0-9a-f]{12}")
_NAME = re.compile(re.escape(DATABASE_PREFIX) + r"[0-9a-f]{12}")
_ENTRY = re.compile(r"(?P<schema>[a-z_][a-z0-9_]*)\.(?P<table>[a-z_][a-z0-9_]*)\.csv")
_COPY_CHUNK = 1 << 16


@cache
def selected_columns() -> Mapping[tuple[str, str], tuple[str, ...]]:
    """Each exported table's selected columns, in the disposition table's (and export's) order.

    The disposition table is read on first use, never at import, so the script's environment
    guard runs before the table is opened.
    """
    columns: dict[tuple[str, str], list[str]] = {}
    for entry in load_dispositions().entries:
        if entry.realdata in SELECTING_RULES:
            columns.setdefault((entry.schema, entry.table), []).append(entry.column)
    return MappingProxyType({key: tuple(names) for key, names in columns.items()})


def load_tables() -> tuple[tuple[str, str], ...]:
    """The tables a load accepts, as ``(schema, table)`` pairs."""
    return tuple(selected_columns())


class RealdataError(Exception):
    """The loader stopped; the message names what stopped it."""


class LoadRefused(RealdataError):
    """An input, the environment or the target was refused before any database exists."""


class LoadFailed(RealdataError):
    """A step after the create failed; the database created by this invocation is dropped."""


@dataclass(frozen=True)
class _Export:
    """One checked CSV file: its table, its column list and its open descriptor."""

    schema: str
    table: str
    columns: tuple[str, ...]
    handle: IO[bytes]


def guard_environment(env: Mapping[str, str]) -> None:
    """Refuse when any ``PG``-prefixed variable or ``DATABASE_URL`` is set in ``env``."""
    refused = sorted(
        name for name in env if name.startswith(REFUSED_ENV_PREFIX) or name in REFUSED_ENV_NAMES
    )
    if refused:
        raise LoadRefused(
            f"refused: {', '.join(refused)} is set; libpq would read it, so the loader runs"
            " only with no PG-prefixed variable and no DATABASE_URL in its environment"
        )


def database_name(suffix: str) -> str:
    """The target database name for ``suffix``, after the suffix check."""
    if not isinstance(suffix, str) or _SUFFIX.fullmatch(suffix) is None:
        raise LoadRefused(f"refused: the suffix {suffix!r} is not 12 lowercase hex digits")
    return DATABASE_PREFIX + suffix


def check_database_name(name: str) -> None:
    """Refuse a database name outside the real-data prefix."""
    if _NAME.fullmatch(name) is None:
        raise LoadRefused(f"refused: {name!r} is not a {DATABASE_PREFIX}<12 hex> database name")


def child_environment(target_conninfo: str, home: Path) -> dict[str, str]:
    """The environment of the schema build, built from nothing."""
    return {"PATH": CHILD_PATH, "HOME": str(home), "GOBBY_DATABASE_URL": target_conninfo}


def _conninfo(dbname: str) -> str:
    return make_conninfo(
        host=TARGET_HOST,
        port=str(TARGET_PORT),
        user=TARGET_USER,
        password=TARGET_PASSWORD,
        dbname=dbname,
    )


def _url(dbname: str) -> str:
    """The same fixed parts as a URL: the form the schema build and the hub check read."""
    return f"postgresql://{TARGET_USER}:{TARGET_PASSWORD}@{TARGET_HOST}:{TARGET_PORT}/{dbname}"


def assert_identity(connection: psycopg.Connection[Any], dbname: str) -> None:
    """Refuse a connection whose host, port, user or database differs from the fixed parts.

    The server's own view is checked too: its current database and user. Its port is not, as
    the hub publishes 60892 for a server that may listen on another port inside a container.
    ``dbname`` is a real-data database name, or the base test database for maintenance.
    """
    if dbname != BASE_DATABASE:
        check_database_name(dbname)
    info = connection.info
    client = (info.host, info.port, info.user, info.dbname)
    if client != (TARGET_HOST, TARGET_PORT, TARGET_USER, dbname):
        raise LoadRefused(f"refused: the connection is {client}, not the fixed target {dbname}")
    server = connection.execute("SELECT current_database(), current_user").fetchone()
    if server != (dbname, TARGET_USER):
        raise LoadRefused(f"refused: the server reports {server}, not {dbname} as {TARGET_USER}")


@contextmanager
def _connect(dbname: str) -> Iterator[psycopg.Connection[Any]]:
    """Open one autocommit connection from the fixed parts and assert its identity once."""
    with psycopg.connect(_conninfo(dbname), autocommit=True) as connection:
        assert_identity(connection, dbname)
        yield connection


def _real_directory(csv_dir: Path) -> Path:
    try:
        real = Path(os.path.realpath(csv_dir, strict=True))
    except OSError as exc:
        raise LoadRefused(f"refused: the CSV directory {csv_dir} cannot be resolved") from exc
    if not real.is_dir():
        raise LoadRefused(f"refused: {real} is not a directory")
    return real


def _regular_entries(real: Path) -> list[str]:
    """Every entry, examined with lstat before anything is opened: regular files only."""
    names = sorted(os.listdir(real))
    for name in names:
        mode = os.lstat(real / name).st_mode
        if stat.S_ISLNK(mode):
            raise LoadRefused(f"refused: {name} is a symbolic link; links are not followed")
        if not stat.S_ISREG(mode):
            raise LoadRefused(f"refused: {name} is not a regular file")
    return names


def _refuse_inside_checkout(real: Path) -> None:
    for ancestor in (real, *real.parents):
        if os.path.lexists(ancestor / ".git"):
            raise LoadRefused(
                f"refused: {real} is inside a checkout ({ancestor} holds .git); keep exports"
                " outside every checkout"
            )


def _allowlisted(names: Sequence[str]) -> list[tuple[str, str, str]]:
    found: list[tuple[str, str, str]] = []
    for name in names:
        match = _ENTRY.fullmatch(name)
        key = (match["schema"], match["table"]) if match else None
        if key is None or key not in selected_columns():
            raise LoadRefused(f"refused: {name} is not an allowlisted <schema>.<table>.csv export")
        found.append((name, *key))
    return found


def _open_exports(
    real: Path, files: Sequence[tuple[str, str, str]], stack: ExitStack
) -> list[_Export]:
    """Open each file once with O_NOFOLLOW and check its header against the column list."""
    exports: list[_Export] = []
    for name, schema, table in files:
        try:
            fd = os.open(real / name, os.O_RDONLY | os.O_NOFOLLOW)
        except OSError as exc:
            raise LoadRefused(f"refused: {name} cannot be opened without following a link") from exc
        handle = stack.enter_context(os.fdopen(fd, "rb"))
        if not stat.S_ISREG(os.fstat(handle.fileno()).st_mode):
            raise LoadRefused(f"refused: {name} is not a regular file")
        columns = selected_columns()[(schema, table)]
        header = handle.readline().decode("utf-8", errors="replace").rstrip("\r\n")
        if header != ",".join(columns):
            raise LoadRefused(
                f"refused: {schema}.{table}: the header is not exactly the allowlisted column"
                f" list {', '.join(columns)}"
            )
        exports.append(_Export(schema, table, columns, handle))
    return exports


def _check_gdaemon(gdaemon: Path) -> None:
    if not (gdaemon.is_file() and os.access(gdaemon, os.X_OK)):
        raise LoadRefused(f"refused: --gdaemon {gdaemon} is not a regular executable file")


def _create(name: str) -> None:
    with _connect(BASE_DATABASE) as connection:
        exists = connection.execute(
            "SELECT 1 FROM pg_database WHERE datname = %s", (name,)
        ).fetchone()
        if exists is not None:
            raise LoadRefused(f"refused: the database {name} already exists")
        try:
            connection.execute(sql.SQL("CREATE DATABASE {}").format(sql.Identifier(name)))
        except psycopg.errors.DuplicateDatabase as exc:
            raise LoadRefused(f"refused: the database {name} already exists") from exc


def _drop_database(name: str) -> None:
    check_database_name(name)
    with _connect(BASE_DATABASE) as connection:
        assert_identity(connection, BASE_DATABASE)
        connection.execute(sql.SQL("DROP DATABASE {} WITH (FORCE)").format(sql.Identifier(name)))


def _build_schema(name: str, gdaemon: Path) -> None:
    with _connect(name) as connection:
        connection.execute("CREATE EXTENSION IF NOT EXISTS pg_search")
    with tempfile.TemporaryDirectory(prefix="gobby-realdata-home-") as home:
        result = subprocess.run(
            [str(gdaemon), "schema", "apply"],
            env=child_environment(_url(name), Path(home)),
            capture_output=True,
            text=True,
            timeout=SCHEMA_APPLY_TIMEOUT_SECONDS,
            check=False,
        )
    if result.returncode != 0:
        raise RealdataError(f"gdaemon schema apply exited {result.returncode}")


def _copy_rows(cursor: psycopg.Cursor[Any], target: sql.Composable, export: _Export) -> None:
    columns = sql.SQL(", ").join(sql.Identifier(column) for column in export.columns)
    statement = sql.SQL("COPY {} ({}) FROM STDIN (FORMAT csv, HEADER true)").format(target, columns)
    export.handle.seek(0)
    with cursor.copy(statement) as copy:
        while chunk := export.handle.read(_COPY_CHUNK):
            copy.write(chunk)


def _load_table(connection: psycopg.Connection[Any], export: _Export) -> None:
    """COPY one file into its fixed table and columns.

    A table the schema build seeded (``projects`` holds the migration's rows) is loaded through
    a staging copy: an exported row whose id the migrated target already holds is the seed
    row's copy, and the migration's row is kept. Every other row, duplicates included, meets
    the table's own keys.
    """
    table = sql.Identifier(export.schema, export.table)
    with connection.cursor() as cursor:
        seeded = cursor.execute(sql.SQL("SELECT EXISTS (SELECT 1 FROM {})").format(table))
        row = seeded.fetchone()
        if row is None or not row[0]:
            _copy_rows(cursor, table, export)
            return
        stage = sql.Identifier("realdata_stage")
        cursor.execute(
            sql.SQL("CREATE TEMP TABLE {} (LIKE {}) ON COMMIT DROP").format(stage, table)
        )
        _copy_rows(cursor, stage, export)
        columns = sql.SQL(", ").join(sql.Identifier(column) for column in export.columns)
        cursor.execute(
            sql.SQL(
                "INSERT INTO {table} ({columns}) OVERRIDING SYSTEM VALUE SELECT {columns}"
                " FROM {stage} AS s WHERE NOT EXISTS"
                " (SELECT 1 FROM {table} AS t WHERE t.id = s.id)"
            ).format(table=table, columns=columns, stage=stage)
        )
        cursor.execute(sql.SQL("DROP TABLE {}").format(stage))


def _advance_sequences(connection: psycopg.Connection[Any], export: _Export) -> None:
    """Set each identity or serial sequence of the table to its loaded maximum."""
    qualified = f"{export.schema}.{export.table}"
    for column in export.columns:
        row = connection.execute(
            "SELECT pg_get_serial_sequence(%s, %s)", (qualified, column)
        ).fetchone()
        if row is None or row[0] is None:
            continue
        connection.execute(
            sql.SQL(
                "SELECT setval(%s, m) FROM (SELECT max({}) AS m FROM {}) AS loaded"
                " WHERE m IS NOT NULL"
            ).format(sql.Identifier(column), sql.Identifier(export.schema, export.table)),
            (row[0],),
        )


def _copy(name: str, exports: Sequence[_Export], digest: str) -> None:
    with _connect(name) as connection:
        with connection.transaction():
            connection.execute("SET CONSTRAINTS ALL DEFERRED")
            for export in exports:
                _load_table(connection, export)
            for export in exports:
                _advance_sequences(connection, export)
            marker = sql.Identifier("public", MARKER_TABLE)
            connection.execute(
                sql.SQL("CREATE TABLE {} (loaded_at timestamptz, dispositions_sha256 text)").format(
                    marker
                )
            )
            connection.execute(
                sql.SQL(
                    "INSERT INTO {} (loaded_at, dispositions_sha256) VALUES (now(), %s)"
                ).format(marker),
                (digest,),
            )


def load(csv_dir: Path, suffix: str, gdaemon: Path) -> str:
    """Check the inputs, create the target, build its schema, copy the CSV files; return its name."""
    with ExitStack() as stack:
        real = _real_directory(Path(csv_dir))
        names = _regular_entries(real)
        _refuse_inside_checkout(real)
        files = _allowlisted(names)
        exports = _open_exports(real, files, stack)
        name = database_name(suffix)
        _check_gdaemon(Path(gdaemon))
        try:
            check_test_hub(_url(BASE_DATABASE), {})
        except HubGuardError as exc:
            raise LoadRefused(f"refused: the fixed target is not the test hub ({exc})") from exc
        digest = hashlib.sha256(TABLE_PATH.read_bytes()).hexdigest()
        _create(name)
        try:
            _build_schema(name, Path(gdaemon))
            _copy(name, exports, digest)
        except Exception as exc:
            try:
                _drop_database(name)
            except Exception as drop_exc:
                raise LoadFailed(
                    f"the load of {name} failed ({exc}) and its drop failed ({drop_exc})"
                ) from exc
            raise LoadFailed(f"the load of {name} failed and {name} was dropped: {exc}") from exc
    return name


def drop(suffix: str) -> None:
    """Drop one real-data database after the identity assertion."""
    _drop_database(database_name(suffix))


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="load.py", description="Load allowlisted CSV exports into a guarded test database."
    )
    parser.add_argument("--csv-dir", type=Path)
    parser.add_argument("--suffix", required=True)
    parser.add_argument("--gdaemon", type=Path)
    parser.add_argument("--drop", action="store_true")
    return parser


def main(argv: Sequence[str], env: Mapping[str, str]) -> int:
    """The script entry point: the environment guard first, then load or drop."""
    try:
        guard_environment(env)
    except RealdataError as exc:
        print(exc, file=sys.stderr)
        return 2
    args = _parser().parse_args(list(argv))
    try:
        if args.drop:
            if args.csv_dir is not None or args.gdaemon is not None:
                raise LoadRefused("refused: --drop takes only --suffix")
            drop(args.suffix)
            print(f"dropped {database_name(args.suffix)}")
            return 0
        if args.csv_dir is None or args.gdaemon is None:
            raise LoadRefused("refused: a load needs --csv-dir, --suffix and --gdaemon")
        print(f"loaded {load(args.csv_dir, args.suffix, args.gdaemon)}")
        return 0
    except (RealdataError, psycopg.Error) as exc:
        print(exc, file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:], os.environ))
