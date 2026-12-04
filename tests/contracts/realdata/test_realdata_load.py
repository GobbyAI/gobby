"""Contracts of the local-only real-data loader and of its generated export script.

Every database here is a disposable synthetic target on the isolated test hub, built from the
checkout's migrations. No test reads real data, the live hub or its bootstrap file. Each test
that creates a database drops it through the tool's guarded drop form. A raw drop is used only
where the tool itself is what failed: the module fixture removes any ``gobby_realdata_<suffix>``
of this module's suffixes that a failure left behind.
"""

from __future__ import annotations

import ast
import csv
import hashlib
import importlib
import io
import json
import os
import re
import secrets
import shlex
import shutil
import subprocess
import sys
from collections.abc import Iterator, Mapping, Sequence
from contextlib import ExitStack
from dataclasses import dataclass
from pathlib import Path
from typing import Any, get_args

import psycopg
import pytest
from psycopg import sql
from psycopg.conninfo import conninfo_to_dict, make_conninfo

from gobby.storage.task_dependencies import DependencyType
from gobby.storage.tasks._models import VALID_CATEGORIES
from gobby.tasks.state_semantics import TaskState
from gobby.tasks.task_types import TASK_TYPE_CHOICES
from tests.contracts import recorder_v3
from tests.contracts.realdata import load
from tests.contracts.recorder_daemon_v3 import _apply_schema
from tests.contracts.secret_dispositions import (
    SELECTING_RULES,
    TABLE_PATH,
    Disposition,
    export_script,
    export_selects,
    load_dispositions,
)
from tests.fixtures.gdaemon_binary import build_checkout_gdaemon
from tests.fixtures.hub_guard import (
    TEST_HUB_PORT,
    TEST_HUB_USER,
    hub_database_url,
    maintenance_url,
)

pytestmark = pytest.mark.integration

REALDATA_DIR = Path(__file__).resolve().parent
REPO_ROOT = REALDATA_DIR.parents[2]
LOAD_PATH = REALDATA_DIR / "load.py"
README = REALDATA_DIR / "README.md"
FIXTURES = REALDATA_DIR / "fixtures" / "csv"
CHILD_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"
FIVE_TABLES = (
    ("public", "projects"),
    ("public", "tasks"),
    ("public", "task_dependencies"),
    ("public", "task_comments"),
    ("public", "task_lifecycle_events"),
)
DOCUMENTED_INVOCATION = (
    "<checkout>/.venv/bin/python -I <checkout>/tests/contracts/realdata/load.py"
    " --csv-dir <directory outside any checkout> --suffix <12 hex>"
    " --gdaemon <path of the gdaemon built from this checkout>"
)
REFUSED_ENV = (
    "PGHOST",
    "PGHOSTADDR",
    "PGPORT",
    "PGSERVICE",
    "PGSERVICEFILE",
    "PGDATABASE",
    "PGUSER",
    "PGPASSFILE",
    "PGOPTIONS",
    "PGSSLMODE",
    "PGAPPNAME",
    "PGPILOTUNKNOWN",
    "DATABASE_URL",
)
TEXT_TYPES = frozenset({"text", "character varying", "json", "jsonb"})
JSON_TYPES = frozenset({"json", "jsonb"})
PLACEHOLDER_TEXT = "@text@"
PLACEHOLDER_JSON = '["@text@"]'
DISTINCT_PREFIX = "@text@:"
OTHER = "@other@"
FORMER_PATTERN_COLUMNS = (
    ("tasks", "closed_commit_sha"),
    ("task_comments", "author"),
    ("task_lifecycle_events", "by_actor"),
)
CHECK_VOCABULARIES = {
    ("tasks", "review_status"): "tasks_review_status_check",
    ("tasks", "hold_state"): "tasks_hold_state_check",
    ("tasks", "implementation_domain"): "tasks_implementation_domain_check",
    ("task_lifecycle_events", "failure_category"): "task_lifecycle_events_failure_category_check",
}
CODE_VOCABULARIES: dict[tuple[str, str], frozenset[str]] = {
    ("tasks", "task_type"): frozenset(TASK_TYPE_CHOICES),
    ("tasks", "category"): frozenset(VALID_CATEGORIES),
    ("task_dependencies", "dep_type"): frozenset(get_args(DependencyType)),
    ("task_lifecycle_events", "from_state"): frozenset(get_args(TaskState)),
    ("task_lifecycle_events", "to_state"): frozenset(get_args(TaskState)),
}
COMMENT_ROUTES = REPO_ROOT / "src" / "gobby" / "servers" / "routes" / "tasks_comment_routes.py"
# The CHECK-constrained text columns hold a legal value in the negative control.
LEGAL_TEXT = {
    ("tasks", "review_status"): "pending",
    ("tasks", "hold_state"): "needs_human",
    ("tasks", "implementation_domain"): "backend",
    ("tasks", "state_bucket"): "open",
    ("task_lifecycle_events", "failure_category"): "code",
}
# Values in the shape of an identifier (a UUID, hex of 7, 16, 40 and 64 characters, a task
# ref). A shape says nothing about what a value is, so none of them may leave.
PATTERN_SENTINELS = (
    "5d0c7a9e-3b21-4f6a-9c8d-e1f2a3b4c5d6",
    "badc0de",
    "feedface" * 2,
    ("c0ffee" * 7)[:40],
    "deadbeef" * 8,
    "#12.3",
)
_SUFFIXES: list[str] = []


@dataclass(frozen=True)
class Column:
    """One column of the migrated schema."""

    name: str
    data_type: str
    nullable: bool
    default: str | None
    identity: bool


@dataclass(frozen=True)
class ExportLine:
    """One ``\\copy`` line of the README's export script."""

    schema: str
    table: str
    select: str
    expressions: tuple[str, ...]
    listed_columns: tuple[str, ...]
    file_name: str


class MigratedSource:
    """A run database with the migrated schema, created on first use and dropped at teardown."""

    def __init__(self, home: Path) -> None:
        self._home = home
        self._stack = ExitStack()
        self._url: str | None = None

    def url(self) -> str:
        if self._url is None:
            run = self._stack.enter_context(recorder_v3.open_run_database())
            _apply_schema(run.url, self._home)
            self._url = run.url
        return self._url

    def columns(self, table: str) -> list[Column]:
        return _columns(self.url(), table)

    def close(self) -> None:
        self._stack.close()


