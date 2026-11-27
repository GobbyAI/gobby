"""CLI case fixtures: the cwd a case runs in, the files it writes, and a synthetic-only startup.

A cli case's ``invocation.cwd`` names one of the fixtures cli_cwd_fixtures.json lists:
``scratch`` (the sandbox's empty cwd, the default), ``project`` (the family daemon's project
directory), ``git`` (a fresh one-commit repository under the CLI home, rebuilt for every run
of the case, whose HEAD is the file's pinned ``head``) or ``archive`` (a fresh directory under
the CLI home holding one synthetic pack archive, the variant the invocation's ``archive`` key
names, whose bytes have the variant's pinned ``sha256``). The Rust replay's sealed CLI observer
reads the same file.

The archive is a gzip file holding one stored (uncompressed) deflate block, with a zero mtime,
no file name and the unknown-OS byte, around a USTAR tar stream as Python's tarfile writes it:
the variant's ``gobby/manifest.json`` (the fixture's fixed manifest, keys sorted, two-space
indent, no trailing newline) when it has one, then each fixture file in name order, every member
a regular file of mode 0644, uid and gid 0, empty owner names and the fixture's ``mtime``, then
the end-of-archive blocks padded to a 10240-byte record. It carries no PostgreSQL or Docker
member. Output that names the archive's path aliases it as ``@root:archive@``.

An archive cwd is refused before it is built when the invocation's ``archive`` key is not a
string the fixture file lists as a variant, or when the CLI home holds a daemon pid file
(``gobby.pid``). ``gobby unpack`` stops the daemon that file names and starts a detached daemon
process when it finishes, so the archive cwd runs only in a home that has none.

A cli case's ``cli_files_write`` side effect records the files its child created, modified or
removed under the CLI home or the case's cwd that the effect's glob matches. The snapshots are
taken after the sandbox and the cwd fixture are open, so only the child's writes are recorded.

A family startup that declares ``synthetic_only: true`` starts its daemon with no bundled
definition: the harness's copies of bundled definitions in the family project are removed
before the daemon imports the project's definitions at start.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import yaml

from tests.contracts.cli_send_policy import ARCHIVE_KEY
from tests.contracts.recorder_v3_cli import CliSandbox, CliSandboxError
from tests.contracts.recorder_v3_delta import files_captures, files_delta, snapshot_files
from tests.contracts.recorder_v3_support import RecorderError

FIXTURES_FILE = Path(__file__).resolve().parent / "cli_cwd_fixtures.json"
CWD_KEY = "cwd"
DEFAULT_CWD = "scratch"
CLI_FILES_CHANNEL = "cli_files_write"
CLI_FILES_ROOTS = frozenset({"home", "cwd"})
SYNTHETIC_ONLY_KEY = "synthetic_only"
# The system definitions code may name, read from the gate's data, never spelled here.
GATE_FILE = Path(__file__).resolve().parents[1] / "ci" / "rust_bundled_definition_gate.json"
# A git fixture lives at <home>/<dir>/<case name>, so a case name is one plain directory name.
_CASE_DIR_NAME = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]*")


def _git_spec() -> dict[str, Any]:
    spec: dict[str, Any] = json.loads(FIXTURES_FILE.read_text(encoding="utf-8"))["git"]
    return spec


def _git_env(directory: Path, spec: Mapping[str, Any]) -> dict[str, str]:
    """The fixture build's whole git env: no system or global config, the spec's fixed identity."""
    identity = {
        f"GIT_{role}_{part}": str(spec[key])
        for role in ("AUTHOR", "COMMITTER")
        for part, key in (("NAME", "name"), ("EMAIL", "email"), ("DATE", "date"))
    }
    return {
        "PATH": "/usr/bin:/bin",
        "HOME": str(directory),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CEILING_DIRECTORIES": str(directory.parent),
        **identity,
    }


def _git(directory: Path, env: Mapping[str, str], *args: str) -> str:
    done = subprocess.run(
        ["git", *args],
        cwd=directory,
        env=dict(env),
        capture_output=True,
        text=True,
        check=False,
    )
    if done.returncode != 0:
        raise CliSandboxError(f"the git fixture step git {args[0]} failed: {done.stderr.strip()}")
    return done.stdout.strip()


def build_git_fixture(directory: Path) -> Path:
    """Build the shared one-commit git fixture afresh at ``directory``; refuse a drifted HEAD."""
    spec = _git_spec()
    if directory.exists():
        shutil.rmtree(directory)
    directory.mkdir(parents=True)
    files: Mapping[str, str] = spec["files"]
    for relative, text in files.items():
        target = directory / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")
    env = _git_env(directory, spec)
    _git(directory, env, "init", "-q", "--template=", "-b", str(spec["branch"]))
    _git(directory, env, "add", "--", *sorted(files))
    _git(directory, env, "commit", "-q", "-m", str(spec["message"]))
    head = _git(directory, env, "rev-parse", "HEAD")
    if head != spec["head"]:
        raise CliSandboxError(f"the git fixture built {head}, not the pinned head {spec['head']}")
    return directory


def _archive_spec() -> dict[str, Any]:
    spec: dict[str, Any] = json.loads(FIXTURES_FILE.read_text(encoding="utf-8"))["archive"]
    return spec


def build_archive_fixture(directory: Path, variant: str) -> Path:
    """Build the archive fixture's ``variant`` afresh at ``directory``; the directory.

    Red stub: it makes the directory and writes no archive yet, and the archive cwd refuses
    neither an unlisted variant nor a home holding a daemon pid file.
    """
    directory.mkdir(parents=True, exist_ok=True)
    return directory


def open_case_cwd(
    sandbox: CliSandbox, case: Mapping[str, Any], *, project_dir: Path | None
) -> Path:
    """The cwd ``case`` runs in: its ``invocation.cwd`` fixture, opened fresh for this run."""
    name = str(case.get("name", "<unnamed>"))
    fixture = (case.get("invocation") or {}).get(CWD_KEY, DEFAULT_CWD)
    if fixture == DEFAULT_CWD:
        return sandbox.cwd
    if fixture == "project":
        if project_dir is None:
            raise CliSandboxError(
                f"cli case {name!r} names the project cwd fixture, but no family project is open"
            )
        return project_dir.resolve()
    if fixture == "git":
        if _CASE_DIR_NAME.fullmatch(name) is None:
            raise CliSandboxError(f"cli case {name!r} is not a git fixture directory name")
        return build_git_fixture(sandbox.home / str(_git_spec()["dir"]) / name)
    if fixture == "archive":
        if _CASE_DIR_NAME.fullmatch(name) is None:
            raise CliSandboxError(f"cli case {name!r} is not an archive fixture directory name")
        spec = _archive_spec()
        variant = (case.get("invocation") or {}).get(ARCHIVE_KEY, spec["default_variant"])
        return build_archive_fixture(sandbox.home / str(spec["dir"]) / name, str(variant))
    raise CliSandboxError(
        f"cli case {name!r} names the cwd {fixture!r}, which is not a cwd fixture"
    )


@dataclass
class CliFilesCapture:
    """One ``cli_files_write`` side effect: the files the child wrote under its home or cwd.

    A cli run arms the capture once its sandbox and its cwd fixture are open, just before the
    child starts, so the sandbox's own writes fall before the snapshot.
    """

    root_name: str
    glob: str
    root: Path | None = None
    before: dict[str, str] = field(default_factory=dict)

    def arm(self, sandbox: CliSandbox) -> None:
        self.root = sandbox.home if self.root_name == "home" else sandbox.cwd
        self.before = snapshot_files(self.root, self.glob)

    def drain(self) -> list[dict[str, str]]:
        """The created, modified and removed paths since the capture was armed."""
        if self.root is None:
            raise RecorderError("a cli_files_write capture was never armed by a cli run")
        return files_captures(files_delta(self.before, snapshot_files(self.root, self.glob)))


def cli_files_capture(match: Mapping[str, Any]) -> CliFilesCapture:
    """An unarmed capture for a ``cli_files_write`` side effect's ``match``."""
    root = match.get("root")
    if not isinstance(root, str) or root not in CLI_FILES_ROOTS:
        raise RecorderError(f"a cli_files_write capture names an unknown root {root!r}")
    return CliFilesCapture(root_name=root, glob=str(match["glob"]))


