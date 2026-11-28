"""Live CLI coverage of the per-case checkout fixture."""

from pathlib import Path

import pytest

from tests.contracts import recorder_v3, recorder_v3_case, recorder_v3_cli, recorder_v3_cli_fixtures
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