def _columns(url: str, table: str) -> list[Column]:
    with psycopg.connect(url) as connection:
        rows = connection.execute(
            "SELECT column_name, data_type, is_nullable, column_default, is_identity"
            " FROM information_schema.columns WHERE table_schema = 'public' AND table_name = %s"
            " ORDER BY ordinal_position",
            (table,),
        ).fetchall()
    return [
        Column(
            name=r[0], data_type=r[1], nullable=r[2] == "YES", default=r[3], identity=r[4] == "YES"
        )
        for r in rows
    ]


def _admin_url() -> str:
    return maintenance_url(hub_database_url())


def _target_conninfo(name: str) -> str:
    return make_conninfo(hub_database_url(), dbname=name)


def _realdata_databases() -> set[str]:
    with psycopg.connect(_admin_url(), autocommit=True) as connection:
        rows = connection.execute(
            "SELECT datname FROM pg_database WHERE datname LIKE %s", ("gobby\\_realdata\\_%",)
        ).fetchall()
    return {row[0] for row in rows}


def _database_exists(name: str) -> bool:
    return name in _realdata_databases()


def _force_drop(name: str) -> None:
    with psycopg.connect(_admin_url(), autocommit=True) as connection:
        connection.execute(
            sql.SQL("DROP DATABASE IF EXISTS {} WITH (FORCE)").format(sql.Identifier(name))
        )


def _expected_name(suffix: str) -> str:
    return f"gobby_realdata_{suffix}"


@pytest.fixture(scope="module", autouse=True)
def drop_leftover_targets() -> Iterator[None]:
    """Hub hygiene: no database of this module's suffixes outlives the module."""
    yield
    # A leftover exists only when the tool's own create, failure cleanup or drop did not work,
    # so the tool is what failed and a raw drop removes what it left.
    leftovers = {_expected_name(suffix) for suffix in _SUFFIXES} & _realdata_databases()
    for name in sorted(leftovers):
        _force_drop(name)


@pytest.fixture
def suffix() -> str:
    value = secrets.token_hex(6)
    _SUFFIXES.append(value)
    return value


@pytest.fixture(scope="module")
def gdaemon() -> Path:
    return build_checkout_gdaemon(REPO_ROOT, os.environ, "gdaemon")


@pytest.fixture(scope="module")
def migrated(tmp_path_factory: pytest.TempPathFactory) -> Iterator[MigratedSource]:
    source = MigratedSource(tmp_path_factory.mktemp("realdata-schema-home"))
    try:
        yield source
    finally:
        source.close()


@pytest.fixture
def csv_dir(tmp_path: Path) -> Path:
    """The synthetic fixture copied outside any checkout."""
    target = tmp_path / "export"
    shutil.copytree(FIXTURES, target)
    return target


def _refusal(csv_dir: Path, suffix: str, gdaemon: Path | None = None) -> str | None:
    """The refusal message, or None when the loader accepted."""
    try:
        load.load(csv_dir, suffix, gdaemon or Path(sys.executable))
    except load.LoadRefused as exc:
        return str(exc)
    return None


def _selected(table: str) -> list[Disposition]:
    return [
        entry
        for entry in load_dispositions().entries
        if entry.schema == "public" and entry.table == table and entry.realdata in SELECTING_RULES
    ]


def _readme_blocks() -> list[str]:
    assert README.is_file(), "tests/contracts/realdata/README.md does not exist"
    text = README.read_text(encoding="utf-8")
    return re.findall(r"^```[^\n]*\n(.*?)^```", text, flags=re.MULTILINE | re.DOTALL)


def _export_block() -> str:
    blocks = [block for block in _readme_blocks() if block.startswith("\\copy ")]
    assert len(blocks) == 1, f"the README holds {len(blocks)} export blocks, not one"
    return blocks[0]


def _split_select(select_list: str) -> tuple[str, ...]:
    """Split a SELECT list at its top-level commas, outside quotes and parentheses."""
    parts: list[str] = []
    depth = 0
    quoted = False
    current: list[str] = []
    for char in select_list:
        if char == "'":
            quoted = not quoted
        elif not quoted and char == "(":
            depth += 1
        elif not quoted and char == ")":
            depth -= 1
        if char == "," and depth == 0 and not quoted:
            parts.append("".join(current).strip())
            current = []
            continue
        current.append(char)
    parts.append("".join(current).strip())
    return tuple(parts)


_LINE = re.compile(
    r'^\\copy \((?P<select>SELECT (?P<list>.*) FROM "(?P<schema>[a-z_]+)"\."(?P<table>[a-z_]+)")\)'
    r" TO (?P<rest>.*)$"
)
_TARGET = re.compile(r"^'(?P<file>[^']*)' WITH \(FORMAT csv, HEADER true\) -- columns: ")


def _parse_export_line(raw: str) -> ExportLine:
    match = _LINE.fullmatch(raw)
    assert match is not None, f"an export line has an unexpected form: {raw[:80]}"
    target = _TARGET.match(match["rest"])
    assert target is not None, f"an export line has an unexpected TO clause: {match['rest'][:80]}"
    listed = re.findall(r'"([a-z_]+)"', match["rest"].partition("-- columns:")[2])
    return ExportLine(
        schema=match["schema"],
        table=match["table"],
        select=match["select"],
        expressions=_split_select(match["list"]),
        listed_columns=tuple(listed),
        file_name=target["file"],
    )


def _export_lines() -> list[ExportLine]:
    return [_parse_export_line(raw) for raw in _export_block().splitlines()]


