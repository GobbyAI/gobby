"""Contracts for the agent wire family: its manifest, its loader and its scripted fake agents.

The family records the stdin and stdout lines between a real Python agent client and a scripted
fake agent at the client's process edge (see ``loader``). These checks pin the manifest, the
fixture validator, the normalizers and masks, and the fake agents' script walk. The per-session
coverage checks live beside the recorded sessions.
"""

from __future__ import annotations

import copy
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest

from tests.contracts.agent_wire import loader

pytestmark = pytest.mark.unit

REPO_ROOT = Path(__file__).resolve().parents[3]
FAKE_TIMEOUT_SECONDS = 20
CLIENT_ARGV = {
    "claude": ["--output-format", "stream-json", "--verbose", "--input-format", "stream-json"],
    "codex": ["app-server"],
    "grok": ["agent", "--no-leader", "--always-approve", "stdio"],
}


def _synthetic_fixture() -> dict[str, Any]:
    """A well-formed Codex session fixture built in the test, independent of any recording."""
    return {
        "session": "codex_initialize",
        "client": "codex",
        "argv": ["codex", "app-server"],
        "env": {"GOBBY_HOOKS_DISABLED": loader.ENV_MASK},
        "lines": [
            {
                "dir": "stdin",
                "json": {
                    "jsonrpc": "2.0",
                    "method": "initialize",
                    "id": 1,
                    "params": {"clientInfo": {"name": "gobby"}},
                },
            },
            {
                "dir": "stdout",
                "json": {"jsonrpc": "2.0", "id": "@stdin[0].id@", "result": {"userAgent": "fake"}},
            },
            {"dir": "stdin", "json": {"jsonrpc": "2.0", "method": "initialized", "params": {}}},
        ],
        "exit": 0,
    }


def _write_json(path: Path, document: object) -> Path:
    path.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")
    return path


def _stdin_text(lines: list[dict[str, Any]]) -> str:
    return "".join(json.dumps(line) + "\n" for line in lines)


def _run_fake(
    binary: str, args: list[str], tmp_path: Path, script: dict[str, Any] | None, stdin: str
) -> tuple[subprocess.CompletedProcess[str], Path]:
    """Run ``fakes/<binary>.py`` as its own process with the script and capture in ``tmp_path``."""
    capture = tmp_path / f"{binary}.capture.json"
    baseline = {
        key: value
        for key, value in os.environ.items()
        if key not in loader.CONTROL_ENV and key != "GOBBY_HOOKS_DISABLED"
    }
    baseline["PYTHONPATH"] = str(REPO_ROOT)
    env = dict(baseline)
    # The one key this run adds over the baseline, standing in for a client-added key.
    env["GOBBY_HOOKS_DISABLED"] = "1"
    env[loader.CAPTURE_ENV] = str(capture)
    env[loader.BASELINE_ENV] = str(_write_json(tmp_path / "baseline.json", baseline))
    if script is not None:
        env[loader.SCRIPT_ENV] = str(_write_json(tmp_path / f"{binary}.script.json", script))
    completed = subprocess.run(
        [sys.executable, str(loader.FAKES_DIR / f"{binary}.py"), *args],
        input=stdin,
        capture_output=True,
        text=True,
        env=env,
        cwd=tmp_path,
        timeout=FAKE_TIMEOUT_SECONDS,
        check=False,
    )
    return completed, capture


def _script_for(binary: str) -> dict[str, Any]:
    script = _synthetic_fixture()
    script["session"] = f"{binary}_synthetic"
    script["client"] = binary
    script["argv"] = [binary, *CLIENT_ARGV[binary]]
    return script


def test_manifest_names_the_family_and_one_fake_per_client() -> None:
    manifest = loader.load_manifest()
    assert manifest.family == loader.FAMILY, f"manifest family is {manifest.family!r}"
    assert sorted(manifest.clients) == sorted(loader.CLIENTS), (
        f"manifest clients are {sorted(manifest.clients)}, not {sorted(loader.CLIENTS)}"
    )
    for binary, entry in manifest.clients.items():
        assert entry.fake == loader.FAKES_DIR / f"{binary}.py", f"{binary} names {entry.fake}"
        assert entry.fake.is_file(), f"{binary}'s fake agent {entry.fake} is missing"


def test_manifest_problems_name_an_unknown_client_and_a_missing_session(tmp_path: Path) -> None:
    document = {
        "family": loader.FAMILY,
        "version": 1,
        "clients": {
            "claude": {"fake": "fakes/claude.py", "protocol": "claude-stream-json"},
            "droid": {"fake": "fakes/droid.py", "protocol": "droid-jsonrpc"},
        },
        "sessions": ["codex_absent"],
    }
    problems = loader.manifest_problems(document, tmp_path)
    assert any("droid" in line for line in problems), f"unknown client not named: {problems}"
    assert any("codex_absent" in line for line in problems), (
        f"missing session not named: {problems}"
    )


