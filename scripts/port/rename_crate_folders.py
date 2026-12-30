"""Name every crate folder after its crate, and gobby-terminals gobby-terminal-host (#27638).

    python3 -I scripts/port/rename_crate_folders.py apply <checkout>
    python3 -I scripts/port/rename_crate_folders.py check <checkout> --base <commit before apply>

`apply` works on whatever clean tip it is given: it takes the folder names from the crate
manifests, applies the reviewed edits of rename_crate_folders_edits.py, rewrites every path
form, moves the folders, formats and stages. It commits nothing. A reviewed edit that no longer
matches stops the run before anything changes, so drift on a newer tip is seen, never skipped.

`check` fails on any remaining old path, a changed program name, a Cargo.lock change beyond the
renamed crate, or a lost file.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tomllib
from pathlib import Path

RENAMED_CRATES = {"gobby-terminals": "gobby-terminal-host"}
THIS_TOOL = ("scripts/port/rename_crate_folders.py", "scripts/port/rename_crate_folders_edits.py")
# Records of what was true when they were written, and captured text that tests compare verbatim.
HISTORY = (
    ".gobby/plans/",
    "docs/audits/",
    "docs/evidence/",
    "docs/plans/",
    "docs/research/",
    "docs/reviews/",
    "docs/port/dispositions/",
    "docs/port/facts-",
    "docs/port/ledger.md",
    "docs/port/map-v2.",
    "docs/port/plan-drift.md",
    "docs/port/record.md",
    "docs/port/rulings.md",
    "docs/port/status/",
    "crates/CHANGELOG.md",
    # Quotes plan lines, which stay as they are.
    "tests/contracts/node_enrollment/corpus.json",
    "tests/tasks/fixtures/nextest_red_23575.txt",
    "crates/gworkflows/tests/fixtures/approval_env_assignments.json",
)
# Definitions whose text changes carry a PATCH bump (AGENTS.md rule 17).
VERSIONED = {
    ".gobby/workflows/rules/project-operating-policy.yaml": r'(?m)^(version: "\d+\.\d+\.)(\d+)(")',
    "src/gobby/install/shared/": r"(?m)^(_Version: \d+\.\d+\.)(\d+)(_)",
}


class RenameError(Exception):
    """The checkout cannot be renamed or did not pass a check."""


def git(root: Path, *args: str) -> str:
    done = subprocess.run(["git", "-C", str(root), *args], capture_output=True, text=True)
    if done.returncode:
        raise RenameError(f"git {args[0]} failed: {done.stderr.strip()}")
    return done.stdout


def tracked(root: Path) -> list[str]:
    return [name for name in git(root, "ls-files", "-z").split("\0") if name]


def folder_names(manifests: dict[str, str]) -> dict[str, str]:
    """Old folder to new folder, for every crate whose folder does not carry its name."""
    names = {}
    for folder, text in manifests.items():
        package = tomllib.loads(text)["package"]["name"]
        wanted = RENAMED_CRATES.get(package, package)
        if folder != wanted:
            names[folder] = wanted
    return names


def manifests_at(root: Path, commit: str) -> dict[str, str]:
    listed = git(root, "ls-tree", "-r", "--name-only", "-z", commit, "crates").split("\0")
    found = [name for name in listed if re.fullmatch(r"crates/[^/]+/Cargo\.toml", name)]
    return {name.split("/")[1]: git(root, "show", f"{commit}:{name}") for name in found}


def is_history(name: str) -> bool:
    return name.startswith(HISTORY) or name in THIS_TOOL


class Rewriter:
    """The path forms in which a tracked file names a crate folder."""

    def __init__(self, names: dict[str, str]) -> None:
        self.names = names
        old = "|".join(sorted(names, key=len, reverse=True))
        self.forms = [
            # crates/gcore/src, crates/gcore, crates/gterminal*
            re.compile(rf"(?P<lead>\bcrates/)(?P<old>{old})(?![\w-])"),
            # "crates" / "gcore", .join("crates").join("gcore"), ("crates", "gcore/src")
            re.compile(rf"(?P<lead>\"crates\"\)?\s*(?:/|,|\.join\()\s*\")(?P<old>{old})(?=[/\"])"),
            # ../gcore/src, ../gcore"
            re.compile(rf"(?P<lead>\.\./)(?P<old>{old})(?=[/\"'`)\s]|\\\")"),
            # "gcore/src/child.rs" below a crates root, and the same form in comments
            re.compile(
                rf"(?P<lead>(?<![\w./-]))(?P<old>{old})"
                r"(?=/(?:src|tests|assets|benches|contracts?|security|vendor|build\.rs|Cargo\.toml)\b)"
            ),
        ]
        self.crates = [
            (re.compile(rf"\b{re.escape(form(was))}(?![a-z0-9-])"), form(now))
            for was, now in RENAMED_CRATES.items()
            for form in (str, lambda name: name.replace("-", "_"))
        ]

    def rewrite(self, text: str) -> str:
        for form in self.forms:
            text = form.sub(lambda hit: hit["lead"] + self.names[hit["old"]], text)
        for pattern, now in self.crates:
            text = pattern.sub(now, text)
        return text

    def path(self, name: str) -> str:
        head, _, rest = name.partition("/")
        folder, slash, tail = rest.partition("/")
        if head == "crates" and slash and folder in self.names:
            return f"crates/{self.names[folder]}/{tail}"
        return name


def read_text(path: Path) -> str | None:
    """A tracked file's exact text, or None for a link, a submodule or binary content."""
    if path.is_symlink() or not path.is_file():
        return None
    try:
        return path.read_bytes().decode()
    except UnicodeDecodeError:
        return None


