"""Live CLI coverage of the per-case checkout fixture."""

import json
from datetime import datetime
from pathlib import Path
from unittest.mock import Mock

import pytest

from gobby.storage import project_checkouts, projects
from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts import recorder_v3, recorder_v3_case, recorder_v3_cli, recorder_v3_cli_fixtures
from tests.contracts import recorder_v3_seeds as seeds
from tests.contracts.cli_send_policy import CHECKOUT_MARKER_MTIME
from tests.contracts.recorder_v3_cli import CliSandboxError
from tests.contracts.recorder_v3_seeds import SeededCase, apply_file_seed
from tests.contracts.test_recorder_v3_cli_fixtures import (
    _case,
    _daemon,
    _project,
    _run_database,
    _sandbox,
    _script,
)


@pytest.mark.unit
def test_a_checkout_cwd_without_a_seeded_checkout_is_refused(tmp_path: Path) -> None:
    sandbox = _sandbox(tmp_path)
    case = _case("cli_probe_unseeded_checkout", cwd="checkout")
    with pytest.raises(CliSandboxError, match="cli_probe_unseeded_checkout.*no seeded checkout"):
        recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=_project(tmp_path))


@pytest.mark.unit
def test_a_real_cli_reads_the_recorder_seed_from_its_checkout(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = _case("cli_probe_seeded_checkout", cwd="checkout")
    case["ledger_key"] = "CLI gobby skills validate"
    case["invocation"]["argv"] = ["skills", "validate", "@root:cwd@/fixture/SKILL.md"]
    case["seed"] = [
        {
            "file": {
                "path": "fixture/SKILL.md",
                "text": "---\nname: fixture\ndescription: Inspect the orchard.\n---\nCheck the trees.\n",
                "mtime": "2026-01-01T00:00:00Z",
            }
        }
    ]
    checkout = tmp_path / "seeded-checkout"
    apply_file_seed("file", case["seed"][0]["file"], checkout=checkout)
    gdaemon = _script(tmp_path, "gdaemon", "#!/bin/sh\nexit 1\n")
    monkeypatch.setattr(recorder_v3_cli, "checkout_gdaemon", lambda: gdaemon)
    prepared = recorder_v3_case.Prepared(sent=case, seeded=SeededCase(checkout=checkout))
    monkeypatch.setattr(recorder_v3_case, "prepare_case", lambda *args, **kwargs: prepared)
    try:
        observed, _ = recorder_v3._run_case(
            _run_database(),
            _daemon(tmp_path, _project(tmp_path)),
            case,
            operator={},
            scratch=tmp_path,
        )
    except CliSandboxError as error:
        pytest.fail(f"the seeded checkout was refused: {error}")
    assert observed.response["exit"] == 0, observed.response
    assert "Valid: fixture" in observed.response["stdout"], observed.response


@pytest.mark.unit
def test_the_recorder_pins_the_checkout_marker_bytes_and_mtime(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    spec = json.loads(recorder_v3_cli_fixtures.FIXTURES_FILE.read_text(encoding="utf-8"))
    probe = spec["checkout"]["marker_probe"]
    case = _case(probe["case_name"], cwd="checkout")
    case["seed"] = [{"project": {"policy": probe["policy"]}}]
    monkeypatch.setattr(seeds, "_ensure_machine", Mock())
    monkeypatch.setattr(seeds, "_machine", lambda: "21000000-0000-4000-8000-000000000002")
    monkeypatch.setattr(projects, "LocalProjectManager", Mock())
    monkeypatch.setattr(project_checkouts, "LocalProjectCheckoutManager", Mock())
    seeded = seeds._apply_case_seeds(
        case, database=Mock(spec=PostgresHubDatabase), run_root=tmp_path, run_token="", histories={}
    )
    assert seeded.checkout is not None
    marker = seeded.checkout / ".gobby/project.json"
    assert marker.read_bytes() == probe["text"].encode("utf-8")
    expected = datetime.fromisoformat(CHECKOUT_MARKER_MTIME).timestamp()
    assert marker.stat().st_mtime == expected