def test_fixture_problems_name_each_malformed_field() -> None:
    malformed = _synthetic_fixture()
    del malformed["exit"]
    malformed["argv"][0] = "/private/tmp/agent-wire/bin/codex"
    malformed["env"]["OPENAI_API_KEY"] = "sk-unmasked"
    malformed["lines"].append({"dir": "stderr", "json": {}})
    problems = loader.fixture_problems(malformed)
    for needle in ("exit", "argv", "OPENAI_API_KEY", "stderr"):
        assert any(needle in line for line in problems), f"{needle} not named in {problems}"
    assert loader.fixture_problems(_synthetic_fixture()) == []


def test_load_fixture_refuses_a_fixture_with_problems(tmp_path: Path) -> None:
    malformed = _synthetic_fixture()
    del malformed["lines"]
    path = _write_json(tmp_path / "codex_initialize.json", malformed)
    refusal: str | None = None
    try:
        loader.load_fixture(path)
    except loader.AgentWireError as error:
        refusal = str(error)
    assert refusal is not None, f"load_fixture accepted {path.name} with no lines"
    assert "lines" in refusal, f"the refusal does not name lines: {refusal}"


def test_normalize_argv_replaces_the_launcher_path_with_the_binary_name() -> None:
    argv = ["/private/tmp/agent-wire/bin/codex", "--profile", "x", "app-server", "-c", "a=b"]
    assert loader.normalize_argv(argv, "codex") == [
        "codex",
        "--profile",
        "x",
        "app-server",
        "-c",
        "a=b",
    ]


def test_added_env_masks_only_keys_the_client_added_or_changed() -> None:
    baseline = {"PATH": "/bin", "HOME": "/home/x", loader.SCRIPT_ENV: "/s.json"}
    child = {
        "PATH": "/bin",
        "HOME": "/tmp/home",
        "GOBBY_HOOKS_DISABLED": "1",
        loader.SCRIPT_ENV: "/s.json",
        loader.CAPTURE_ENV: "/c.json",
    }
    assert loader.added_env(baseline, child) == {
        "GOBBY_HOOKS_DISABLED": loader.ENV_MASK,
        "HOME": loader.ENV_MASK,
    }


def test_mask_credentials_replaces_the_codex_login_api_key() -> None:
    line = {
        "jsonrpc": "2.0",
        "method": "account/login/start",
        "id": 4,
        "params": {"type": "apiKey", "apiKey": "sk-live-not-for-the-wire"},
    }
    original = copy.deepcopy(line)
    masked = loader.mask_credentials(line)
    assert masked["params"]["apiKey"] == loader.CODEX_API_KEY_MASK, f"api key kept: {masked}"
    assert "sk-live-not-for-the-wire" not in json.dumps(masked)
    assert line == original, "mask_credentials changed its input"


def test_normalize_line_pins_the_claude_request_id_hex() -> None:
    line = {"type": "control_request", "request_id": "req_3_9f8e7d6c", "request": {}}
    normalized = loader.normalize_line(line)
    assert normalized["request_id"] == f"req_3_{loader.CLAUDE_REQUEST_HEX}", f"got {normalized}"
    assert line["request_id"] == "req_3_9f8e7d6c", "normalize_line changed its input"


def test_render_reply_echoes_values_from_received_stdin_lines() -> None:
    template = {
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": "@stdin[1].request_id@",
            "id": "@stdin[0].id@",
        },
    }
    received: list[dict[str, Any]] = [
        {"id": 7},
        {"type": "control_request", "request_id": "req_1_00ff00ff"},
    ]
    assert loader.render_reply(template, received) == {
        "type": "control_response",
        "response": {"subtype": "success", "request_id": "req_1_00ff00ff", "id": 7},
    }


def test_install_fakes_puts_each_client_binary_on_a_path_dir(tmp_path: Path) -> None:
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    launchers = loader.install_fakes(bin_dir)
    assert sorted(launchers) == sorted(loader.CLIENTS), f"installed {sorted(launchers)}"
    for binary in loader.CLIENTS:
        found = shutil.which(binary, path=str(bin_dir))
        assert found is not None, f"{binary} does not resolve on {bin_dir}"
        assert Path(found).parent == bin_dir, f"{binary} resolves to {found}"


def test_installed_launcher_finds_its_script_and_capture_beside_it(tmp_path: Path) -> None:
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    loader.install_fakes(bin_dir)
    baseline = {key: value for key, value in os.environ.items() if key not in loader.CONTROL_ENV}
    baseline["PATH"] = f"{bin_dir}{os.pathsep}{baseline.get('PATH', '')}"
    _write_json(bin_dir / loader.BASELINE_FILE, baseline)
    script = _script_for("codex")
    _write_json(bin_dir / "codex.script.json", script)
    stdin_lines = [line["json"] for line in script["lines"] if line["dir"] == "stdin"]
    # Resolved the way a client resolves a bare name, PATHEXT included on Windows.
    launcher = shutil.which("codex", path=str(bin_dir))
    assert launcher is not None, f"codex does not resolve on {bin_dir}"
    completed = subprocess.run(
        [launcher, *CLIENT_ARGV["codex"]],
        input=_stdin_text(stdin_lines),
        capture_output=True,
        text=True,
        env={**baseline, "GOBBY_HOOKS_DISABLED": "1"},
        cwd=tmp_path,
        timeout=FAKE_TIMEOUT_SECONDS,
        check=False,
    )
    assert completed.returncode == 0, f"codex exited {completed.returncode}: {completed.stderr}"
    recorded = json.loads((bin_dir / "codex.capture.json").read_text(encoding="utf-8"))
    assert recorded["argv"] == ["codex", *CLIENT_ARGV["codex"]]
    assert recorded["env"] == {"GOBBY_HOOKS_DISABLED": loader.ENV_MASK}
    assert recorded["complete"] is True
    assert [line["dir"] for line in recorded["lines"]] == ["stdin", "stdout", "stdin"]


