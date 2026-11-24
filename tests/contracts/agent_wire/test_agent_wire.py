"""Contracts for the agent wire family: its manifest, its loader and its scripted fake agents.

The family records the stdin and stdout lines between a real Python agent client and a scripted
fake agent at the client's process edge (see ``loader``). These checks pin the manifest, the
fixture validator, the normalizers and masks, and the fake agents' script walk.

The coverage checks pin the recorded sessions: ``REQUIRED_SESSIONS`` names every session fixture
the manifest must list, and the checks below read each fixture's wire lines for the protocol
surfaces it must carry:

- ACP (``grok``): the ``initialize`` handshake at protocol version 1, a reply to each of the eight
  agent-to-client methods, ``-32601`` for an unknown method, the filesystem refusals of
  ``tests/adapters/test_acp_filesystem.py``, the terminal cases of
  ``tests/adapters/test_acp_client_requests.py`` (the secret absent from the terminal child, the
  output cut on a character boundary, the relative cwd refused, no execution after a pre-tool
  block) and the handshake-time pre-tool bypass, whose in-process vector is ``BYPASS_VECTOR``.
- Claude SDK (``claude``): ``initialize``, the SDK's ``interrupt``, ``set_permission_mode`` and
  ``set_model`` control requests, and its answers to the CLI's ``can_use_tool``,
  ``hook_callback`` and ``mcp_message`` control requests.
- Codex app-server (``codex``): ``initialize`` and ``initialized``, a thread and a turn, the API
  key login with its key masked, and a server request with and without a registered handler.

Every fixture and the vector pass the credential scan and the bundled-name scan and hold no
run-volatile value, and the replay of each session reproduces its recorded wire.
"""

from __future__ import annotations

import copy
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import pilot_family, rules_corpus
from tests.contracts.agent_wire import loader, sessions
from tests.contracts.comms import credential_scan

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


def _controlled_env(tmp_path: Path, bin_dir: Path | None = None) -> dict[str, str]:
    """The fake's whole environment for one test run, independent of the ambient environment.

    It holds PATH (``bin_dir`` first when given), a run HOME, ``LC_ALL=C`` (so Python's C-locale
    coercion adds no ``LC_CTYPE``), the checkout on PYTHONPATH and the keys Windows needs to
    start a process. No inherited value reaches the baseline file.
    """
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    path = os.defpath if bin_dir is None else f"{bin_dir}{os.pathsep}{os.defpath}"
    env = {key: os.environ[key] for key in sessions.KEPT_ENV if key in os.environ}
    env.update({"PATH": path, "HOME": str(home), "LC_ALL": "C", "PYTHONPATH": str(REPO_ROOT)})
    return env


def _run_fake(
    binary: str, args: list[str], tmp_path: Path, script: dict[str, Any] | None, stdin: str
) -> tuple[subprocess.CompletedProcess[str], Path]:
    """Run ``fakes/<binary>.py`` as its own process with the script and capture in ``tmp_path``."""
    capture = tmp_path / f"{binary}.capture.json"
    baseline = _controlled_env(tmp_path)
    env = dict(baseline)
    # The one key this run adds over the baseline, standing in for a client-added key.
    env["GOBBY_HOOKS_DISABLED"] = "1"
    env[loader.CAPTURE_ENV] = str(capture)
    env[loader.BASELINE_ENV] = str(loader.write_baseline(tmp_path / "baseline.json", baseline))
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
    assert loader.added_env(loader.baseline_digests(baseline), child) == {
        "GOBBY_HOOKS_DISABLED": loader.ENV_MASK,
        "HOME": loader.ENV_MASK,
    }


def test_baseline_file_holds_key_names_and_value_digests_only(tmp_path: Path) -> None:
    inherited = {"PATH": "/opt/wire/bin", "INHERITED_TOKEN": "inherited-secret-value"}
    path = loader.write_baseline(tmp_path / loader.BASELINE_FILE, inherited)
    text = path.read_text(encoding="utf-8")
    leaked = [key for key, value in inherited.items() if value in text]
    assert leaked == [], f"the baseline file holds the values of {leaked}"
    written = json.loads(text)
    assert sorted(written) == sorted(inherited), f"the baseline names {sorted(written)}"
    assert loader.load_baseline(path) == written
    child = {**inherited, "PATH": "/usr/bin", "GOBBY_HOOKS_DISABLED": "1"}
    assert loader.added_env(written, child) == {
        "GOBBY_HOOKS_DISABLED": loader.ENV_MASK,
        "PATH": loader.ENV_MASK,
    }


