"""Record shell directory and write-scope facts from synthetic commands."""

import json
import platform
from pathlib import Path
from unittest.mock import patch

from gobby.hooks import _normalization_canonical as canonical
from gobby.hooks._normalization_cwd import UNRESOLVED_DIRECTORY

START_CWD = "/rule-n2-demo/repo"


def known_cwd(cwd: str | None) -> str | None:
    return None if cwd == UNRESOLVED_DIRECTORY else cwd


def record(row_id: str, command: str) -> dict[str, object]:
    with patch.object(
        canonical, "_classify_shell_segment", wraps=canonical._classify_shell_segment
    ) as segments:
        metadata = canonical._normalize_shell_tool_metadata(command, cwd=START_CWD)
        writes = [
            {
                "redirect_cwd": known_cwd(call.args[2]),
                "invocation_cwd": known_cwd(call.kwargs["invocation_cwd"]),
            }
            for call in segments.call_args_list
            if call.args[1][:1] == ["touch"]
        ]
    return {
        "id": row_id,
        "input": {"command": command, "cwd": START_CWD},
        "expected": {
            "write_paths": metadata["canonical_write_file_paths"],
            "scope_unknown": metadata.get("_canonical_repo_mutation_scope_unknown", False),
            "write_segments": writes,
        },
    }


def main() -> None:
    if platform.python_version() != "3.14.3":
        raise SystemExit("Run the recording with CPython 3.14.3")
    payload = {
        "cpython_version": platform.python_version(),
        "proved": [
            record(
                "relative-cd-and-subshell-isolation",
                "cd nested && touch first.txt && (cd child && touch second.txt) && touch third.txt",
            ),
            record(
                "branches-preserve-directory",
                "if true; then printf left; else printf right; fi; touch branch.txt",
            ),
            record(
                "invocation-dir-does-not-move-parent-redirect",
                "env -C nearby touch file.txt > log.txt; touch after.txt",
            ),
        ],
        "unknown_then_reset": [
            record(
                "divergent-branches-then-literal-reset",
                "if true; then cd /rule-n2-demo/left; else cd /rule-n2-demo/right; "
                "fi; touch pending.txt; cd /rule-n2-demo/repo && touch proved.txt",
            ),
            record(
                "unresolved-invocation-dir-then-literal-reset",
                'env -C "$PLACE" touch pending.txt > log.txt; '
                "cd /rule-n2-demo/repo && touch proved.txt",
            ),
        ],
    }
    Path(__file__).with_name("cwd.json").write_text(
        json.dumps(payload, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
