"""Both CLI sandboxes give the CLI the same sealed bootstrap keys.

``gobby pack --dry-run`` lists the files home and the PostgreSQL backup rows only when the
bootstrap names ``files_home`` and ``database_url``, so a sandbox whose bootstrap names fewer
keys prints a different listing. The shared ``cli_sealed_bootstrap.json`` pins each key every
sealed bootstrap names and its aliased value. The Python sandbox holds its bootstrap to that
file when it writes it, so the key set cannot drift from the file. The Rust sealed observer's
bootstrap names the same keys (``http_replay/cli_observe/bootstrap_tests.rs``).
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

import pytest
import yaml

from tests.contracts import recorder_v3_cli
from tests.contracts.recorder_v3_cli import CliSandbox, CliSandboxError
from tests.contracts.test_recorder_v3_cli_fixtures import _sandbox

SEALED_BOOTSTRAP_FILE = Path(__file__).with_name("cli_sealed_bootstrap.json")


def _sealed_bootstrap() -> dict[str, str]:
    data = json.loads(SEALED_BOOTSTRAP_FILE.read_text(encoding="utf-8"))
    assert isinstance(data, dict) and data, f"{SEALED_BOOTSTRAP_FILE} names no bootstrap key"
    return {str(key): str(value) for key, value in data.items()}


def _aliased(value: Any, sandbox: CliSandbox) -> str:
    """``value`` as the shared file spells it: the run database URL, the daemon port and the
    sealed home become their placeholders, so no run's URL is ever printed."""
    text = str(value)
    if text == sandbox.database_url:
        return "@run:database_url@"
    if text == str(urlsplit(sandbox.daemon_url).port):
        return "@port:daemon@"
    return text.replace(str(sandbox.home), "@root:home@")


def _bootstrap(sandbox: CliSandbox) -> dict[str, Any]:
    data = yaml.safe_load((sandbox.home / "bootstrap.yaml").read_text(encoding="utf-8"))
    assert isinstance(data, dict), "the sealed bootstrap is not a mapping"
    return data


def _drifted(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, entries: dict[str, str]) -> None:
    """Point the sandbox at a shared file that differs from the real one by ``entries``."""
    drifted = tmp_path / "drifted-sealed-bootstrap.json"
    drifted.write_text(json.dumps({**_sealed_bootstrap(), **entries}), encoding="utf-8")
    monkeypatch.setattr(recorder_v3_cli, "SEALED_BOOTSTRAP_FILE", drifted)


@pytest.mark.unit
def test_a_shared_bootstrap_key_the_sandbox_does_not_write_refuses_the_sandbox(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    expected = _sealed_bootstrap()
    sandbox = _sandbox(tmp_path / "shared")
    bootstrap = _bootstrap(sandbox)
    named = {key: _aliased(bootstrap[key], sandbox) for key in expected if key in bootstrap}
    assert named == expected, "the Python sandbox bootstrap does not name the shared keys"
    assert (sandbox.home / "files").is_dir(), "the sealed files home is not a directory"
    _drifted(tmp_path, monkeypatch, {"unshared_bootstrap_key": "unshared"})
    with pytest.raises(CliSandboxError, match="unshared_bootstrap_key"):
        _sandbox(tmp_path / "drifted")


@pytest.mark.unit
def test_a_shared_bootstrap_value_the_sandbox_does_not_write_refuses_the_sandbox(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _drifted(tmp_path, monkeypatch, {"files_home": "@root:home@/elsewhere"})
    with pytest.raises(CliSandboxError, match="files_home"):
        _sandbox(tmp_path / "drifted")