def arm_cli_files(captures: Sequence[CliFilesCapture], sandbox: CliSandbox) -> None:
    """Arm each capture against ``sandbox``, whose cwd is the case's cwd fixture."""
    for capture in captures:
        capture.arm(sandbox)


def _declared_names(path: Path) -> set[str]:
    """The definition names one YAML file declares: its ``name`` and its ``rules`` keys."""
    body = yaml.safe_load(path.read_text(encoding="utf-8"))
    if not isinstance(body, dict):
        return set()
    names = {body["name"]} if isinstance(body.get("name"), str) else set()
    if isinstance(body.get("rules"), dict):
        names.update(str(name) for name in body["rules"])
    return names


def strip_bundled_definitions(project_root: Path) -> list[str]:
    """Remove the harness's bundled definition copies from ``project_root``; their names.

    A YAML file under the project's ``.gobby`` directory is removed when it declares a bundled
    definition other than a system definition.
    """
    from tests.contracts.pilot_family import bundled_definition_names

    system = set(json.loads(GATE_FILE.read_text(encoding="utf-8"))["system_definitions"])
    bundled = bundled_definition_names() - system
    removed: set[str] = set()
    for path in sorted((project_root / ".gobby").rglob("*.yaml")):
        found = _declared_names(path) & bundled
        if found:
            path.unlink()
            removed.update(found)
    return sorted(removed)
