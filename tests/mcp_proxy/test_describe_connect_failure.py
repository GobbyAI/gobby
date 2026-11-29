"""The public-safe description of a transport failure."""

from __future__ import annotations

import errno
from types import SimpleNamespace

import pytest

from gobby.mcp_proxy.connection_cleanup import describe_connect_failure
from gobby.mcp_proxy.models import MCPError

pytestmark = pytest.mark.unit

SENTINEL = "sentinel-credential-7f3a"


class StatusError(Exception):
    def __init__(self, status_code: object) -> None:
        super().__init__(f"for url 'https://operator:{SENTINEL}@mcp.internal/rpc'")
        self.response = SimpleNamespace(status_code=status_code)


def test_gobby_own_failure_keeps_its_message() -> None:
    failure = MCPError("Server 'docs' needs configuration: missing secret(s) DOCS_TOKEN")

    assert describe_connect_failure(failure) == str(failure)


def test_a_single_failure_group_is_described_by_its_leaf() -> None:
    group = ExceptionGroup(
        "outer", [ExceptionGroup("inner", [OSError(errno.ECONNREFUSED, SENTINEL)])]
    )

    assert describe_connect_failure(group) == "ConnectionRefusedError (ECONNREFUSED)"


def test_the_http_status_is_read_from_the_cause_chain() -> None:
    failure = RuntimeError(SENTINEL)
    failure.__context__ = StatusError(503)

    assert describe_connect_failure(failure) == "RuntimeError (HTTP 503)"


def test_a_status_that_is_not_an_integer_is_ignored() -> None:
    assert describe_connect_failure(StatusError("401")) == "StatusError"
    assert describe_connect_failure(StatusError(True)) == "StatusError"


def test_a_cyclic_cause_chain_ends() -> None:
    first = RuntimeError(SENTINEL)
    second = ValueError(SENTINEL)
    first.__cause__ = second
    second.__cause__ = first

    assert describe_connect_failure(first) == "RuntimeError"
