#!/usr/bin/env python3
"""Name a package's harness-free test binaries to the tests that launch them.

A nextest setup script. It builds only the named test targets, once, with
``cargo test --no-run --message-format json``, and appends ``VAR=<executable>``
to ``$NEXTEST_ENV`` for each ``VAR=<target>`` pair, so the tests the script's
filter selects read each binary's path from ``VAR``. A variable already set in
the environment is kept and its target is not looked up, so an explicit path
overrides the build.

    nextest_test_binaries.py --package gobby-core --features acp-client,fake-child \
        GOBBY_TEST_CHILD_FIXTURE=child_tree_fixture
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path


def test_executables(stdout: str) -> dict[str, str]:
    """Map each test target cargo built to its executable, from cargo's JSON messages."""
    executables: dict[str, str] = {}
    for line in stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") != "compiler-artifact":
            continue
        target = message.get("target") or {}
        executable = message.get("executable")
        if "test" in target.get("kind", []) and isinstance(executable, str):
            executables[str(target["name"])] = executable
    return executables


def main() -> int:
    parser = argparse.ArgumentParser(description="Name test binaries to nextest tests.")
    parser.add_argument("--package", required=True)
    parser.add_argument("--features", default="")
    parser.add_argument("pairs", nargs="+", metavar="VAR=TARGET")
    args = parser.parse_args()

    wanted: dict[str, str] = {}
    for pair in args.pairs:
        variable, separator, target = pair.partition("=")
        if not separator or not variable or not target:
            parser.error(f"expected VAR=TARGET, got {pair!r}")
        if variable not in os.environ:
            wanted[variable] = target
    env_file = os.environ.get("NEXTEST_ENV")
    if env_file is None:
        print("NEXTEST_ENV is unset: run this as a nextest setup script", file=sys.stderr)
        return 2
    if not wanted:
        return 0

    command = ["cargo", "test", "--locked", "-p", args.package, "--no-run"]
    command += ["--message-format", "json-render-diagnostics"]
    if args.features:
        command += ["--features", args.features]
    for target in sorted(set(wanted.values())):
        command += ["--test", target]
    build = subprocess.run(command, stdout=subprocess.PIPE, text=True, check=False)
    if build.returncode != 0:
        print(f"building {args.package}'s test targets failed", file=sys.stderr)
        return build.returncode

    executables = test_executables(build.stdout)
    missing = sorted(target for target in wanted.values() if target not in executables)
    if missing:
        print(f"no test executable was built for: {', '.join(missing)}", file=sys.stderr)
        return 1
    with Path(env_file).open("a", encoding="utf-8") as out:
        for variable, target in wanted.items():
            out.write(f"{variable}={executables[target]}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
