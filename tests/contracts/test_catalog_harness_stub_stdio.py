"""A stub reply that holds a stdio dialogue: it reads each JSON line and answers it in order."""

from __future__ import annotations

import subprocess
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import recorder_v3_isolation
from tests.contracts.catalog import daemon_cases
from tests.contracts.catalog.fakes.stubs import (
    STDIO_ID,
    UNSCRIPTED_EXIT,
    StdioStep,
    StubExecutable,
    StubReply,
    stdio_steps,
)
from tests.contracts.catalog.harness_startup import harness_startup_problem
from tests.contracts.recorder_v3_isolation import PATH_BIN_NAME

pytestmark = pytest.mark.unit

STEPS: list[dict[str, Any]] = [
    {
        "match": {"method": "synthetic.open"},
        "id": "id",
        "write": [{"id": STDIO_ID, "result": {"ok": True}}, {"method": "synthetic.note"}],
    },
    {"match": {"method": "synthetic.skip"}, "write": []},
    {
        "match": {"type": "synthetic_ask"},
        "id": "request_id",
        "write": [{"response": {"request_id": STDIO_ID}}],
    },
]


def _stub(steps: list[dict[str, Any]] = STEPS) -> StubExecutable:
    return StubExecutable(
        name="synthstdio",
        replies=(
            StubReply(argv=("--version",), stdout="synthstdio 1.0.0\n"),
            StubReply(argv=None, stdio=stdio_steps(steps)),
        ),
    )


def _run(
    tmp_path: Path, stdin: str, argv: tuple[str, ...] = ()
) -> subprocess.CompletedProcess[str]:
    run_root = tmp_path / "run"
    (run_root / ".gobby-home").mkdir(parents=True, exist_ok=True)
    (written,) = recorder_v3_isolation.install_stub_executables(run_root, [_stub()])
    return subprocess.run(
        [str(written), *argv],
        input=stdin,
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )


@pytest.mark.parametrize(
    ("open_line", "echoed"),
    [
        ('{"method": "synthetic.open", "id": 7, "params": {"id": "nested"}}', "7"),
        ('{"method":"synthetic.open","id":"9f0c-synthetic","params":{}}', '"9f0c-synthetic"'),
    ],
)
def test_a_stdio_reply_answers_each_line_in_order_and_echoes_its_id(
    tmp_path: Path, open_line: str, echoed: str
) -> None:
    lines = [
        open_line,
        '{"method": "synthetic.skip"}',
        '{"type": "synthetic_ask", "request_id": "req_1_ab12", "request": {}}',
        '{"method": "synthetic.after"}',
    ]
    answer = _run(tmp_path, "".join(f"{line}\n" for line in lines))
    assert (answer.returncode, answer.stderr) == (0, ""), f"the dialogue failed: {answer}"
    assert answer.stdout.splitlines() == [
        f'{{"id":{echoed},"result":{{"ok":true}}}}',
        '{"method":"synthetic.note"}',
        '{"response":{"request_id":"req_1_ab12"}}',
    ], f"the dialogue answered {answer.stdout!r}"


def test_a_stdio_reply_keeps_its_argv_replies(tmp_path: Path) -> None:
    answer = _run(tmp_path, "", argv=("--version",))
    assert (answer.returncode, answer.stdout) == (0, "synthstdio 1.0.0\n"), f"{answer}"


def test_an_unscripted_line_ends_the_dialogue(tmp_path: Path) -> None:
    answer = _run(tmp_path, '{"method": "synthetic.open", "id": 1}\n{"method": "synthetic.x"}\n')
    assert answer.returncode == UNSCRIPTED_EXIT, f"an unscripted line was accepted: {answer}"
    assert answer.stdout == '{"id":1,"result":{"ok":true}}\n{"method":"synthetic.note"}\n'
    assert "unscripted stdin at stdio step 2" in answer.stderr, answer.stderr


def test_stdin_closing_before_a_step_ends_the_dialogue(tmp_path: Path) -> None:
    answer = _run(tmp_path, "")
    assert answer.returncode == UNSCRIPTED_EXIT, f"an early close was accepted: {answer}"
    assert "stdin closed before stdio step 1" in answer.stderr, answer.stderr


def test_a_line_without_the_step_id_ends_the_dialogue(tmp_path: Path) -> None:
    answer = _run(tmp_path, '{"method": "synthetic.open"}\n')
    assert answer.returncode == UNSCRIPTED_EXIT, f"a line with no id was answered: {answer}"
    assert "no id at stdio step 1" in answer.stderr, answer.stderr


def test_a_harness_startup_writes_a_stdio_stub(tmp_path: Path) -> None:
    run_root = tmp_path / "run"
    (run_root / ".gobby-home").mkdir(parents=True)
    startup = {"stubs": [{"name": "synthstdio", "replies": [{"argv": None, "stdio": STEPS}]}]}
    with daemon_cases.harness_startup(startup, run_root) as (_applied, started):
        assert started.stub_names == ("synthstdio",), f"stub names: {started.stub_names}"
    answer = subprocess.run(
        [str(run_root / PATH_BIN_NAME / "synthstdio")],
        input='{"method": "synthetic.open", "id": 3}\n',
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    assert answer.stdout.startswith('{"id":3,'), f"the written stub did not answer: {answer}"


def test_stdio_steps_keep_the_manifest_order() -> None:
    steps = stdio_steps(STEPS)
    assert steps[0] == StdioStep(
        match=(("method", "synthetic.open"),),
        id_key="id",
        writes=(f'{{"id":"{STDIO_ID}","result":{{"ok":true}}}}', '{"method":"synthetic.note"}'),
    )
    assert [step.id_key for step in steps] == ["id", None, "request_id"]


def _reply_problem(stdio: Any) -> str | None:
    return harness_startup_problem(
        {"stubs": [{"name": "synthstdio", "replies": [{"argv": None, "stdio": stdio}]}]}
    )


@pytest.mark.parametrize(
    ("stdio", "expected"),
    [
        ({}, "stdio is a non-empty list"),
        ([], "stdio is a non-empty list"),
        ([{"write": []}], "names a non-empty match"),
        ([{"match": {"method": 1}, "write": []}], "matches string keys to string values"),
        ([{"match": {"method": "x"}}], "writes a list of JSON objects"),
        ([{"match": {"method": "x"}, "write": ["text"]}], "writes a list of JSON objects"),
        ([{"match": {"method": "x"}, "write": [], "echo": "id"}], "unknown keys"),
        ([{"match": {"method": "x"}, "id": "", "write": []}], "id is a non-empty string"),
        ([{"match": {"method": "x"}, "write": [{"id": STDIO_ID}]}], "writes the id but names none"),
    ],
)
def test_a_malformed_stdio_reply_is_refused(stdio: Any, expected: str) -> None:
    problem = _reply_problem(stdio)
    assert problem is not None and expected in problem, f"{stdio!r}: {problem}"


def test_a_well_formed_stdio_reply_is_accepted() -> None:
    assert _reply_problem(STEPS) is None
