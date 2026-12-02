"""Restore proofs skip without the isolated graph store and retain the real installer path."""

from pathlib import Path
from typing import cast
from unittest.mock import patch

import pytest

from tests.e2e import test_runtime_boundary

pytestmark = pytest.mark.unit


@pytest.mark.parametrize("password", [None, ""])
def test_restore_skips_before_datastore_changes_without_credentials(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, password: str | None
) -> None:
    monkeypatch.delenv("GOBBY_TEST_FALKOR_HOST", raising=False)
    monkeypatch.delenv("GOBBY_TEST_FALKOR_PORT", raising=False)
    if password is None:
        monkeypatch.delenv("GOBBY_TEST_FALKOR_PASSWORD", raising=False)
    else:
        monkeypatch.setenv("GOBBY_TEST_FALKOR_PASSWORD", password)
    with patch.object(test_runtime_boundary, "_start_qdrant_key_proxy") as proxy:
        with pytest.raises(pytest.skip.Exception, match="GOBBY_TEST_FALKOR_PASSWORD is unset"):
            test_runtime_boundary.test_restore_replay_rejected(
                cast(test_runtime_boundary.BoundaryHarness, None),
                None,
                "unused",
                "unused",
                tmp_path,
            )
        proxy.assert_not_called()


def test_restore_uses_installer_when_credentials_resolve(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    monkeypatch.delenv("GOBBY_TEST_FALKOR_HOST", raising=False)
    monkeypatch.delenv("GOBBY_TEST_FALKOR_PORT", raising=False)
    monkeypatch.setenv("GOBBY_TEST_FALKOR_PASSWORD", "fixture-only-password")
    # The installer probe raises before the harness or database is accessed.
    boundary = cast(test_runtime_boundary.BoundaryHarness, None)
    with (
        patch.object(test_runtime_boundary, "_start_qdrant_key_proxy") as proxy,
        patch.object(test_runtime_boundary, "_install_direct_datastores") as install,
    ):
        proxy.return_value.url = "http://fixture.invalid"
        install.side_effect = RuntimeError("installer reached")
        with pytest.raises(RuntimeError, match="installer reached"):
            test_runtime_boundary.test_restore_replay_rejected(
                boundary, None, "unused", "unused", tmp_path
            )
        install.assert_called_once_with(boundary, qdrant_url="http://fixture.invalid")
        proxy.return_value.close.assert_called_once_with()
