"""Record synthetic classifier outcomes without running the input programs."""

import json
import platform
from pathlib import Path

from gobby.hooks._inline_interpreter_classifier import _classify_inline_interpreter
from gobby.hooks._python_pipeline_classifier import _classify_python_pipeline_evidence
from gobby.hooks.shell_execution import shell_execution


def python_row(row_id: str, entry: str, source: str) -> dict[str, object]:
    argv = ["python3", "-c", source]
    classification, evidence = _classify_python_pipeline_evidence(argv)
    return {
        "id": row_id,
        "entry": entry,
        "input": {"argv": argv},
        "expected": {
            "classification": classification,
            "mutation": (
                {"targets": evidence.targets, "unverified": evidence.unverified}
                if evidence is not None
                else None
            ),
        },
    }


def node_row(row_id: str, arguments: list[str]) -> dict[str, object]:
    return {
        "id": row_id,
        "entry": "inline_node",
        "input": {"interpreter": "node", "arguments": arguments},
        "expected": {"classification": _classify_inline_interpreter("node", arguments)},
    }


def shell_row(row_id: str, argv: list[str]) -> dict[str, object]:
    result = shell_execution(argv)
    assert result is not None, row_id
    return {
        "id": row_id,
        "entry": "inline_shell_dispatch",
        "input": {"argv": argv},
        "expected": {
            "command": result.command,
            "script_file": result.script_file,
            "script_word": result.script_word,
        },
    }


def main() -> None:
    if platform.python_version() != "3.14.3":
        raise SystemExit("Run the recording with CPython 3.14.3")
    rows = [
        python_row("python-read-only", "python_pipeline_evidence", "print(1)"),
        python_row(
            "python-ordered-targets",
            "python_pipeline_evidence",
            "from pathlib import Path as P\nP('z.txt').touch()\nP('a.txt').touch()",
        ),
        python_row("python-unknown-target", "python_pipeline_evidence", "open(name, 'w')"),
        python_row("python-invalid-syntax", "python_syntax_policy", "print(1"),
        python_row("python-valid-control", "python_syntax_policy", "print(1)"),
        node_row("node-read-only", ["--eval=console.log('example')"]),
        node_row("node-mutation", ["-e", "require('fs').writeFileSync('sample.txt', 'x')"]),
        node_row("node-opaque", ["--eval"]),
        shell_row("shell-literal-body", ["sh", "-c", "printf example", "ignored-arg"]),
        shell_row("shell-missing-body", ["sh", "-c"]),
        shell_row("shell-stdin", ["sh", "-s", "ignored-arg"]),
        shell_row("shell-script-operand", ["sh", "sample.sh"]),
    ]
    payload = {"cpython_version": platform.python_version(), "rows": rows}
    Path(__file__).with_name("interpreters.json").write_text(
        json.dumps(payload, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
