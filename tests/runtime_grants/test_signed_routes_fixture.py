"""Pins the native replay's signed-route fixture to Python's signed-route table.

The front door has no signed-route table yet, so ``callers_replay.rs`` reads
``crates/gdaemon/tests/fixtures/signed_routes.json``. The fixture must list exactly the routes
``gobby.runtime_grants.signed_request`` accepts as signed requests, in the same order.
"""

from __future__ import annotations

import json
from pathlib import Path

from gobby.runtime_grants.signed_request import _SIGNED_ROUTES, signed_route_operation

REPO_ROOT = Path(__file__).resolve().parents[2]
FIXTURE = REPO_ROOT / "crates" / "gdaemon" / "tests" / "fixtures" / "signed_routes.json"


def _fixture_entries() -> list[dict[str, str]]:
    entries: list[dict[str, str]] = json.loads(FIXTURE.read_text(encoding="utf-8"))
    return entries


def _fixture_routes() -> list[tuple[str, str]]:
    return [(entry["method"], entry["path"]) for entry in _fixture_entries()]


def test_fixture_entries_carry_only_a_method_and_a_path() -> None:
    assert all(set(entry) == {"method", "path"} for entry in _fixture_entries())


def test_fixture_routes_equal_pythons_signed_route_table_exactly() -> None:
    assert _fixture_routes() == list(_SIGNED_ROUTES)


def test_every_fixture_route_is_signed_through_the_public_accessor() -> None:
    for method, path in _fixture_routes():
        assert signed_route_operation(method, path) is not None