def test_load_baseline_refuses_raw_values_without_naming_them(tmp_path: Path) -> None:
    path = _write_json(tmp_path / loader.BASELINE_FILE, {"INHERITED_TOKEN": "raw-inherited-value"})
    refusal: str | None = None
    try:
        loader.load_baseline(path)
    except loader.AgentWireError as error:
        refusal = str(error)
    assert refusal is not None, "load_baseline accepted a baseline of raw values"
    assert "raw-inherited-value" not in refusal, "the refusal repeats the raw value"


def test_loader_credential_shapes_cover_the_credential_scan() -> None:
    loader_shapes = {name: pattern.pattern for name, pattern in loader.CREDENTIAL_SHAPES}
    missing = [
        name
        for name, pattern in credential_scan.SHAPES
        if loader_shapes.get(name) != pattern.pattern
    ]
    assert missing == [], f"the fake does not mask the credential scan shapes {missing}"


# Each argv carries one credential at the given index; none may survive into a fixture.
CREDENTIAL_ARGVS = (
    (["codex", "--api-key", "argv-flag-secret", "app-server"], 2),
    (["codex", "--api-key=argv-inline-secret", "app-server"], 1),
    (["codex", "-c", "model_providers.wire.api_key=argv-config-secret", "app-server"], 2),
    (["codex", "-c", 'model_providers.wire.api_key="argv-double-secret"', "app-server"], 2),
    (["codex", "-c", "model_providers.wire.api_key='argv-single-secret'", "app-server"], 2),
    (["codex", "--profile", "sk-argvShapedSecret0001", "app-server"], 2),
    (["claude", "--mcp-config", '{"apiKey": "argv-json-secret"}'], 2),
)


@pytest.mark.parametrize(("argv", "index"), CREDENTIAL_ARGVS)
def test_fixture_problems_refuse_a_credential_in_argv(argv: list[str], index: int) -> None:
    fixture = _synthetic_fixture()
    fixture["client"] = argv[0]
    fixture["argv"] = argv
    problems = loader.fixture_problems(fixture)
    assert any(f"argv[{index}]" in line for line in problems), f"not refused: {problems}"
    assert not any(argv[index] in line for line in problems), "a problem repeats the credential"
    masked = loader.mask_argv(argv)
    assert argv[index] not in json.dumps(masked), f"mask_argv kept the credential: {masked}"
    assert loader.mask_argv(masked) == masked, f"mask_argv is not idempotent on {masked}"
    fixture["argv"] = masked
    assert loader.fixture_problems(fixture) == []


def test_mask_credentials_masks_an_unparsed_line() -> None:
    raw = 'not json {"apiKey": "sk-unparsedSecret0001", "token": 1'
    masked = loader.mask_credentials({loader.UNPARSED_KEY: raw})
    text = masked[loader.UNPARSED_KEY]
    assert "sk-unparsedSecret0001" not in text, f"the unparsed line kept its credential: {text}"
    assert text.startswith("not json "), f"the unparsed text was replaced whole: {text}"
    fixture = _synthetic_fixture()
    fixture["lines"][0] = {"dir": "stdin", "json": {loader.UNPARSED_KEY: raw}}
    problems = loader.fixture_problems(fixture)
    assert any("lines[0]" in line for line in problems), f"not refused: {problems}"


# A quoted assignment keeps its quotes, and only the quoted value is masked.
QUOTED_ASSIGNMENTS = (
    ('api_key="wire-double secret"', f'api_key="{loader.CREDENTIAL_MASK}"'),
    ("api_key='wire-single secret'", f"api_key='{loader.CREDENTIAL_MASK}'"),
    (r'password="wire \"escaped\" secret"', f'password="{loader.CREDENTIAL_MASK}"'),
    (r"api_key=\"wire-json-secret\"", rf"api_key=\"{loader.CREDENTIAL_MASK}\""),
    ('api_key="wire-unterminated-secret', f"api_key={loader.CREDENTIAL_MASK}"),
)


@pytest.mark.parametrize(("raw", "expected"), QUOTED_ASSIGNMENTS)
def test_mask_text_masks_a_quoted_credential_assignment(raw: str, expected: str) -> None:
    text = f"config {raw} done"
    assert loader.mask_text(text) == f"config {expected} done"
    assert loader.mask_text(loader.mask_text(text)) == loader.mask_text(text)
    fixture = _synthetic_fixture()
    fixture["lines"][0] = {"dir": "stdin", "json": {loader.UNPARSED_KEY: text}}
    problems = loader.fixture_problems(fixture)
    assert any("lines[0]" in line for line in problems), f"not refused: {problems}"
    assert not any("secret" in line for line in problems), "a problem repeats the credential"
    fixture["lines"][0]["json"] = loader.mask_credentials(fixture["lines"][0]["json"])
    assert loader.fixture_problems(fixture) == []


