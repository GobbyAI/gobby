"""The isolated FalkorDB store every graph test reaches, and nothing else.

Tests read GOBBY_TEST_FALKOR_HOST (default 127.0.0.1), GOBBY_TEST_FALKOR_PORT (default 26379) and
GOBBY_TEST_FALKOR_PASSWORD. An unset password skips the test. A host other than loopback, or a
port the live stack owns, is refused, so no test can touch the live store. The Rust twin is
crates/gtest-support/src/falkor_store.rs.
"""

from __future__ import annotations

from dataclasses import dataclass, field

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
    """The isolated store from the environment; skips without a password, refuses live ports."""
    raise FalkorStoreRefused("isolated_falkor_or_skip is not implemented yet")
