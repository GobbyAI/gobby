"""Record CPython parse outcomes for the native Python-source corpus."""

import ast
import json
import platform
import resource
import signal
import subprocess
import sys
from pathlib import Path
from typing import Literal, TypedDict

type ParseMode = Literal["exec", "eval"]
type LeftDeepKind = Literal["binary_chain", "postfix_call_chain", "attribute_chain"]
NATIVE_DEPTH_BOUND = 6000
LEFT_DEEP_KINDS: tuple[LeftDeepKind, ...] = (
    "binary_chain",
    "postfix_call_chain",
    "attribute_chain",
)


class SourceBuilder(TypedDict):
    kind: Literal["unary_prefix", "wide_flat"] | LeftDeepKind
    count: int


def parse_row(row_id: str, mode: ParseMode, source: str | SourceBuilder) -> dict[str, object]:
    if isinstance(source, str):
        text = source
    else:
        count = source["count"]
        match source["kind"]:
            case "unary_prefix":
                text = "-" * count + "1"
            case "wide_flat":
                text = "value\n" * count
            case "binary_chain":
                text = "1" + "+1" * count
            case "postfix_call_chain":
                text = "f" + "()" * count
            case "attribute_chain":
                text = "a" + ".b" * count

    row: dict[str, object] = {"id": row_id, "mode": mode}
    row["source" if isinstance(source, str) else "builder"] = source
    feature_version = (sys.version_info.major, sys.version_info.minor)
    try:
        tree = ast.parse(text, mode=mode, feature_version=feature_version)
    except (SyntaxError, RecursionError, MemoryError) as error:
        row["result"] = type(error).__name__
        return row

    row["result"] = "accepted"
    if isinstance(tree, ast.Module):
        categories = [type(statement).__name__ for statement in tree.body]
        if isinstance(source, dict) and source["kind"] == "wide_flat":
            # Keep each category run in order, including the exact statement count.
            runs: list[tuple[str, int]] = []
            for category in categories:
                if runs and runs[-1][0] == category:
                    runs[-1] = (category, runs[-1][1] + 1)
                else:
                    runs.append((category, 1))
            row["category_runs"] = runs
        else:
            row["categories"] = categories
    elif isinstance(tree, ast.Expression):
        row["categories"] = [type(tree.body).__name__]
    else:
        raise TypeError("unexpected AST for the requested parse mode")
    return row


def grammar_rows() -> list[dict[str, object]]:
    unparenthesized_except = "try:\n    pass\nexcept ValueError, TypeError:\n    pass\n"
    return [
        parse_row("unparenthesized-except", "exec", unparenthesized_except),
        parse_row("t-string-module", "exec", 't"hello {name}"'),
        parse_row("t-string-expression", "eval", 't"hello {name}"'),
    ]


def depth_row(mode: ParseMode, count: int) -> dict[str, object]:
    return parse_row(f"unary-{mode}-{count}", mode, {"kind": "unary_prefix", "count": count})


def depth_rows(mode: ParseMode) -> list[dict[str, object]]:
    at_limit = depth_row(mode, NATIVE_DEPTH_BOUND)
    above_limit = depth_row(mode, NATIVE_DEPTH_BOUND + 1)
    rows = [at_limit, above_limit]
    if at_limit["result"] == "accepted":
        return rows

    # A longer unary prefix chain extends the same grammar path. Record the
    # two adjacent counts where this interpreter first refuses that path.
    accepted, refused = 0, NATIVE_DEPTH_BOUND
    while refused - accepted > 1:
        midpoint = (accepted + refused) // 2
        if depth_row(mode, midpoint)["result"] == "accepted":
            accepted = midpoint
        else:
            refused = midpoint
    rows.append(depth_row(mode, accepted))
    if refused != NATIVE_DEPTH_BOUND:
        rows.append(depth_row(mode, refused))
    return rows


def left_deep_rows(mode: ParseMode) -> list[dict[str, object]]:
    rows: list[dict[str, object]] = []
    for kind in LEFT_DEEP_KINDS:
        for count in (NATIVE_DEPTH_BOUND, NATIVE_DEPTH_BOUND + 1, 100_000):
            row_id = f"left-deep-{kind}-{mode}-{count}"
            builder: SourceBuilder = {"kind": kind, "count": count}
            # A parser process can terminate on a deep AST. Keep each result separate.
            probe = subprocess.run(
                [sys.executable, str(Path(__file__)), "--parse-probe"],
                input=json.dumps([row_id, mode, builder]),
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            if probe.returncode < 0:
                rows.append(
                    {
                        "id": row_id,
                        "mode": mode,
                        "builder": builder,
                        "result": signal.Signals(-probe.returncode).name,
                    }
                )
            else:
                probe.check_returncode()
                rows.append(json.loads(probe.stdout))
    return rows


def main() -> None:
    version = sys.version_info[:3]
    if platform.python_implementation() != "CPython" or version not in ((3, 14, 3), (3, 13, 12)):
        raise SystemExit("record_python_source.py requires CPython 3.14.3 or 3.13.12")
    if sys.argv[1:] == ["--parse-probe"]:
        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
        print(json.dumps(parse_row(*json.load(sys.stdin))))
        return

    rows = grammar_rows()
    if version == (3, 14, 3):
        rows.extend(
            [
                parse_row("ordinary-module", "exec", "value = 1\nprint(value)\n"),
                parse_row("ordinary-expression", "eval", "value + 1"),
                parse_row("eval-statement", "eval", "value = 1"),
                parse_row("invalid-module", "exec", "def (:"),
                parse_row("invalid-expression", "eval", "1 +"),
                parse_row("source-free-rejection", "eval", "private_source_marker"),
                parse_row("wide-flat-module", "exec", {"kind": "wide_flat", "count": 50_000}),
                *depth_rows("exec"),
                *depth_rows("eval"),
                *left_deep_rows("exec"),
                *left_deep_rows("eval"),
            ]
        )
    output = f"python_source_{version[0]}_{version[1]}.json"
    payload = {"cpython_version": platform.python_version(), "rows": rows}
    Path(__file__).with_name(output).write_text(
        json.dumps(payload, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