def test_mask_argv_keeps_the_quotes_of_a_quoted_config_override() -> None:
    argv = ["codex", "-c", 'model_providers.wire.api_key="quoted-secret"', "app-server"]
    assert loader.mask_argv(argv) == [
        "codex",
        "-c",
        f'model_providers.wire.api_key="{loader.CREDENTIAL_MASK}"',
        "app-server",
    ]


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
    baseline = _controlled_env(tmp_path, bin_dir)
    loader.write_baseline(bin_dir / loader.BASELINE_FILE, baseline)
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


def test_fake_masks_credentials_in_its_argv(tmp_path: Path) -> None:
    args = [
        "--api-key",
        "argv-flag-secret",
        "-c",
        "model_providers.wire.api_key=argv-config-secret",
        "app-server",
    ]
    script = _script_for("codex")
    stdin_lines = [line["json"] for line in script["lines"] if line["dir"] == "stdin"]
    completed, capture = _run_fake("codex", args, tmp_path, script, _stdin_text(stdin_lines))
    assert completed.returncode == 0, f"codex exited {completed.returncode}: {completed.stderr}"
    text = capture.read_text(encoding="utf-8")
    assert "argv-flag-secret" not in text and "argv-config-secret" not in text
    assert json.loads(text)["argv"] == [
        "codex",
        "--api-key",
        loader.CREDENTIAL_MASK,
        "-c",
        f"model_providers.wire.api_key={loader.CREDENTIAL_MASK}",
        "app-server",
    ]


