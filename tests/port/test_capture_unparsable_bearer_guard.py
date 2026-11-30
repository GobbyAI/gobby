"""The unparsable-bearer capture script refuses any DATABASE_URL but the isolated test hub.

The guard runs before the script opens a database, so a refused URL is never dialed.
"""

from __future__ import annotations

import importlib.util
from pathlib import Path
from types import ModuleType

import pytest

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "port" / "capture_unparsable_bearer.py"
TEST_HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test"


def _load() -> ModuleType:
    spec = importlib.util.spec_from_file_location("capture_unparsable_bearer", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@pytest.mark.parametrize(
    ("url", "env"),
    [
        # Both substrings the old check looked for, on a host that is not loopback.
        ("postgresql://gobby_test:gobby_test@10.0.0.5:60892/gobby_test", {}),
        # The test hub's user and port, another database.
        ("postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby", {}),
        # A query key that moves the connection off the URL's host.
        (TEST_HUB + "?hostaddr=10.0.0.5", {}),
        # An environment redirect libpq would follow.
        (TEST_HUB, {"PGSERVICE": "live"}),
    ],
)
def test_a_url_that_is_not_the_test_hub_is_refused_before_any_connection(
    url: str,
    env: dict[str, str],
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    module = _load()
    for name in ("PGHOSTADDR", "PGSERVICE", "PGSERVICEFILE", "GOBBY_HUB_REHEARSAL_PROFILE"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("DATABASE_URL", url)
    for name, value in env.items():
        monkeypatch.setenv(name, value)
    opened: list[str] = []

    class Hub:
        def __init__(self, dsn: str) -> None:
            opened.append(dsn)

        def open(self) -> None:
            opened.append("open")

    monkeypatch.setattr(module, "PostgresHubDatabase", Hub)
    output = tmp_path / "out.json"

    assert module.main(output) == 2
    assert opened == []
    assert not output.exists()
    assert "isolated test hub" in capsys.readouterr().err