@pytest.mark.parametrize("binary", loader.CLIENTS)
def test_fake_writes_scripted_stdout_and_captures_the_wire(binary: str, tmp_path: Path) -> None:
    script = _script_for(binary)
    stdin_lines = [line["json"] for line in script["lines"] if line["dir"] == "stdin"]
    completed, capture = _run_fake(
        binary, CLIENT_ARGV[binary], tmp_path, script, _stdin_text(stdin_lines)
    )
    written = [json.loads(text) for text in completed.stdout.splitlines()]
    assert written == [{"jsonrpc": "2.0", "id": 1, "result": {"userAgent": "fake"}}], (
        f"{binary} wrote {completed.stdout!r} (stderr {completed.stderr!r})"
    )
    assert completed.returncode == 0, f"{binary} exited {completed.returncode}"
    recorded = json.loads(capture.read_text(encoding="utf-8"))
    assert recorded["argv"] == [binary, *CLIENT_ARGV[binary]]
    assert recorded["env"] == {"GOBBY_HOOKS_DISABLED": loader.ENV_MASK}
    assert recorded["lines"] == [
        {"dir": "stdin", "json": stdin_lines[0]},
        {"dir": "stdout", "json": written[0]},
        {"dir": "stdin", "json": stdin_lines[1]},
    ]
    assert recorded["exit"] == 0
    assert recorded["complete"] is True


def test_fake_writes_its_capture_when_stdin_closes_early(tmp_path: Path) -> None:
    script = _script_for("codex")
    first = script["lines"][0]["json"]
    completed, capture = _run_fake(
        "codex", CLIENT_ARGV["codex"], tmp_path, script, _stdin_text([first])
    )
    assert capture.is_file(), f"no capture after an early EOF (stderr {completed.stderr!r})"
    recorded = json.loads(capture.read_text(encoding="utf-8"))
    assert recorded["complete"] is False
    assert recorded["exit"] == loader.EARLY_EOF_EXIT
    assert completed.returncode == loader.EARLY_EOF_EXIT
    assert [line["dir"] for line in recorded["lines"]] == ["stdin", "stdout"]


@pytest.mark.skipif(os.name == "nt", reason="a Windows terminate cannot be caught")
def test_fake_writes_its_capture_when_terminated_mid_script(tmp_path: Path) -> None:
    script = _script_for("codex")
    capture = tmp_path / "codex.capture.json"
    baseline = {key: value for key, value in os.environ.items() if key not in loader.CONTROL_ENV}
    baseline["PYTHONPATH"] = str(REPO_ROOT)
    env = {
        **baseline,
        loader.CAPTURE_ENV: str(capture),
        loader.BASELINE_ENV: str(_write_json(tmp_path / "baseline.json", baseline)),
        loader.SCRIPT_ENV: str(_write_json(tmp_path / "codex.script.json", script)),
    }
    # The Codex client's close sends SIGTERM while stdin is still open.
    with subprocess.Popen(
        [sys.executable, str(loader.FAKES_DIR / "codex.py"), *CLIENT_ARGV["codex"]],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
        cwd=tmp_path,
    ) as process:
        assert process.stdin is not None and process.stdout is not None
        process.stdin.write(_stdin_text([script["lines"][0]["json"]]))
        process.stdin.flush()
        reply = process.stdout.readline()
        process.terminate()
        returncode = process.wait(timeout=FAKE_TIMEOUT_SECONDS)
    assert json.loads(reply)["id"] == 1, f"codex replied {reply!r}"
    assert returncode == loader.TERMINATED_EXIT, f"codex exited {returncode}"
    recorded = json.loads(capture.read_text(encoding="utf-8"))
    assert recorded["complete"] is False
    assert recorded["exit"] == loader.TERMINATED_EXIT
    assert recorded["lines"][0] == script["lines"][0]


def test_claude_fake_answers_the_version_probe_without_a_capture(tmp_path: Path) -> None:
    completed, capture = _run_fake("claude", ["-v"], tmp_path, None, "")
    match = re.match(r"(\d+)\.(\d+)\.(\d+)", completed.stdout.strip())
    assert match is not None, f"-v printed {completed.stdout!r} (stderr {completed.stderr!r})"
    assert tuple(int(part) for part in match.groups()) >= (2, 0, 0)
    assert completed.returncode == 0
    assert not capture.exists(), "the version probe wrote a session capture"