def test_fake_masks_credentials_in_an_unparsed_stdin_line(tmp_path: Path) -> None:
    script = _script_for("codex")
    # The reply names its id, so the walk finishes although the first line is not JSON.
    script["lines"][1]["json"]["id"] = 1
    unparsed = 'login {"apiKey": "unparsed-login-secret"} key=sk-unparsedShape0001'
    stdin = unparsed + "\n" + _stdin_text([script["lines"][2]["json"]])
    completed, capture = _run_fake("codex", CLIENT_ARGV["codex"], tmp_path, script, stdin)
    assert completed.returncode == 0, f"codex exited {completed.returncode}: {completed.stderr}"
    text = capture.read_text(encoding="utf-8")
    assert "unparsed-login-secret" not in text and "sk-unparsedShape0001" not in text
    first = json.loads(text)["lines"][0]
    assert first == {
        "dir": "stdin",
        "json": {
            loader.UNPARSED_KEY: (
                f'login {{"apiKey": "{loader.CREDENTIAL_MASK}"}} key={loader.CREDENTIAL_MASK}'
            )
        },
    }, f"the unparsed line was recorded as {first}"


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
    baseline = _controlled_env(tmp_path)
    env = {
        **baseline,
        loader.CAPTURE_ENV: str(capture),
        loader.BASELINE_ENV: str(loader.write_baseline(tmp_path / "baseline.json", baseline)),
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


# --- Session coverage -------------------------------------------------------------------------

# Every session fixture the manifest lists, with the client it records, in manifest order.
REQUIRED_SESSIONS: dict[str, str] = {
    "grok_handshake_prompt": "grok",
    "grok_fs_read_write": "grok",
    "grok_terminal_lifecycle": "grok",
    "grok_request_permission": "grok",
    "grok_unknown_client_method": "grok",
    "grok_fs_refuses_nested_git_path": "grok",
    "grok_fs_refuses_root_inside_git_dir": "grok",
    "grok_fs_refuses_outside_root": "grok",
    "grok_terminal_env_allowlist": "grok",
    "grok_terminal_output_character_boundary": "grok",
    "grok_terminal_refuses_relative_cwd": "grok",
    "grok_terminal_pre_tool_block": "grok",
    "grok_handshake_pre_tool_bypass": "grok",
    "claude_initialize_prompt": "claude",
    "claude_can_use_tool": "claude",
    "claude_hook_callback": "claude",
    "claude_mcp_message": "claude",
    "claude_interrupt": "claude",
    "claude_set_permission_mode": "claude",
    "claude_set_model": "claude",
    "codex_thread_turn": "codex",
    "codex_account_login": "codex",
    "codex_server_request_approval": "codex",
    "codex_unhandled_server_request": "codex",
}

# The env keys each client adds for its agent, and the argv tokens its launch always carries.
CLIENT_ENV_KEYS: dict[str, tuple[str, ...]] = {
    "grok": ("GOBBY_HOOKS_DISABLED", "GOBBY_ACP_CHILD"),
    "codex": ("GOBBY_HOOKS_DISABLED",),
    "claude": ("CLAUDE_CODE_ENTRYPOINT",),
}
CLIENT_ARGV_TOKENS: dict[str, tuple[str, ...]] = {
    "grok": ("agent", "--no-leader", "--always-approve", "stdio"),
    "codex": ("app-server",),
    "claude": ("--output-format", "stream-json", "--input-format"),
}

ACP_HANDSHAKE_SESSION = "grok_handshake_prompt"
ACP_CLIENT_CAPABILITIES = {"terminal": True, "fs": {"readTextFile": True, "writeTextFile": True}}
# The method the unknown-method session's agent sends; the client serves no such method.
UNKNOWN_ACP_METHOD = "agent_wire/unknown_method"
# The reason the recorder's pre-tool callback denies with (as test_acp_client_requests.py does).
PRE_TOOL_DENY_REASON = "no shell"
# The terminal env case: the recorder sets this key in the client's environment, and the
# terminal command prints the child's environment key names, one per line.
TERMINAL_ENV_SESSION = "grok_terminal_env_allowlist"
TERMINAL_SECRET_KEY = "SECRET_TOKEN"
TERMINAL_CHILD_KEYS = ("PATH", "GOBBY_HOOKS_DISABLED", "GOBBY_ACP_CHILD_TOOL")

BYPASS_SESSION = "grok_handshake_pre_tool_bypass"
# The in-process vector of the ACP handshake-time pre-tool bypass, a known Python defect
# recorded as observed: no daemon surface reaches it deterministically.
# It sits under ``vectors/`` so the manifest's fixture check never reads it as a session. Shape:
# ``vector``; ``known_bad`` (true); ``session`` (the paired wire session); ``pre_tool_decision``
# (what the recorder's callback answers); ``calls``, one per client call, each with ``phase``
# (``handshake`` or ``prompt``), ``call`` (the client method), ``agent_request`` (the agent's
# request served during it), ``pre_tool_calls`` (how often the callback ran), ``reply`` (the
# client's JSON-RPC reply) and ``file_written`` (whether the requested file exists afterwards).
BYPASS_VECTOR = loader.AGENT_WIRE_DIR / "vectors" / "acp_handshake_pre_tool_bypass.json"

CLAUDE_PROMPT_SESSION = "claude_initialize_prompt"
# Control requests the SDK sends the CLI, and the session that records each.
CLAUDE_SDK_CONTROLS = {
    "interrupt": "claude_interrupt",
    "set_permission_mode": "claude_set_permission_mode",
    "set_model": "claude_set_model",
}
# Control requests the CLI sends the SDK, and the session that records each.
CLAUDE_CLI_CONTROLS = {
    "can_use_tool": "claude_can_use_tool",
    "hook_callback": "claude_hook_callback",
    "mcp_message": "claude_mcp_message",
}

CODEX_THREAD_SESSION = "codex_thread_turn"
CODEX_LOGIN_SESSION = "codex_account_login"
# The server request each session's agent sends: one the recorder registers a handler for, and
# one that no handler serves.
CODEX_APPROVAL_METHOD = "item/commandExecution/requestApproval"
CODEX_UNHANDLED_METHOD = "agent_wire/unhandled_request"

# Run-volatile shapes no fixture may hold once normalized.
VOLATILE_PATTERNS = (
    ("terminal id", re.compile(r"term_[0-9a-f]{32}")),
    ("unpinned Claude request id", re.compile(r"req_\d+_[0-9a-f]{8}")),
    ("uuid", re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}")),
    ("OpenAI-style key", re.compile(r"\bsk-[A-Za-z0-9_-]{8,}")),
)


@dataclass(frozen=True)
class AcpResult:
    """An agent request whose every occurrence in ``session`` the client answers with a result."""

    session: str
    method: str
    keys: tuple[str, ...] = ()
    subset: Mapping[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class AcpError:
    """An agent request whose every occurrence in ``session`` the client refuses."""

    session: str
    method: str
    code: int
    text: str


ACP_RESULTS = (
    AcpResult("grok_fs_read_write", "fs/read_text_file", keys=("content",)),
    AcpResult("grok_fs_read_write", "fs/write_text_file"),
    AcpResult("grok_terminal_lifecycle", "terminal/create", keys=("terminalId",)),
    AcpResult("grok_terminal_lifecycle", "terminal/output", keys=("output", "truncated")),
    AcpResult("grok_terminal_lifecycle", "terminal/wait_for_exit", keys=("exitCode", "signal")),
    AcpResult("grok_terminal_lifecycle", "terminal/kill"),
    AcpResult("grok_terminal_lifecycle", "terminal/release"),
    AcpResult(
        "grok_request_permission",
        "session/request_permission",
        subset={"outcome": {"outcome": "selected"}},
    ),
    AcpResult(
        "grok_terminal_output_character_boundary",
        "terminal/output",
        subset={"output": "omega\n", "truncated": True},
    ),
)
ACP_ERRORS = (
    AcpError(
        "grok_unknown_client_method", UNKNOWN_ACP_METHOD, -32601, "Unknown client request method"
    ),
    AcpError(
        "grok_fs_refuses_nested_git_path",
        "fs/read_text_file",
        -32602,
        "access to .git paths is not allowed",
    ),
    AcpError(
        "grok_fs_refuses_root_inside_git_dir",
        "fs/read_text_file",
        -32602,
        "access to .git paths is not allowed",
    ),
    AcpError(
        "grok_fs_refuses_outside_root",
        "fs/read_text_file",
        -32602,
        "path is outside the ACP session root",
    ),
    AcpError(
        "grok_terminal_refuses_relative_cwd",
        "terminal/create",
        -32602,
        "cwd must be an absolute path",
    ),
    AcpError("grok_terminal_pre_tool_block", "terminal/create", -32000, PRE_TOOL_DENY_REASON),
)


def replay_session(fixture: Mapping[str, Any], bin_dir: Path) -> dict[str, Any]:
    """Drive ``fixture``'s real Python client against the fakes installed in ``bin_dir``.

    Returns the fake's capture without ``complete`` and ``session``: ``argv``, ``env``,
    ``lines`` and ``exit``.
    """
    capture = sessions.replay(fixture, bin_dir).capture
    return {key: capture[key] for key in ("argv", "env", "lines", "exit")}


def _session(name: str) -> dict[str, Any]:
    """The fixture of a required session; the assertion names a session the manifest lacks."""
    sessions = loader.load_manifest().sessions
    assert name in sessions, (
        f"session {name} is not in the agent wire manifest ({len(sessions)} sessions listed)"
    )
    return loader.load_fixture(loader.AGENT_WIRE_DIR / f"{name}.json")


def _messages(fixture: Mapping[str, Any], direction: str) -> list[dict[str, Any]]:
    return [line["json"] for line in fixture["lines"] if line["dir"] == direction]


def _other(direction: str) -> str:
    return "stdout" if direction == "stdin" else "stdin"


def _rpc_exchanges(
    fixture: Mapping[str, Any], direction: str, method: str
) -> list[tuple[dict[str, Any], dict[str, Any] | None]]:
    """Each JSON-RPC request for ``method`` sent on ``direction``, with the reply to its id."""
    replies = [m for m in _messages(fixture, _other(direction)) if "method" not in m]
    return [
        (request, next((reply for reply in replies if reply.get("id") == request["id"]), None))
        for request in _messages(fixture, direction)
        if request.get("method") == method and "id" in request
    ]


def _control_exchanges(
    fixture: Mapping[str, Any], direction: str, subtype: str
) -> list[tuple[dict[str, Any], dict[str, Any] | None]]:
    """Each Claude control request of ``subtype`` sent on ``direction``, with its response."""
    responses = [
        m for m in _messages(fixture, _other(direction)) if m.get("type") == "control_response"
    ]
    return [
        (
            request,
            next(
                (
                    response
                    for response in responses
                    if response.get("response", {}).get("request_id") == request["request_id"]
                ),
                None,
            ),
        )
        for request in _messages(fixture, direction)
        if request.get("type") == "control_request"
        and request.get("request", {}).get("subtype") == subtype
    ]


def _contains(subset: Any, value: Any) -> bool:
    if isinstance(subset, Mapping):
        return isinstance(value, Mapping) and all(
            key in value and _contains(item, value[key]) for key, item in subset.items()
        )
    return bool(subset == value)


def _result_matches(reply: Mapping[str, Any] | None, case: AcpResult) -> bool:
    if reply is None or "result" not in reply or "error" in reply:
        return False
    result = reply["result"]
    if not case.keys and not case.subset:
        return True
    return (
        isinstance(result, Mapping)
        and all(key in result for key in case.keys)
        and _contains(case.subset, result)
    )


def _error_matches(reply: Mapping[str, Any] | None, case: AcpError) -> bool:
    error = reply.get("error") if reply is not None else None
    return (
        isinstance(error, Mapping)
        and error.get("code") == case.code
        and case.text in str(error.get("message", ""))
    )


def _scanned_paths() -> list[Path]:
    fixtures = [loader.AGENT_WIRE_DIR / f"{name}.json" for name in REQUIRED_SESSIONS]
    return [*fixtures, BYPASS_VECTOR]


def _missing(paths: list[Path]) -> list[str]:
    return [
        path.relative_to(loader.AGENT_WIRE_DIR).as_posix() for path in paths if not path.is_file()
    ]


def test_manifest_lists_every_required_session() -> None:
    sessions = list(loader.load_manifest().sessions)
    assert sessions == list(REQUIRED_SESSIONS), (
        f"the manifest lists {sessions}, not the {len(REQUIRED_SESSIONS)} required sessions"
    )


@pytest.mark.parametrize("name", REQUIRED_SESSIONS)
def test_session_launches_its_client_with_the_client_env_and_argv(name: str) -> None:
    fixture = _session(name)
    client = REQUIRED_SESSIONS[name]
    assert fixture["client"] == client, f"{name} records client {fixture['client']!r}"
    missing_env = [key for key in CLIENT_ENV_KEYS[client] if key not in fixture["env"]]
    assert missing_env == [], f"{name} env lacks {missing_env}: {sorted(fixture['env'])}"
    missing_argv = [token for token in CLIENT_ARGV_TOKENS[client] if token not in fixture["argv"]]
    assert missing_argv == [], f"{name} argv lacks {missing_argv}: {fixture['argv']}"


@pytest.mark.parametrize("name", REQUIRED_SESSIONS)
def test_replay_reproduces_the_recorded_wire(name: str, tmp_path: Path) -> None:
    fixture = _session(name)
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    loader.install_fakes(bin_dir)
    expected = {key: fixture[key] for key in ("argv", "env", "lines", "exit")}
    assert replay_session(fixture, bin_dir) == expected, f"the replay of {name} differs"


def test_acp_handshake_negotiates_protocol_version_one() -> None:
    fixture = _session(ACP_HANDSHAKE_SESSION)
    methods = [m["method"] for m in _messages(fixture, "stdin") if "id" in m and "method" in m]
    assert methods == ["initialize", "authenticate", "session/new", "session/prompt"], (
        f"the handshake session sends {methods}"
    )
    [(initialize, reply)] = _rpc_exchanges(fixture, "stdin", "initialize")
    assert initialize["params"]["protocolVersion"] == 1, f"initialize sent {initialize}"
    assert initialize["params"]["clientCapabilities"] == ACP_CLIENT_CAPABILITIES
    assert reply is not None and reply["result"]["protocolVersion"] == 1, f"agent replied {reply}"
    [(authenticate, _)] = _rpc_exchanges(fixture, "stdin", "authenticate")
    assert authenticate["params"] == {"methodId": "cached_token"}, f"sent {authenticate}"


@pytest.mark.parametrize("case", ACP_RESULTS, ids=lambda case: f"{case.session}-{case.method}")
def test_acp_client_answers_the_agent_request(case: AcpResult) -> None:
    exchanges = _rpc_exchanges(_session(case.session), "stdout", case.method)
    assert exchanges, f"{case.session} records no agent {case.method} request"
    unmatched = [reply for _, reply in exchanges if not _result_matches(reply, case)]
    assert unmatched == [], f"{case.session} {case.method} replies do not match {case}: {unmatched}"


@pytest.mark.parametrize("case", ACP_ERRORS, ids=lambda case: case.session)
def test_acp_client_refuses_the_agent_request(case: AcpError) -> None:
    exchanges = _rpc_exchanges(_session(case.session), "stdout", case.method)
    assert exchanges, f"{case.session} records no agent {case.method} request"
    unmatched = [reply for _, reply in exchanges if not _error_matches(reply, case)]
    assert unmatched == [], f"{case.session} {case.method} replies are not {case}: {unmatched}"


def test_acp_sessions_cover_the_eight_client_methods_and_an_unknown_one() -> None:
    covered = {case.method for case in ACP_RESULTS} | {case.method for case in ACP_ERRORS}
    served = {
        "fs/read_text_file",
        "fs/write_text_file",
        "terminal/create",
        "terminal/output",
        "terminal/wait_for_exit",
        "terminal/kill",
        "terminal/release",
        "session/request_permission",
    }
    assert served | {UNKNOWN_ACP_METHOD} <= covered, f"uncovered: {served - covered}"
    recorded = {
        message["method"]
        for name, client in REQUIRED_SESSIONS.items()
        if client == "grok" and name in loader.load_manifest().sessions
        for message in _messages(_session(name), "stdout")
        if "method" in message and "id" in message
    }
    assert served | {UNKNOWN_ACP_METHOD} <= recorded, (
        f"no recorded session carries agent requests {sorted(served - recorded)}"
    )


def test_acp_terminal_child_env_holds_only_the_allowlist() -> None:
    fixture = _session(TERMINAL_ENV_SESSION)
    [(_, reply)] = _rpc_exchanges(fixture, "stdout", "terminal/output")
    assert reply is not None and "result" in reply, f"terminal/output replied {reply}"
    names = set(reply["result"]["output"].split())
    assert TERMINAL_SECRET_KEY not in names, f"the terminal child saw {TERMINAL_SECRET_KEY}"
    missing = [key for key in TERMINAL_CHILD_KEYS if key not in names]
    assert missing == [], f"the terminal child env lacks {missing}: {sorted(names)}"


def test_acp_pre_tool_block_starts_no_terminal() -> None:
    fixture = _session("grok_terminal_pre_tool_block")
    later = [
        message["method"]
        for message in _messages(fixture, "stdout")
        if str(message.get("method", "")).startswith("terminal/")
        and message["method"] != "terminal/create"
    ]
    assert later == [], f"the blocked session goes on to {later}"


def test_acp_handshake_bypass_session_writes_before_the_prompt() -> None:
    fixture = _session(BYPASS_SESSION)
    order = [
        line["json"].get("method")
        for line in fixture["lines"]
        if line["json"].get("method") in ("fs/write_text_file", "session/prompt")
    ]
    assert order[:2] == ["fs/write_text_file", "session/prompt"], (
        f"the bypass session orders its write and prompt as {order}"
    )
    [handshake, prompt] = _rpc_exchanges(fixture, "stdout", "fs/write_text_file")
    assert handshake[1] is not None and "result" in handshake[1], f"handshake {handshake}"
    blocked = AcpError(BYPASS_SESSION, "fs/write_text_file", -32000, PRE_TOOL_DENY_REASON)
    assert _error_matches(prompt[1], blocked), f"the prompt-time write was answered {prompt[1]}"


def test_acp_handshake_pre_tool_bypass_vector_records_the_ungated_write() -> None:
    assert BYPASS_VECTOR.is_file(), f"the bypass vector {_missing([BYPASS_VECTOR])} is missing"
    vector = json.loads(BYPASS_VECTOR.read_text(encoding="utf-8"))
    assert vector["session"] == BYPASS_SESSION and vector["known_bad"] is True, f"{vector}"
    assert vector["pre_tool_decision"]["decision"] == "deny", f"{vector['pre_tool_decision']}"
    phases = {call["phase"]: call for call in vector["calls"]}
    assert sorted(phases) == ["handshake", "prompt"], f"vector phases are {sorted(phases)}"
    handshake, prompt = phases["handshake"], phases["prompt"]
    assert (handshake["pre_tool_calls"], handshake["file_written"]) == (0, True), f"{handshake}"
    assert "result" in handshake["reply"], f"the handshake write was refused: {handshake}"
    assert (prompt["pre_tool_calls"], prompt["file_written"]) == (1, False), f"{prompt}"
    assert prompt["reply"]["error"]["code"] == -32000, f"the prompt write was {prompt['reply']}"


@pytest.mark.parametrize("name", [n for n, c in REQUIRED_SESSIONS.items() if c == "claude"])
def test_claude_session_opens_with_an_answered_initialize(name: str) -> None:
    fixture = _session(name)
    first = _messages(fixture, "stdin")[0]
    assert first.get("request", {}).get("subtype") == "initialize", f"{name} opens with {first}"
    [(_, response)] = _control_exchanges(fixture, "stdin", "initialize")
    assert response is not None and response["response"]["subtype"] == "success", (
        f"{name} initialize was answered {response}"
    )


def test_claude_prompt_session_carries_a_user_turn_and_a_result() -> None:
    fixture = _session(CLAUDE_PROMPT_SESSION)
    sent = [m.get("type") for m in _messages(fixture, "stdin")]
    received = [m.get("type") for m in _messages(fixture, "stdout")]
    assert "user" in sent, f"the SDK sent {sent}"
    assert received[-1:] == ["result"], f"the CLI wrote {received}"


@pytest.mark.parametrize("subtype", CLAUDE_SDK_CONTROLS)
def test_claude_sdk_control_request_is_answered(subtype: str) -> None:
    fixture = _session(CLAUDE_SDK_CONTROLS[subtype])
    exchanges = _control_exchanges(fixture, "stdin", subtype)
    assert exchanges, f"{CLAUDE_SDK_CONTROLS[subtype]} records no {subtype} control request"
    answers = [response and response["response"]["subtype"] for _, response in exchanges]
    assert answers == ["success"] * len(exchanges), f"{subtype} was answered {answers}"


@pytest.mark.parametrize("subtype", CLAUDE_CLI_CONTROLS)
def test_claude_sdk_answers_the_cli_control_request(subtype: str) -> None:
    fixture = _session(CLAUDE_CLI_CONTROLS[subtype])
    exchanges = _control_exchanges(fixture, "stdout", subtype)
    assert exchanges, f"{CLAUDE_CLI_CONTROLS[subtype]} records no CLI {subtype} control request"
    unanswered = [request for request, response in exchanges if response is None]
    assert unanswered == [], f"the SDK left {subtype} requests unanswered: {unanswered}"


def test_codex_session_initializes_and_runs_a_thread_and_a_turn() -> None:
    fixture = _session(CODEX_THREAD_SESSION)
    sent = [m.get("method") for m in _messages(fixture, "stdin")]
    assert sent[:2] == ["initialize", "initialized"], f"the client opens with {sent[:2]}"
    for method in ("initialize", "thread/start", "turn/start"):
        exchanges = _rpc_exchanges(fixture, "stdin", method)
        assert [reply is not None and "result" in reply for _, reply in exchanges] == [True], (
            f"{method} exchanges: {exchanges}"
        )


def test_codex_login_masks_the_api_key() -> None:
    fixture = _session(CODEX_LOGIN_SESSION)
    [(login, reply)] = _rpc_exchanges(fixture, "stdin", "account/login/start")
    assert login["params"] == {"type": "apiKey", "apiKey": loader.CODEX_API_KEY_MASK}, f"{login}"
    assert reply is not None and "result" in reply, f"the login was answered {reply}"
    status = _rpc_exchanges(fixture, "stdin", "account/status")
    assert [reply is not None and "result" in reply for _, reply in status] == [True], f"{status}"


@pytest.mark.parametrize(
    ("name", "method", "answer"),
    [
        # The recorder's registered handler accepts; its answer is the reply's whole result.
        (
            "codex_server_request_approval",
            CODEX_APPROVAL_METHOD,
            {"result": {"decision": "accept"}},
        ),
        ("codex_unhandled_server_request", CODEX_UNHANDLED_METHOD, {"error": {"code": -32601}}),
    ],
)
def test_codex_client_answers_the_server_request(
    name: str, method: str, answer: Mapping[str, Any]
) -> None:
    exchanges = _rpc_exchanges(_session(name), "stdout", method)
    assert exchanges, f"{name} records no server {method} request"
    unanswered = [request for request, reply in exchanges if reply is None]
    assert unanswered == [], f"{name} has no client answer to {unanswered}"
    unmatched = [reply for _, reply in exchanges if not _contains(answer, reply)]
    assert unmatched == [], f"{name} answered {method} with {unmatched}, not {answer}"
    if "result" in answer:
        results = [reply["result"] for _, reply in exchanges if reply is not None]
        assert results == [answer["result"]] * len(exchanges), f"{name} results {results}"


def test_every_fixture_passes_the_credential_scan() -> None:
    paths = _scanned_paths()
    assert _missing(paths) == [], f"unrecorded fixtures: {_missing(paths)}"
    findings = [
        f"{path.name}: {shape}"
        for path in paths
        for shape in credential_scan.find_credential_shapes(path.read_text(encoding="utf-8"))
    ]
    assert findings == [], f"credential shapes on the wire: {findings}"


def test_every_fixture_names_no_bundled_definition() -> None:
    paths = _scanned_paths()
    assert _missing(paths) == [], f"unrecorded fixtures: {_missing(paths)}"
    findings = rules_corpus.find_bundled_name_mentions_in_texts(
        ((path.name, path.read_text(encoding="utf-8")) for path in paths),
        sorted(pilot_family.bundled_definition_names()),
    )
    assert findings == [], f"fixtures name bundled definitions: {findings}"


def test_every_fixture_holds_no_run_volatile_values() -> None:
    paths = _scanned_paths()
    assert _missing(paths) == [], f"unrecorded fixtures: {_missing(paths)}"
    findings = [
        f"{path.name}: {label}"
        for path in paths
        for label in _volatile_labels(path.read_text(encoding="utf-8"))
    ]
    assert findings == [], f"run-volatile values in fixtures: {findings}"


def _volatile_labels(text: str) -> list[str]:
    """The label of each run-volatile value ``text`` holds; a label never carries the value."""
    literals = {
        "repository root": str(REPO_ROOT),
        "home directory": str(Path.home()),
        "temporary directory": tempfile.gettempdir(),
        "interpreter path": sys.executable,
    }
    found = [label for label, literal in literals.items() if literal in text]
    return found + [label for label, pattern in VOLATILE_PATTERNS if pattern.search(text)]


RECORD_ENV = "GOBBY_RECORD_AGENT_WIRE"


@pytest.mark.skipif(os.environ.get(RECORD_ENV) != "1", reason=f"set {RECORD_ENV}=1 to re-record")
def test_record_agent_wire(tmp_path: Path) -> None:
    """Record every session twice, in manifest order and reversed, and write identical results.

    Each session's fixture is its script, so a recording fills its stdin lines with what the
    client sent; the bypass vector is written from the same run as its session.
    """
    names = list(loader.load_manifest().sessions)
    first = sessions.record(names, tmp_path / "first")
    second = sessions.record(list(reversed(names)), tmp_path / "second")
    differing = sorted(path for path in first if first[path] != second.get(path))
    assert differing == [] and sorted(first) == sorted(second), (
        f"two recordings differ in {differing}"
    )
    sessions.write_documents(first, loader.AGENT_WIRE_DIR)
