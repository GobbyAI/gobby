"""The isolated FalkorDB store every graph test reaches, and nothing else.

Tests read GOBBY_TEST_FALKOR_HOST (default 127.0.0.1), GOBBY_TEST_FALKOR_PORT (default 26379) and
GOBBY_TEST_FALKOR_PASSWORD. An unset password skips the test. A host other than loopback, or a
port the live stack owns, is refused, so no test can touch the live store. The Rust twin is
crates/gtest-support/src/falkor_store.rs.
"""

from __future__ import annotations

import os
from dataclasses import dataclass, field

import pytest

ISOLATED_FALKOR_HOST = "127.0.0.1"
ISOLATED_FALKOR_PORT = 26379
REFUSED_FALKOR_PORTS = frozenset({6379, 6380, 6333, 16379})


class FalkorStoreRefused(RuntimeError):
    """A test asked for a FalkorDB address the isolated-store rules refuse."""


@dataclass(frozen=True)
class IsolatedFalkor:
    """Where a graph test connects: the isolated store's address and password."""

    host: str
    port: int
    password: str = field(repr=False)


def isolated_falkor_or_skip() -> IsolatedFalkor:
    """The isolated store from the environment; skips without a password, refuses live ports.

    The address is checked before the password, so a live address never passes as a skip.
    """
    host = os.environ.get("GOBBY_TEST_FALKOR_HOST", ISOLATED_FALKOR_HOST)
    if host != ISOLATED_FALKOR_HOST:
        raise FalkorStoreRefused(
            f"graph tests reach only the loopback isolated store; host {host} refused"
        )
    raw_port = os.environ.get("GOBBY_TEST_FALKOR_PORT", str(ISOLATED_FALKOR_PORT))
    try:
        port = int(raw_port)
    except ValueError as exc:
        raise FalkorStoreRefused(f"GOBBY_TEST_FALKOR_PORT {raw_port} is not a port") from exc
    if not 0 < port < 65536:
        raise FalkorStoreRefused(f"GOBBY_TEST_FALKOR_PORT {raw_port} is not a port")
    if port in REFUSED_FALKOR_PORTS:
        raise FalkorStoreRefused(f"graph tests never reach the live stack; port {port} refused")
    password = os.environ.get("GOBBY_TEST_FALKOR_PASSWORD")
    if not password:
        pytest.skip("GOBBY_TEST_FALKOR_PASSWORD is unset")
    return IsolatedFalkor(host=host, port=port, password=password)
