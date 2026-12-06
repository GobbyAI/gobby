"""Shell lexing helpers shared by validation detection and rule conditions."""

from __future__ import annotations

import dataclasses
import json
import shlex
from pathlib import Path

import pytest

from gobby.config import shell_lexing
from gobby.config.shell_lexing import ParsedShellCommand, safe_split
from gobby.config.validation_detection import classify_validation_segments
from tests.config.generate_classifier_vectors import build_document, render

pytestmark = pytest.mark.unit

_CLASSIFIER_VECTORS = (
    Path(__file__).resolve().parents[2]
    / "crates"
    / "gruntime"
    / "tests"
    / "fixtures"
    / "classifier_vectors.json"
)


def test_redirection_before_newline_known_bad_pinned() -> None:
    """Python folds the command after `>` and a newline into the redirected segment.

    Python keeps this behavior, recorded known-bad, while the native classifier keeps
    `rm -rf x` as its own segment. This pins today's Python
    answer, and the native vector file's record of it.
    """
    command = "pytest >\nrm -rf x"

    parsed = shell_lexing.parse_shell_command(command)
    matches = classify_validation_segments(command)

    assert parsed == ParsedShellCommand(
        segments=(("pytest", "-rf", "x"),), operators=(), redirected=True
    )
    assert [match.normalized_argv for match in matches] == [("pytest", "-rf", "x")]
    assert [(match.segment_count, match.shell_operators) for match in matches] == [(1, ())]
    vectors = json.loads(_CLASSIFIER_VECTORS.read_text(encoding="utf-8"))
    pinned = [case for case in vectors["parse"] if case["input"] == command]
    assert [case["python_known_bad"] for case in pinned] == [True]
    assert pinned[0]["python_parsed"] == json.loads(json.dumps(dataclasses.asdict(parsed)))
    assert pinned[0]["parsed"]["segments"] == [["pytest"], ["rm", "-rf", "x"]]


def test_every_known_bad_row_records_live_python_answer() -> None:
    """Each known-bad row keeps Python's live answer beside a different native one."""
    vectors = json.loads(_CLASSIFIER_VECTORS.read_text(encoding="utf-8"))
    parse_rows = [case for case in vectors["parse"] if case.get("python_known_bad")]
    classify_rows = [case for case in vectors["classify"] if case.get("python_known_bad")]

    redirections_before_newline = [
        "pytest >\nrm -rf x",
        "pytest > \nrm -rf x",
        "pytest 2>\nrm x",
        "pytest >\n \nrm -rf x",
        "pytest >\n > out.log",
        "pytest > \n > out.log rm -rf x",
        ">\nrm pytest",
        "pytest '>'\nrm -rf x",
        "pytest \\>\nrm -rf x",
    ]
    assert [case["input"] for case in parse_rows] == redirections_before_newline
    assert [case["input"] for case in classify_rows] == redirections_before_newline
    for case in parse_rows:
        parsed = dataclasses.asdict(shell_lexing.parse_shell_command(case["input"]))
        assert case["python_parsed"] == json.loads(json.dumps(parsed)), case["input"]
        assert case["parsed"] != case["python_parsed"], case["input"]
    for case in classify_rows:
        matches = [
            dataclasses.asdict(match) for match in classify_validation_segments(case["input"])
        ]
        assert case["python_matches"] == json.loads(json.dumps(matches)), case["input"]
        assert case["matches"] != case["python_matches"], case["input"]


def test_vector_file_matches_live_python() -> None:
    """The native tests replay exactly what the generator builds from today's Python."""
    recorded = json.loads(_CLASSIFIER_VECTORS.read_text(encoding="utf-8"))

    assert recorded == json.loads(render(build_document()))


@pytest.mark.parametrize("quote", ['"', "'"])
@pytest.mark.parametrize("flag", ["-m", "-F"])
def test_fake_heredoc_in_multiline_quoted_argument_preserves_later_commands(
    quote: str, flag: str
) -> None:
    parsed = shell_lexing.parse_shell_command(
        f"git commit {flag} {quote}x\n<<EOF {quote}\ntouch pwned\nEOF"
    )

    assert parsed.segments == (
        ("git", "commit", flag, "x\n<<EOF "),
        ("touch", "pwned"),
        ("EOF",),
    )


def test_safe_split_caches_tokens_and_returns_fresh_lists(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls: list[str] = []
    real_split = shlex.split

    def counting_split(value: str) -> list[str]:
        calls.append(value)
        return list(real_split(value))

    monkeypatch.setattr(shlex, "split", counting_split)
    shell_lexing.clear_split_cache()
    command = "uv run pytest tests/one.py -q"

    first = safe_split(command)
    second = safe_split(command)

    assert first == ["uv", "run", "pytest", "tests/one.py", "-q"]
    assert second == first
    assert second is not first
    assert calls == [command]
    first.append("mutated")
    assert safe_split(command) == ["uv", "run", "pytest", "tests/one.py", "-q"]
    assert calls == [command]
    assert safe_split("echo 'unbalanced") == ["echo", "'unbalanced"]


@pytest.mark.parametrize(
    ("message", "expanded"),
    [
        ('"$(touch unrelated.txt)"', True),
        ('"`touch unrelated.txt`"', True),
        ('"$\\\n(touch unrelated.txt)"', True),
        ('"$((1 + $(printf 0)))"', True),
        ('"${MESSAGE:-$(touch unrelated.txt)}"', True),
        ('"$MESSAGE"', True),
        ("'$(literal)'", False),
        ("'`literal`'", False),
        (r'"\$(literal)"', False),
        (r'"\`literal\`"', False),
        (r'"\\$(printf 0)"', True),
        ("'quoted'\"$(printf 0)\"", True),
    ],
)
def test_shell_expansion_metadata_preserves_quote_context(message: str, expanded: bool) -> None:
    parsed = shell_lexing.parse_shell_command(f"git commit -m {message}")

    assert parsed.expanded is expanded
    assert len(parsed.segments) == 1


@pytest.mark.parametrize(
    ("message", "commented"),
    [("#'\ntouch unrelated.txt\n'", True), ("'#literal'", False), (r"\#literal", False)],
)
def test_shell_comment_metadata_preserves_quote_context(message: str, commented: bool) -> None:
    parsed = shell_lexing.parse_shell_command(f"git commit -m {message}")

    assert parsed.commented is commented