def edited(root: Path) -> dict[str, str]:
    """The files of the reviewed edits, each edit applied exactly as often as it was reviewed."""
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    from rename_crate_folders_edits import EDITS

    texts: dict[str, str] = {}
    problems = []
    for name, was, now, count in EDITS:
        text = texts.get(name) or read_text(root / name)
        if text is None:
            problems.append(f"{name}: missing")
            continue
        if text.count(was) != count:
            problems.append(f"{name}: {text.count(was)} of {count} places for {was[:60]!r}")
        texts[name] = text.replace(was, now)
    if problems:
        raise RenameError("reviewed edits no longer match:\n  " + "\n  ".join(problems))
    return texts


def bump(name: str, text: str) -> str:
    for prefix, pattern in VERSIONED.items():
        if name.startswith(prefix):
            text, bumped = re.subn(
                pattern, lambda hit: f"{hit[1]}{int(hit[2]) + 1}{hit[3]}", text, count=1
            )
            if not bumped:
                raise RenameError(f"{name}: no version to bump")
    return text


def apply(root: Path) -> None:
    if git(root, "status", "--porcelain", "--untracked-files=no"):
        raise RenameError("the checkout has uncommitted changes")
    names = folder_names(manifests_at(root, "HEAD"))
    if not names:
        raise RenameError("every crate folder already carries its crate's name")
    taken = [new for new in names.values() if (root / "crates" / new).exists()]
    if taken:
        raise RenameError(f"target folders exist: {taken}")
    rewriter = Rewriter(names)
    texts = edited(root)
    changed = {}
    for name in tracked(root):
        if is_history(name):
            continue
        before = read_text(root / name)
        if before is None:
            continue
        after = rewriter.rewrite(texts.get(name, before))
        if after != before:
            changed[name] = bump(name, after)
    for name, text in changed.items():
        (root / name).write_bytes(text.encode())
    for old, new in names.items():
        git(root, "mv", f"crates/{old}", f"crates/{new}")
    moved = [rewriter.path(name) for name in changed]
    # Longer names move line breaks. The tree before the rename is format-clean.
    subprocess.run(["cargo", "fmt", "--all"], cwd=root, check=True)
    python = [name for name in moved if name.endswith(".py")]
    subprocess.run(["uv", "run", "--no-sync", "ruff", "format", *python], cwd=root, check=True)
    git(root, "add", "--update")
    print(f"{len(names)} folders, {len(changed)} files rewritten")
    print("tree", git(root, "write-tree").strip())


def lock_packages(text: str) -> list[tuple[str, str, tuple[str, ...]]]:
    return sorted(
        (item["name"], item["version"], tuple(sorted(item.get("dependencies", []))))
        for item in tomllib.loads(text)["package"]
    )


def programs(manifests: dict[str, str]) -> set[tuple[str, str]]:
    found = set()
    for text in manifests.values():
        manifest = tomllib.loads(text)
        package = manifest["package"]["name"]
        for item in manifest.get("bin", []):
            found.add((RENAMED_CRATES.get(package, package), item["name"]))
    return found


def check(root: Path, base: str) -> None:
    before = manifests_at(root, base)
    names = folder_names(before)
    rewriter = Rewriter(names)
    after = {
        path.parent.name: path.read_text() for path in sorted(root.glob("crates/*/Cargo.toml"))
    }
    problems = [f"crates/{old} is not named {new}" for old, new in folder_names(after).items()]
    if programs(before) != programs(after):
        problems.append(f"program names changed: {programs(before) ^ programs(after)}")
    was = rewriter.rewrite(git(root, "show", f"{base}:Cargo.lock"))
    if lock_packages(was) != lock_packages((root / "Cargo.lock").read_text()):
        problems.append("Cargo.lock changed beyond the renamed crate")
    files = tracked(root)
    listed = git(root, "ls-tree", "-r", "--name-only", "-z", base).split("\0")
    lost = {rewriter.path(name) for name in listed if name} - set(files)
    problems += [f"{name} is missing" for name in sorted(lost)]
    history = tuple(rewriter.path(name) for name in HISTORY)
    for name in files:
        if name.startswith(history) or name in THIS_TOOL:
            continue
        text = read_text(root / name)
        if text is None or rewriter.rewrite(text) == text:
            continue
        for number, line in enumerate(text.splitlines(), 1):
            if rewriter.rewrite(line) != line:
                problems.append(f"{name}:{number}: {line.strip()[:140]}")
    for path in root.glob("crates/**/*"):
        if path.is_symlink() and not path.exists():
            problems.append(f"{path.relative_to(root)} points nowhere")
    if problems:
        raise RenameError(f"{len(problems)} problems:\n  " + "\n  ".join(problems))
    print(f"clean: {len(names)} folders, {len(files)} tracked files")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("apply").add_argument("checkout", type=Path)
    checking = commands.add_parser("check")
    checking.add_argument("checkout", type=Path)
    checking.add_argument("--base", required=True)
    options = parser.parse_args()
    root = options.checkout.resolve()
    try:
        apply(root) if options.command == "apply" else check(root, options.base)
    except RenameError as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
