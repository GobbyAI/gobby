"""Shared fixtures for code_index tests."""

from __future__ import annotations

import uuid
from collections.abc import Iterator
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from gobby.code_index import maintenance_log
from gobby.code_index.models import Symbol
from gobby.code_index.storage import CodeIndexStorage

pytestmark = pytest.mark.unit

if TYPE_CHECKING:
    from gobby.storage.hub.protocol import HubDatabase

# The code_* tables use native uuid identity columns, so test ids must be
# valid UUID strings. These are deterministic (uuid5) like the real indexer's.
PROJECT_ID = str(uuid.uuid5(uuid.NAMESPACE_URL, "gobby://tests/code-index/project-1"))
PROJECT_ID_2 = str(uuid.uuid5(uuid.NAMESPACE_URL, "gobby://tests/code-index/project-2"))
MISSING_ID = str(uuid.uuid5(uuid.NAMESPACE_URL, "gobby://tests/code-index/missing"))
FILE_CONTENT_HASH = "file-abc123"


@pytest.fixture
def isolate_maintenance_logs(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[Path]:
    """Keep dedicated orphan diagnostics in this test's temporary home, and yield that home."""
    monkeypatch.setenv("HOME", str(tmp_path))
    yield tmp_path
    for path in list(maintenance_log._LOGGERS):
        if Path(path).is_relative_to(tmp_path):
            configured_logger = maintenance_log._LOGGERS.pop(path)
            for handler in tuple(configured_logger.handlers):
                configured_logger.removeHandler(handler)
                handler.close()


@pytest.fixture
def code_db(postgres_db: HubDatabase) -> HubDatabase:
    """Database with the code index tables needed by these unit tests."""
    return postgres_db


@pytest.fixture
def code_storage(code_db: HubDatabase) -> CodeIndexStorage:
    """CodeIndexStorage wired to the test database."""
    return CodeIndexStorage(code_db)


@pytest.fixture
def sample_python_source() -> str:
    """Realistic Python source for parser tests."""
    return '''\
"""Module docstring."""

import os
from pathlib import Path


def greet(name: str) -> str:
    """Return a greeting."""
    return f"Hello, {name}!"


class Calculator:
    """A simple calculator."""

    def add(self, a: int, b: int) -> int:
        """Add two numbers."""
        return a + b

    def multiply(self, a: int, b: int) -> int:
        """Multiply two numbers."""
        return a * b


def main() -> None:
    calc = Calculator()
    print(greet("world"))
    print(calc.add(1, 2))
'''


@pytest.fixture
def sample_symbols() -> list[Symbol]:
    """Pre-built Symbol objects for unit tests."""
    project_id = PROJECT_ID
    file_path = "src/app.py"
    language = "python"

    func_sym = Symbol(
        id=Symbol.make_id(project_id, file_path, FILE_CONTENT_HASH, "greet", "function", 50),
        project_id=project_id,
        file_path=file_path,
        name="greet",
        qualified_name="greet",
        kind="function",
        language=language,
        byte_start=50,
        byte_end=120,
        line_start=7,
        line_end=9,
        signature="def greet(name: str) -> str:",
        docstring="Return a greeting.",
        file_content_hash=FILE_CONTENT_HASH,
        content_hash="abc123",
    )

    class_sym = Symbol(
        id=Symbol.make_id(project_id, file_path, FILE_CONTENT_HASH, "Calculator", "class", 130),
        project_id=project_id,
        file_path=file_path,
        name="Calculator",
        qualified_name="Calculator",
        kind="class",
        language=language,
        byte_start=130,
        byte_end=350,
        line_start=12,
        line_end=22,
        signature="class Calculator:",
        docstring="A simple calculator.",
        file_content_hash=FILE_CONTENT_HASH,
        content_hash="def456",
    )

    method_sym = Symbol(
        id=Symbol.make_id(project_id, file_path, FILE_CONTENT_HASH, "add", "method", 200),
        project_id=project_id,
        file_path=file_path,
        name="add",
        qualified_name="Calculator.add",
        kind="method",
        language=language,
        byte_start=200,
        byte_end=280,
        line_start=16,
        line_end=18,
        signature="def add(self, a: int, b: int) -> int:",
        docstring="Add two numbers.",
        parent_symbol_id=class_sym.id,
        file_content_hash=FILE_CONTENT_HASH,
        content_hash="ghi789",
    )

    return [func_sym, class_sym, method_sym]