def _quote(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def _expected_expression(entry: Disposition, data_type: str) -> str:
    """The expression the column's rule gives it in the export SELECT."""
    column = f'"{entry.column}"'
    if entry.realdata == "typed":
        return column
    if entry.distinct_by:
        return (
            f"CASE WHEN {column} IS NULL THEN NULL"
            f" ELSE '{DISTINCT_PREFIX}' || \"{entry.distinct_by}\"::text END AS {column}"
        )
    if entry.realdata == "vocab":
        listed = ", ".join(_quote(value) for value in entry.vocabulary)
        return (
            f"CASE WHEN {column} IS NULL THEN NULL WHEN {column} IN ({listed})"
            f" THEN {column} ELSE '{OTHER}' END AS {column}"
        )
    placeholder = (
        f"'{PLACEHOLDER_JSON}'::jsonb" if data_type in JSON_TYPES else f"'{PLACEHOLDER_TEXT}'"
    )
    return f"CASE WHEN {column} IS NULL THEN NULL ELSE {placeholder} END AS {column}"


def _readme_vocabularies() -> dict[tuple[str, str], frozenset[str]]:
    vocab = re.compile(r'^CASE WHEN "([a-z_]+)" IS NULL THEN NULL WHEN "\1" IN \((.*)\) THEN "\1"')
    found: dict[tuple[str, str], frozenset[str]] = {}
    for line in _export_lines():
        for expression in line.expressions:
            match = vocab.match(expression)
            if match is not None:
                values = re.findall(r"'((?:[^']|'')*)'", match[2])
                found[(line.table, match[1])] = frozenset(v.replace("''", "'") for v in values)
    return found


def _check_values(url: str, constraint: str) -> frozenset[str]:
    with psycopg.connect(url) as connection:
        row = connection.execute(
            "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = %s", (constraint,)
        ).fetchone()
    assert row is not None, f"the migrated schema has no constraint {constraint}"
    return frozenset(re.findall(r"'((?:[^']|'')*)'::text", row[0]))


def _protected_author_types() -> frozenset[str]:
    """The author_type literals the comment route compares against, resolved by name."""
    module = importlib.import_module("gobby.servers.routes.tasks_comment_routes")
    found: set[str] = set()
    for node in ast.walk(ast.parse(COMMENT_ROUTES.read_text(encoding="utf-8"))):
        if not (
            isinstance(node, ast.Compare)
            and isinstance(node.left, ast.Attribute)
            and node.left.attr == "author_type"
        ):
            continue
        for comparator in node.comparators:
            if isinstance(comparator, ast.Constant) and isinstance(comparator.value, str):
                found.add(comparator.value)
            elif isinstance(comparator, ast.Name):
                found.add(str(getattr(module, comparator.id)))
    return frozenset(found)


def _read_csv(path: Path) -> list[list[str]]:
    with path.open(newline="", encoding="utf-8") as handle:
        return list(csv.reader(handle))


def _write_csv(path: Path, rows: Sequence[Sequence[str]]) -> None:
    with path.open("w", newline="", encoding="utf-8") as handle:
        csv.writer(handle, lineterminator="\n").writerows(rows)


def _drop_and_confirm(suffix: str) -> None:
    load.drop(suffix)
    assert not _database_exists(_expected_name(suffix)), "the guarded drop left the database"


# Refusals: each names what it refused, and each happens before any database exists.


@pytest.mark.parametrize("entry", ["public.secrets.csv", "public.tasks.csv.bak", "notes.txt"])
def test_refuses_file_name_not_allowlisted(csv_dir: Path, suffix: str, entry: str) -> None:
    (csv_dir / entry).write_text("id\n", encoding="utf-8")
    before = _realdata_databases()
    message = _refusal(csv_dir, suffix)
    assert message is not None, f"the loader accepted the entry {entry}"
    assert entry in message, f"the refusal does not name {entry}: {message}"
    assert _realdata_databases() == before, "a database exists after the refusal"


@pytest.mark.parametrize("change", ["reordered", "missing", "extra"])
def test_refuses_header_not_exact_column_list(csv_dir: Path, suffix: str, change: str) -> None:
    path = csv_dir / "public.projects.csv"
    rows = _read_csv(path)
    header = rows[0]
    if change == "reordered":
        rows[0] = [header[1], header[0], *header[2:]]
    elif change == "missing":
        rows = [row[:-1] for row in rows]
    else:
        rows = [[*row, "x"] for row in rows]
        rows[0][-1] = "extra_column"
    _write_csv(path, rows)
    before = _realdata_databases()
    message = _refusal(csv_dir, suffix)
    assert message is not None, f"the loader accepted the {change} header"
    assert "public.projects" in message and "header" in message.lower(), message
    assert _realdata_databases() == before, "a database exists after the refusal"


@pytest.mark.parametrize("marker", ["directory", "file"])
def test_refuses_directory_inside_checkout(tmp_path: Path, suffix: str, marker: str) -> None:
    checkout = tmp_path / "checkout"
    checkout.mkdir()
    if marker == "directory":
        (checkout / ".git").mkdir()
    else:
        (checkout / ".git").write_text("gitdir: elsewhere\n", encoding="utf-8")
    inside = checkout / "nested" / "export"
    shutil.copytree(FIXTURES, inside)
    before = _realdata_databases()
    message = _refusal(inside, suffix)
    assert message is not None, f"the loader accepted a directory under a .git {marker}"
    assert "checkout" in message.lower(), f"the refusal does not name the checkout: {message}"
    assert _realdata_databases() == before, "a database exists after the refusal"


@pytest.mark.parametrize(
    "bad", ["0123456789AB", "0123456789a", "0123456789abc", "0123456789ag", "../0123456789"]
)
def test_refuses_bad_suffix(csv_dir: Path, bad: str) -> None:
    before = _realdata_databases()
    message = _refusal(csv_dir, bad)
    assert message is not None, f"the loader accepted the suffix {bad!r}"
    assert "suffix" in message.lower(), f"the refusal does not name the suffix: {message}"
    assert _realdata_databases() == before, "a database exists after the refusal"


def test_refuses_existing_database(csv_dir: Path, suffix: str) -> None:
    name = _expected_name(suffix)
    with psycopg.connect(_admin_url(), autocommit=True) as connection:
        connection.execute(sql.SQL("CREATE DATABASE {}").format(sql.Identifier(name)))
    try:
        message = _refusal(csv_dir, suffix)
        kept = _database_exists(name)
    finally:
        load.drop(suffix)
    assert message is not None, f"the loader accepted an existing database {name}"
    assert "exists" in message.lower() and name in message, message
    assert kept, "the refusal dropped a database it did not create"
    assert not _database_exists(name), "the guarded drop left the database"


def _name_refusal(name: str) -> str | None:
    """The guard's refusal of a database name, or None when it accepted the name."""
    try:
        load.check_database_name(name)
    except load.LoadRefused as exc:
        return str(exc)
    return None


@pytest.mark.parametrize(
    "name",
    [
        "gobby_test",
        "postgres",
        "gobby_realdata",
        "gobby_harness_1_0123456789ab",
        "xgobby_realdata_0123456789ab",
        "gobby_realdata_0123456789ab_x",
    ],
)
def test_refuses_non_prefixed_database_name(name: str) -> None:
    refusal = _name_refusal(name)
    assert refusal is not None, f"the guard accepted the database name {name!r}"
    assert "gobby_realdata_" in refusal, f"the refusal does not name the prefix: {refusal}"
    assert _name_refusal("gobby_realdata_0123456789ab") is None, "the guard refused a good name"
    assert load.database_name("0123456789ab") == "gobby_realdata_0123456789ab", (
        "the guard derives no gobby_realdata_ name from a good suffix"
    )


@pytest.mark.parametrize("variable", REFUSED_ENV)
def test_guard_refuses_any_pg_prefixed_variable_and_database_url(
    variable: str,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    opened: list[object] = []
    real_connect = psycopg.connect

    def counting_connect(*args: Any, **kwargs: Any) -> psycopg.Connection[Any]:
        opened.append(args)
        return real_connect(*args, **kwargs)

    monkeypatch.setattr(psycopg, "connect", counting_connect)
    absent = tmp_path / "absent-export"
    argv = ["--csv-dir", str(absent), "--suffix", "0123456789ab", "--gdaemon", str(absent)]
    code = load.main(argv, {"HOME": str(tmp_path), variable: "synthetic"})
    stderr = capsys.readouterr().err
    assert code != 0, f"the loader ran with {variable} set"
    assert variable in stderr, f"the refusal does not name {variable}: {stderr}"
    assert str(absent) not in stderr, "an argument was read before the environment guard"
    assert opened == [], "a connection was opened before the environment guard refused"


# Runs the tool as its script under an audit hook that records every open of the disposition
# table, then prints the exit code and those opens as one JSON line.
_AUDITED_RUN = """
import json, os, runpy, sys
table, script, *tool_args = sys.argv[1:]
opens = []
def record(event, args):
    if event == "open" and args and isinstance(args[0], (str, bytes, os.PathLike)):
        path = os.fsdecode(args[0])
        if os.path.basename(path) == os.path.basename(table):
            if os.path.realpath(path) == table:
                opens.append(path)
sys.addaudithook(record)
sys.argv = [script, *tool_args]
try:
    runpy.run_path(script, run_name="__main__")
    code = 0
except SystemExit as exc:
    code = exc.code
print(json.dumps({"code": code, "opens": opens}))
"""


def test_guard_refuses_before_the_disposition_table_is_opened(tmp_path: Path) -> None:
    absent = tmp_path / "absent-export"
    variable = "PGOPTIONS"
    result = subprocess.run(
        [
            sys.executable,
            "-I",
            "-c",
            _AUDITED_RUN,
            os.path.realpath(TABLE_PATH),
            str(LOAD_PATH),
            "--csv-dir",
            str(absent),
            "--suffix",
            "0123456789ab",
            "--gdaemon",
            str(absent),
        ],
        cwd=tmp_path,
        env={variable: "synthetic"},
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )
    lines = result.stdout.strip().splitlines()
    assert result.returncode == 0 and lines, f"the audited run did not finish: {result.stderr}"
    outcome = json.loads(lines[-1])
    assert outcome["code"] not in (0, None), f"the tool ran with {variable} set"
    assert variable in result.stderr, f"the refusal does not name {variable}: {result.stderr}"
    assert outcome["opens"] == [], (
        f"the disposition table was opened before the environment guard refused: {outcome}"
    )


def test_resolves_directory_to_real_path_and_refuses_symlinked_entry(
    tmp_path: Path, suffix: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    export = tmp_path / "export"
    shutil.copytree(FIXTURES, export)
    elsewhere = tmp_path / "elsewhere"
    elsewhere.mkdir()
    valid = elsewhere / "public.tasks.csv"
    (export / "public.tasks.csv").rename(valid)
    link = export / "public.tasks.csv"
    link.symlink_to(valid)
    opened: list[str] = []
    real_open = os.open

    def recording_open(path: Any, *args: Any, **kwargs: Any) -> int:
        opened.append(os.fspath(path))
        return real_open(path, *args, **kwargs)

    monkeypatch.setattr(os, "open", recording_open)
    before = _realdata_databases()
    message = _refusal(export, suffix)
    monkeypatch.undo()
    assert message is not None, "the loader accepted a symlinked entry that points at a valid CSV"
    assert "public.tasks.csv" in message and "link" in message.lower(), message
    assert not any(Path(path).name == "public.tasks.csv" for path in opened), (
        "the symlinked entry was opened before it was refused"
    )

    checkout = tmp_path / "checkout"
    (checkout / ".git").mkdir(parents=True)
    inside = checkout / "data"
    shutil.copytree(FIXTURES, inside)
    pointer = tmp_path / "pointer"
    pointer.symlink_to(inside, target_is_directory=True)
    message = _refusal(pointer, suffix)
    assert message is not None, "the loader accepted a directory link into a checkout"
    assert "checkout" in message.lower(), message
    assert os.path.realpath(inside) in message, "the checkout check did not judge the real path"
    assert _realdata_databases() == before, "a database exists after the refusals"


# The load.


def test_child_environment_is_clean(
    csv_dir: Path, suffix: str, gdaemon: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home = tmp_path / "child-home"
    unit = load.child_environment("host=127.0.0.1 port=60892", home)
    assert unit == {
        "PATH": CHILD_PATH,
        "HOME": str(home),
        "GOBBY_DATABASE_URL": "host=127.0.0.1 port=60892",
    }, "the child environment is not exactly PATH, HOME and GOBBY_DATABASE_URL"
    children: list[tuple[list[str], Mapping[str, str] | None]] = []
    real_init = subprocess.Popen.__init__

    def recording_init(self: subprocess.Popen[Any], args: Any, *rest: Any, **kwargs: Any) -> None:
        argv = [os.fspath(args)] if isinstance(args, str | bytes | os.PathLike) else list(args)
        children.append(([str(part) for part in argv], kwargs.get("env")))
        real_init(self, args, *rest, **kwargs)

    monkeypatch.setattr(subprocess.Popen, "__init__", recording_init)
    try:
        name = load.load(csv_dir, suffix, gdaemon)
        monkeypatch.undo()
        assert name == _expected_name(suffix), "the loader created no database"
        builds = [env for argv, env in children if argv and Path(argv[0]) == gdaemon]
        assert builds, "the loader ran no schema build with the given gdaemon"
        for argv, env in children:
            assert env is not None, f"the child {argv[0]} inherited the test environment"
            assert set(env) == {"PATH", "HOME", "GOBBY_DATABASE_URL"}, sorted(env)
            assert env["PATH"] == CHILD_PATH
            assert Path(env["HOME"]).resolve() != Path.home().resolve()
            assert not Path(env["HOME"]).resolve().is_relative_to(REPO_ROOT)
            target = conninfo_to_dict(env["GOBBY_DATABASE_URL"])
            assert (
                target.get("host"),
                str(target.get("port")),
                target.get("user"),
                target.get("dbname"),
            ) == (
                "127.0.0.1",
                str(TEST_HUB_PORT),
                TEST_HUB_USER,
                name,
            ), "the schema build was pointed at another database"
    finally:
        monkeypatch.undo()
        _drop_and_confirm(suffix)


def test_identity_asserted_on_every_connection_and_before_drop(
    csv_dir: Path, suffix: str, gdaemon: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    opened: list[psycopg.Connection[Any]] = []
    asserted: list[tuple[psycopg.Connection[Any], str]] = []
    real_connect = psycopg.connect
    real_assert = load.assert_identity

    def counting_connect(*args: Any, **kwargs: Any) -> psycopg.Connection[Any]:
        connection = real_connect(*args, **kwargs)
        opened.append(connection)
        return connection

    def counting_assert(connection: psycopg.Connection[Any], dbname: str) -> None:
        asserted.append((connection, dbname))
        real_assert(connection, dbname)

    monkeypatch.setattr(psycopg, "connect", counting_connect)
    monkeypatch.setattr(load, "assert_identity", counting_assert)
    try:
        name = load.load(csv_dir, suffix, gdaemon)
        load.drop(suffix)
    finally:
        monkeypatch.undo()
    assert opened, "the loader opened no connection"
    assert name == _expected_name(suffix), "the loader created no database"
    assert not _database_exists(name), "the guarded drop left the database"
    asserted_ids = {id(connection) for connection, _dbname in asserted}
    unchecked = [
        connection.info.dbname for connection in opened if id(connection) not in asserted_ids
    ]
    assert unchecked == [], f"connections used without the identity assertion: {unchecked}"
    assert len(asserted) == len(opened) + 1, (
        f"{len(asserted)} identity assertions for {len(opened)} connections and one drop"
    )


def _module_database_names() -> dict[str, str]:
    """Each module-level ``*_DATABASE`` constant of the tool, with its value."""
    tree = ast.parse(LOAD_PATH.read_text(encoding="utf-8"))
    names: dict[str, str] = {}
    for statement in tree.body:
        target: ast.expr | None = None
        value: ast.expr | None = None
        if isinstance(statement, ast.AnnAssign):
            target, value = statement.target, statement.value
        elif isinstance(statement, ast.Assign) and len(statement.targets) == 1:
            target, value = statement.targets[0], statement.value
        if (
            isinstance(target, ast.Name)
            and target.id.endswith("_DATABASE")
            and isinstance(value, ast.Constant)
            and isinstance(value.value, str)
        ):
            names[target.id] = value.value
    return names


def test_every_connection_names_the_base_or_the_target_database(
    csv_dir: Path, suffix: str, gdaemon: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    dbnames: list[str] = []
    real_connect = psycopg.connect

    def recording_connect(*args: Any, **kwargs: Any) -> psycopg.Connection[Any]:
        connection = real_connect(*args, **kwargs)
        dbnames.append(connection.info.dbname)
        return connection

    monkeypatch.setattr(psycopg, "connect", recording_connect)
    try:
        name = load.load(csv_dir, suffix, gdaemon)
        load.drop(suffix)
    finally:
        monkeypatch.undo()
        if _database_exists(_expected_name(suffix)):
            load.drop(suffix)
    assert name == _expected_name(suffix), "the loader created no database"
    assert dbnames, "the loader opened no connection"
    allowed = {"gobby_test", name}
    assert set(dbnames) <= allowed, (
        f"the tool opened connections to {sorted(set(dbnames) - allowed)}, not only the base"
        f" database gobby_test or {name}"
    )
    assert _module_database_names() == {"BASE_DATABASE": "gobby_test"}, (
        f"the module holds database names other than the one base name: {_module_database_names()}"
    )
    constants = {
        node.value
        for node in ast.walk(ast.parse(LOAD_PATH.read_text(encoding="utf-8")))
        if isinstance(node, ast.Constant) and isinstance(node.value, str)
    }
    assert constants.isdisjoint({"postgres", "template0", "template1"}), (
        "the module names a maintenance database other than the base"
    )


def test_load_failure_leaves_no_database(csv_dir: Path, suffix: str, gdaemon: Path) -> None:
    path = csv_dir / "public.tasks.csv"
    rows = _read_csv(path)
    rows[1][rows[0].index("closed_reason")] = ""
    _write_csv(path, rows)
    failure: load.RealdataError | None = None
    try:
        load.load(csv_dir, suffix, gdaemon)
    except load.RealdataError as exc:
        failure = exc
    finally:
        created = _database_exists(_expected_name(suffix))
        # The tool's own failure cleanup is under test, so what it left is removed raw.
        _force_drop(_expected_name(suffix))
    assert failure is not None, "the loader accepted a row that violates tasks_closed_reason_check"
    assert isinstance(failure, load.LoadFailed), f"the failure is not a load failure: {failure!r}"
    assert not created, "the failed load left its database behind"


def test_loads_synthetic_csv_into_migrated_schema_with_constraints(
    csv_dir: Path, suffix: str, gdaemon: Path
) -> None:
    name = load.load(csv_dir, suffix, gdaemon)
    try:
        assert name == _expected_name(suffix), "the loader created no database"
        with psycopg.connect(_target_conninfo(name)) as connection:
            for schema, table in FIVE_TABLES:
                rows = _read_csv(FIXTURES / f"{schema}.{table}.csv")
                ids = {row[0] for row in rows[1:]}
                loaded = {
                    str(row[0])
                    for row in connection.execute(
                        sql.SQL("SELECT id FROM {}").format(sql.Identifier(schema, table))
                    ).fetchall()
                }
                assert ids <= loaded, f"{table} lacks fixture rows {sorted(ids - loaded)}"
                if table != "projects":
                    assert len(loaded) == len(ids), f"{table} holds rows the fixture lacks"
            project_ids = [row[0] for row in _read_csv(FIXTURES / "public.projects.csv")[1:]]
            names: dict[str, str] = dict(
                connection.execute(
                    "SELECT id::text, name FROM projects WHERE id = ANY(%s::uuid[])",
                    (project_ids,),
                ).fetchall()
            )
            assert names == {pid: f"{DISTINCT_PREFIX}{pid}" for pid in project_ids}, (
                "a loaded project name is not the distinct placeholder of its own id"
            )
            withheld = connection.execute(
                "SELECT count(*) FROM tasks WHERE created_in_session_id IS NOT NULL"
                " OR claimed_by_session_id IS NOT NULL OR closed_in_session_id IS NOT NULL"
                " OR delegated_by_session_id IS NOT NULL OR delegated_to_session_id IS NOT NULL"
            ).fetchone()
            assert withheld == (0,), "a withheld session column is not NULL"
            buckets: dict[str, str] = dict(
                connection.execute("SELECT id::text, state_bucket FROM tasks").fetchall()
            )
            assert buckets == {
                "0e000000-0000-4000-8000-000000000101": "closed",
                "0e000000-0000-4000-8000-000000000102": "escalated",
                "0e000000-0000-4000-8000-000000000103": "needs_human",
                "0e000000-0000-4000-8000-000000000104": "deferred",
                "0e000000-0000-4000-8000-000000000105": "open",
            }, "the computed state buckets differ"
            marker = connection.execute(
                sql.SQL("SELECT loaded_at, dispositions_sha256 FROM {}").format(
                    sql.Identifier(load.MARKER_TABLE or "realdata_loaded")
                )
            ).fetchall()
            digest = hashlib.sha256(TABLE_PATH.read_bytes()).hexdigest()
            assert len(marker) == 1 and marker[0][0] is not None, "the marker row is missing"
            assert marker[0][1] == digest, "the marker does not name the disposition table"
            foreign = connection.execute(
                "SELECT contype FROM pg_constraint WHERE conname = 'tasks_project_id_fkey'"
            ).fetchone()
            assert foreign == ("f",), "the tasks project foreign key is gone"
            not_null = connection.execute(
                "SELECT is_nullable FROM information_schema.columns"
                " WHERE table_name = 'tasks' AND column_name = 'title'"
            ).fetchone()
            assert not_null == ("NO",), "tasks.title lost its NOT NULL constraint"
            for table, loaded_max in (("task_dependencies", 3), ("task_lifecycle_events", 4)):
                following = connection.execute(
                    "SELECT nextval(pg_get_serial_sequence(%s, 'id'))", (f"public.{table}",)
                ).fetchone()
                assert following is not None and following[0] > loaded_max, (
                    f"the {table} identity sequence is behind the loaded maximum"
                )
    finally:
        _drop_and_confirm(suffix)


def test_every_not_null_column_without_default_is_selected(
    csv_dir: Path, suffix: str, gdaemon: Path, migrated: MigratedSource
) -> None:
    assert set(load.load_tables()) == set(FIVE_TABLES), "load_tables does not name the five tables"
    defaults: dict[tuple[str, str], str | None] = {}
    for _schema, table in FIVE_TABLES:
        selected = {entry.column for entry in _selected(table)}
        for column in migrated.columns(table):
            defaults[(table, column.name)] = column.default
            if not column.nullable and column.default is None:
                assert column.name in selected, f"{table}.{column.name} is NOT NULL and unselected"
    name = load.load(csv_dir, suffix, gdaemon)
    try:
        assert name == _expected_name(suffix), "the loader created no database"
        loaded = {
            (table, column.name): column.default
            for _schema, table in FIVE_TABLES
            for column in _columns(_target_conninfo(name), table)
        }
        assert loaded == defaults, "the loader changed a column default of the migrated schema"
    finally:
        _drop_and_confirm(suffix)


def _environment_reads(tree: ast.Module) -> list[int]:
    """Lines that read the environment outside the guard and the script entry point."""
    allowed: set[int] = set()
    for statement in tree.body:
        if isinstance(statement, ast.FunctionDef) and statement.name == "guard_environment":
            allowed.update(id(child) for child in ast.walk(statement))
        if (
            isinstance(statement, ast.If)
            and isinstance(statement.test, ast.Compare)
            and isinstance(statement.test.left, ast.Name)
            and statement.test.left.id == "__name__"
        ):
            allowed.update(id(child) for child in ast.walk(statement))
    lines: list[int] = []
    for node in ast.walk(tree):
        reads = (
            isinstance(node, ast.Attribute) and node.attr in {"environ", "environb", "getenv"}
        ) or (isinstance(node, ast.Name) and node.id in {"environ", "environb", "getenv"})
        if reads and id(node) not in allowed:
            lines.append(getattr(node, "lineno", 0))
    return lines


def test_module_has_no_live_hub_identity_and_no_sql_file_path() -> None:
    assert (load.TARGET_HOST, load.TARGET_PORT, load.DATABASE_PREFIX) == (
        "127.0.0.1",
        TEST_HUB_PORT,
        "gobby_realdata_",
    ), "the module does not define the fixed target identity"
    assert (load.REFUSED_ENV_PREFIX, load.REFUSED_ENV_NAMES) == ("PG", ("DATABASE_URL",)), (
        "the module does not define the environment refusal rule"
    )
    source = LOAD_PATH.read_text(encoding="utf-8")
    tree = ast.parse(source)
    assert "60891" not in source, "the module names the live hub's port"
    assert "bootstrap.yaml" not in source, "the module names the bootstrap file"
    assert _environment_reads(tree) == [], "the module reads the environment outside the guard"
    for helper in ("hub_backup", "dump_postgres", "drain_ephemeral_principals", "_reset_postgres"):
        assert helper not in source, f"the module reaches the hub-backup helper {helper}"
    assert re.search(r"\b(psql|pg_restore|pg_dump)\b", source) is None, "a dump tool is named"
    flags = [
        node.value
        for node in ast.walk(tree)
        if isinstance(node, ast.Constant) and isinstance(node.value, str) and node.value == "-f"
    ]
    assert flags == [], "the module passes a -f file argument"


def test_documented_invocation_runs_verbatim(tmp_path: Path, suffix: str, gdaemon: Path) -> None:
    blocks = [block.strip() for block in _readme_blocks() if "realdata/load.py --csv-dir" in block]
    assert blocks == [DOCUMENTED_INVOCATION], "the README does not carry the invocation verbatim"
    export = tmp_path / "export"
    shutil.copytree(FIXTURES, export)
    workdir = tmp_path / "elsewhere"
    workdir.mkdir()
    command = (
        DOCUMENTED_INVOCATION.replace("<directory outside any checkout>", str(export))
        .replace("<12 hex>", suffix)
        .replace("<path of the gdaemon built from this checkout>", str(gdaemon))
        .replace("<checkout>", str(REPO_ROOT))
    )
    argv = shlex.split(command)
    result = subprocess.run(
        argv, cwd=workdir, env={}, capture_output=True, text=True, timeout=600, check=False
    )
    name = _expected_name(suffix)
    try:
        assert result.returncode == 0, f"the documented invocation failed: {result.stderr[-2000:]}"
        with psycopg.connect(_target_conninfo(name)) as connection:
            count = connection.execute("SELECT count(*) FROM realdata_loaded").fetchone()
        assert count == (1,), "the documented invocation left no marker"
    finally:
        dropped = subprocess.run(
            [argv[0], "-I", str(LOAD_PATH), "--drop", "--suffix", suffix],
            cwd=workdir,
            env={},
            capture_output=True,
            text=True,
            timeout=120,
            check=False,
        )
        exists = _database_exists(name)
        if exists:
            load.drop(suffix)
    assert dropped.returncode == 0, f"the guarded drop form failed: {dropped.stderr[-2000:]}"
    assert not exists, "the guarded drop form left the database"


# The export script, generated from the disposition table.


def test_export_script_regenerates_from_table() -> None:
    assert _export_block() == export_script(), "the README's export script differs from the table"
    selects = export_selects()
    assert {(line.schema, line.table): line.select for line in _export_lines()} == selects, (
        "the README's SELECTs differ from export_selects()"
    )
    text = README.read_text(encoding="utf-8")
    assert "rename" not in text.lower(), "the README asks the operator to rename an export file"
    moves = [block for block in _readme_blocks() if re.search(r"^\s*mv\s", block, re.MULTILINE)]
    assert moves == [], "the README carries a file move"


def test_export_script_names_each_file_by_schema_and_table() -> None:
    lines = [_parse_export_line(raw) for raw in export_script().splitlines()]
    assert lines, "the generated export script has no line"
    named = {(line.schema, line.table): line.file_name for line in lines}
    assert named == {key: f"{key[0]}.{key[1]}.csv" for key in named}, (
        f"an export file is not named <schema>.<table>.csv: {sorted(named.values())}"
    )


def test_export_script_wraps_each_export_select() -> None:
    selects = export_selects()
    assert selects, "export_selects() returns no SELECT"
    lines = [_parse_export_line(raw) for raw in export_script().splitlines()]
    assert {(line.schema, line.table): line.select for line in lines} == selects, (
        "the export script's SELECTs differ from export_selects()"
    )


def test_export_gives_the_project_name_a_placeholder_distinct_by_id() -> None:
    distinct = {
        (entry.schema, entry.table, entry.column): entry.distinct_by
        for entry in load_dispositions().entries
        if entry.distinct_by
    }
    assert distinct == {("public", "projects", "name"): "id"}, (
        f"the distinct placeholder entries are {distinct}, not public.projects.name by id"
    )
    selects = export_selects()
    projects = selects.get(("public", "projects"), "")
    expected = (
        f'CASE WHEN "name" IS NULL THEN NULL ELSE \'{DISTINCT_PREFIX}\' || "id"::text END AS "name"'
    )
    assert expected in projects, f"the projects SELECT lacks {expected}: {projects[:200]!r}"
    appending = sorted(
        key
        for key, select in selects.items()
        if key != ("public", "projects") and f"'{DISTINCT_PREFIX}' ||" in select
    )
    assert appending == [], (
        f"another table's SELECT appends a column to the placeholder: {appending}"
    )


def test_export_expressions_follow_disposition_rules(migrated: MigratedSource) -> None:
    lines = _export_lines()
    expected_tables = {
        (entry.schema, entry.table)
        for entry in load_dispositions().entries
        if entry.realdata in SELECTING_RULES
    }
    assert {(line.schema, line.table) for line in lines} == expected_tables, (
        "the export lines do not cover exactly the tables with selected columns"
    )
    assert len(lines) == len(expected_tables), "a table has two export lines"
    for line in lines:
        types = {column.name: column.data_type for column in migrated.columns(line.table)}
        order = list(types)
        selected = sorted(_selected(line.table), key=lambda entry: order.index(entry.column))
        expected = tuple(_expected_expression(entry, types[entry.column]) for entry in selected)
        assert line.expressions == expected, f"{line.table}: an expression breaks its rule"
        assert line.listed_columns == tuple(entry.column for entry in selected), (
            f"{line.table}: the listed columns differ from the selected ones"
        )
        assert line.file_name == f"{line.schema}.{line.table}.csv", (
            f"{line.table}: the export file {line.file_name!r} is not the name the loader accepts"
        )


def test_export_vocabularies_match_schema_checks_and_code_constants(
    migrated: MigratedSource,
) -> None:
    readme = _readme_vocabularies()
    url = migrated.url()
    sources: dict[tuple[str, str], frozenset[str]] = {
        key: _check_values(url, constraint) for key, constraint in CHECK_VOCABULARIES.items()
    }
    sources.update(CODE_VOCABULARIES)
    default = next(
        column.default
        for column in migrated.columns("task_comments")
        if column.name == "author_type"
    )
    assert default is not None, "task_comments.author_type has no default"
    defaults = frozenset(re.findall(r"'((?:[^']|'')*)'::text", default))
    sources[("task_comments", "author_type")] = defaults | _protected_author_types()
    assert set(readme) == set(sources), (
        "the README's vocabulary columns differ from the sourced ones"
    )
    for key, values in sources.items():
        assert readme[key] == values, f"{key[0]}.{key[1]}: the vocabulary differs from its source"


def _insert(
    connection: psycopg.Connection[Any],
    table: str,
    values: Mapping[str, object],
    json_columns: set[str],
) -> None:
    columns = list(values)
    placeholders = [
        sql.SQL("%s::jsonb") if column in json_columns else sql.SQL("%s") for column in columns
    ]
    connection.execute(
        sql.SQL("INSERT INTO {} ({}) VALUES ({})").format(
            sql.Identifier("public", table),
            sql.SQL(", ").join(sql.Identifier(column) for column in columns),
            sql.SQL(", ").join(placeholders),
        ),
        [values[column] for column in columns],
    )


def test_export_of_sensitive_text_rows_leaks_no_text(
    tmp_path: Path, suffix: str, gdaemon: Path, migrated: MigratedSource
) -> None:
    lines = _export_lines()
    for line in lines:
        assert "~" not in line.select, f"{line.table}: the SELECT uses a regular expression"
        assert "SIMILAR TO" not in line.select.upper(), f"{line.table}: SIMILAR TO in the SELECT"
        assert "regexp_" not in line.select.lower(), f"{line.table}: a regexp_ function"
    text_columns = {
        table: {c.name: c.data_type for c in migrated.columns(table) if c.data_type in TEXT_TYPES}
        for _schema, table in FIVE_TABLES
    }
    rows = (None, *PATTERN_SENTINELS)
    sentinels: set[str] = set(PATTERN_SENTINELS)

    def text_values(table: str, pattern: str | None) -> dict[str, object]:
        values: dict[str, object] = {}
        for column, data_type in text_columns[table].items():
            value = LEGAL_TEXT.get((table, column))
            if value is None:
                value = pattern or f"leak:{table}.{column}:free-text"
                sentinels.add(value)
            values[column] = json.dumps(value) if data_type in JSON_TYPES else value
        return values

    def json_set(table: str) -> set[str]:
        return {c for c, t in text_columns[table].items() if t in JSON_TYPES}

    task_ids = [f"00000000-0000-4000-8000-{900 + index:012d}" for index in range(len(rows))]
    outputs: dict[str, list[list[str]]] = {}
    with psycopg.connect(migrated.url()) as connection:
        with connection.transaction(force_rollback=True):
            for index, pattern in enumerate(rows):
                project = f"00000000-0000-4000-8000-{800 + index:012d}"
                _insert(
                    connection,
                    "projects",
                    {"id": project, **text_values("projects", pattern)},
                    json_set("projects"),
                )
                _insert(
                    connection,
                    "tasks",
                    {"id": task_ids[index], "project_id": project, **text_values("tasks", pattern)},
                    json_set("tasks"),
                )
            for index, pattern in enumerate(rows):
                task = task_ids[index]
                _insert(
                    connection,
                    "task_dependencies",
                    {
                        "task_id": task,
                        "depends_on": task_ids[index - 1],
                        **text_values("task_dependencies", pattern),
                    },
                    json_set("task_dependencies"),
                )
                _insert(
                    connection,
                    "task_comments",
                    {
                        "id": f"00000000-0000-4000-8000-{700 + index:012d}",
                        "task_id": task,
                        **text_values("task_comments", pattern),
                    },
                    json_set("task_comments"),
                )
                _insert(
                    connection,
                    "task_lifecycle_events",
                    {"task_id": task, **text_values("task_lifecycle_events", pattern)},
                    json_set("task_lifecycle_events"),
                )
            for line in lines:
                if (line.schema, line.table) not in FIVE_TABLES:
                    continue
                with connection.cursor() as cursor:
                    statement = f"COPY ({line.select}) TO STDOUT (FORMAT csv, HEADER true)"
                    with cursor.copy(statement.encode()) as copy:
                        data = b"".join(bytes(chunk) for chunk in copy)
                outputs[line.table] = list(csv.reader(io.StringIO(data.decode("utf-8"))))
    assert set(outputs) == {table for _schema, table in FIVE_TABLES}, "a table was not exported"
    vocabularies = {
        (entry.table, entry.column): frozenset(entry.vocabulary)
        for _schema, table in FIVE_TABLES
        for entry in _selected(table)
        if entry.realdata == "vocab"
    }
    distinct = {
        (entry.table, entry.column): entry.distinct_by
        for _schema, table in FIVE_TABLES
        for entry in _selected(table)
        if entry.distinct_by
    }
    assert distinct == {("projects", "name"): "id"}, "projects.name has no distinct placeholder"
    for table, output in outputs.items():
        header, body = output[0], output[1:]
        raw = "\n".join(",".join(row) for row in output)
        leaked = sorted(value for value in sentinels if value in raw)
        assert leaked == [], f"{table}: the export carries sentinel text {leaked}"
        for row in body:
            for column, cell in zip(header, row, strict=True):
                data_type = text_columns[table].get(column)
                if data_type is None:
                    continue
                if (table, column) in distinct:
                    own = row[header.index(distinct[(table, column)])]
                    allowed = frozenset({f"{DISTINCT_PREFIX}{own}"})
                elif (table, column) in vocabularies:
                    allowed = vocabularies[(table, column)] | {OTHER, ""}
                elif data_type in JSON_TYPES:
                    allowed = frozenset({PLACEHOLDER_JSON, ""})
                else:
                    allowed = frozenset({PLACEHOLDER_TEXT, ""})
                assert cell in allowed, f"{table}.{column}: the export carries {cell[:40]!r}"
    for table, column in FORMER_PATTERN_COLUMNS:
        header, body = outputs[table][0], outputs[table][1:]
        cells = [row[header.index(column)] for row in body]
        assert cells and all(cell == PLACEHOLDER_TEXT for cell in cells), (
            f"{table}.{column} is not {PLACEHOLDER_TEXT} in every row"
        )
    export = tmp_path / "export"
    export.mkdir()
    file_names = {line.table: line.file_name for line in lines}
    for table, output in outputs.items():
        _write_csv(export / file_names[table], output)
    name = load.load(export, suffix, gdaemon)
    try:
        assert name == _expected_name(suffix), "the export did not load through the loader"
    finally:
        _drop_and_confirm(suffix)
