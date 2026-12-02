"""The isolated FalkorDB fixture refuses the live store, and the e2e suite uses it."""

import subprocess
from pathlib import Path
from typing import cast
from unittest.mock import patch

import pytest

from tests.e2e import test_runtime_boundary
from tests.fixtures.falkor_store import (
    REFUSED_FALKOR_PORTS,
    FalkorStoreRefused,
    isolated_falkor_or_skip,
)

pytestmark = pytest.mark.unit


@pytest.mark.parametrize("port", sorted(REFUSED_FALKOR_PORTS))
def test_refuses_live_port(monkeypatch: pytest.MonkeyPatch, port: int) -> None:
    monkeypatch.setenv("GOBBY_TEST_FALKOR_PASSWORD", "fixture-only")
    monkeypatch.setenv("GOBBY_TEST_FALKOR_HOST", "127.0.0.1")
    monkeypatch.setenv("GOBBY_TEST_FALKOR_PORT", str(port))
    with pytest.raises(FalkorStoreRefused, match=str(port)):
        isolated_falkor_or_skip()


def test_refuses_non_loopback_host(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("GOBBY_TEST_FALKOR_PASSWORD", "fixture-only")
    monkeypatch.setenv("GOBBY_TEST_FALKOR_HOST", "10.0.0.5")
    monkeypatch.delenv("GOBBY_TEST_FALKOR_PORT", raising=False)
    with pytest.raises(FalkorStoreRefused, match=r"10\.0\.0\.5"):
        isolated_falkor_or_skip()


def test_e2e_never_reads_live_container_password(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    monkeypatch.delenv("GOBBY_FALKORDB_PASSWORD", raising=False)
    monkeypatch.setenv("GOBBY_TEST_FALKOR_PASSWORD", "fixture-only")
    monkeypatch.delenv("GOBBY_TEST_FALKOR_HOST", raising=False)
    monkeypatch.delenv("GOBBY_TEST_FALKOR_PORT", raising=False)
    boundary = cast(test_runtime_boundary.BoundaryHarness, None)
    with (
        patch("tests.e2e.test_runtime_boundary.subprocess.run") as inspect,
        patch.object(test_runtime_boundary, "_start_qdrant_key_proxy") as proxy,
        patch.object(test_runtime_boundary, "_install_direct_datastores") as install,
    ):
        inspect.return_value = subprocess.CompletedProcess(
            ["docker"], 0, stdout="GOBBY_FALKORDB_PASSWORD=live-container-secret\n"
        )
        proxy.return_value.url = "http://fixture.invalid"
        install.side_effect = RuntimeError("installer reached")
        with pytest.raises(RuntimeError, match="installer reached"):
            test_runtime_boundary.test_restore_replay_rejected(
                boundary, None, "unused", "unused", tmp_path
            )
    inspect.assert_not_called()
