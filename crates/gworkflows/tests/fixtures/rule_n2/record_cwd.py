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


def touch_segments(command: str) -> tuple[dict[str, object], list[tuple[int, dict]]]:
    """The shell metadata and each ``touch`` segment's depth and directories."""
    with patch.object(
        canonical, "_classify_shell_segment", wraps=canonical._classify_shell_segment
    ) as segments:
        metadata = canonical._normalize_shell_tool_metadata(command, cwd=START_CWD)
        writes = [
            (
                call.kwargs.get("depth", 0),
                {
                    "redirect_cwd": known_cwd(call.args[2]),
                    "invocation_cwd": known_cwd(call.kwargs["invocation_cwd"]),
                },
            )
            for call in segments.call_args_list
            if call.args[1][:1] == ["touch"]
        ]
    return metadata, writes


def record(row_id: str, command: str) -> dict[str, object]:
    metadata, writes = touch_segments(command)
    return {
        "id": row_id,
        "input": {"command": command, "cwd": START_CWD},
        "expected": {
            "write_paths": metadata["canonical_write_file_paths"],
            "scope_unknown": metadata.get("_canonical_repo_mutation_scope_unknown", False),
            "write_segments": [write for _, write in writes],
        },
    }


def record_top_level(row_id: str, command: str) -> dict[str, object]:
    """The directory facts of the segments the top-level shell runs itself.

    A subshell re-enters the normalizer one level deeper; its segments are left out.
    """
    _, writes = touch_segments(command)
    return {
        "id": row_id,
        "input": {"command": command, "cwd": START_CWD},
        "expected": {"write_segments": [write for depth, write in writes if depth == 0]},
    }


PROVED = [
    (
        "relative-cd-and-subshell-isolation",
        "cd nested && touch first.txt && (cd child && touch second.txt) && touch third.txt",
    ),
    (
        "branches-preserve-directory",
        "if true; then printf left; else printf right; fi; touch branch.txt",
    ),
    (
        "invocation-dir-does-not-move-parent-redirect",
        "env -C nearby touch file.txt > log.txt; touch after.txt",
    ),
]
UNKNOWN_THEN_RESET = [
    (
        "divergent-branches-then-literal-reset",
        "if true; then cd /rule-n2-demo/left; else cd /rule-n2-demo/right; "
        "fi; touch pending.txt; cd /rule-n2-demo/repo && touch proved.txt",
    ),
    (
        "unresolved-invocation-dir-then-literal-reset",
        'env -C "$PLACE" touch pending.txt > log.txt; cd /rule-n2-demo/repo && touch proved.txt',
    ),
]


def main() -> None:
    if platform.python_version() != "3.14.3":
        raise SystemExit("Run the recording with CPython 3.14.3")
    payload = {
        "cpython_version": platform.python_version(),
        "proved": [record(*case) for case in PROVED],
        "unknown_then_reset": [record(*case) for case in UNKNOWN_THEN_RESET],
        "top_level": [record_top_level(*case) for case in [*PROVED, *UNKNOWN_THEN_RESET]],
    }
    Path(__file__).with_name("cwd.json").write_text(
        json.dumps(payload, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
