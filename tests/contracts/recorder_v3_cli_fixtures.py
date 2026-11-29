"""CLI case fixtures: the cwd a case runs in, the files it writes, and a synthetic-only startup.

A cli case's ``invocation.cwd`` names one of the fixtures cli_cwd_fixtures.json lists:
``scratch`` (the sandbox's empty cwd, the default), ``project`` (the family daemon's project
directory), ``git`` (a fresh one-commit repository under the CLI home, rebuilt for every run
of the case, whose HEAD is the file's pinned ``head``) or ``archive`` (a fresh directory under
the CLI home holding one synthetic pack archive, the variant the invocation's ``archive`` key
names, whose bytes have the variant's pinned ``sha256``). A ``plan`` cwd is a fresh directory
under the CLI home holding the fixture's ``files`` (a ``.gobby/project.json`` naming a fixed
synthetic project) and the plan file of the variant the invocation's ``plan`` key names.
``checkout`` is the case's seeded project directory inside the recorder's run root. The
Rust replay's sealed CLI observer reads the same registry and stages the checkout's file seeds
inside its own run root.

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

A cli case's ``cli_files_write`` side effect records matching files created, modified or removed
under the CLI home or the case's cwd. A created or removed directory with no captured file
appears with a trailing slash. Snapshots exclude symbolic links and start after setup.

A family startup that declares ``synthetic_only: true`` starts its daemon with no bundled
definition: the harness's copies of bundled definitions in the family project are removed
before the daemon imports the project's definitions at start.
"""

from __future__ import annotations

import base64
import hashlib
import io
import json
import os
import re
import shutil
import struct
import subprocess
import tarfile
import zlib
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import yaml

from tests.contracts.cli_send_policy import (
    AGED_BUILD_CACHE_KEY,
    ARCHIVE_KEY,
    PLAN_KEY,
    TRANSCRIPT_ARCHIVE_KEY,
)
from tests.contracts.recorder_v3_cli import CliSandbox, CliSandboxError
from tests.contracts.recorder_v3_delta import (
    CliFileSnapshot,
    cli_files_captures,
    snapshot_cli_files,
)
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
# The archive member unpack reads first, and the file under the CLI home naming a live daemon.
ARCHIVE_MANIFEST = "gobby/manifest.json"
DAEMON_PID_FILE = "gobby.pid"
# A stored deflate block holds at most this many bytes.
_STORED_BLOCK_MAX = 0xFFFF


def reset_service_start(sandbox: CliSandbox) -> None:
    """Clear the reservation and its nonce left by a stubbed service manager."""
    home = sandbox.home
    if home != sandbox.root / "home" or home.resolve() != home:
        raise CliSandboxError("the service reservation reset requires the sealed CLI home")
    for suffix in (".lock", ".service-nonce"):
        (home / f"{DAEMON_PID_FILE}{suffix}").unlink(missing_ok=True)


def stage_transcript_archive(sandbox: CliSandbox, invocation: Mapping[str, Any]) -> None:
    """Stage the selected deterministic gzip member in the CLI archive directory."""
    if TRANSCRIPT_ARCHIVE_KEY not in invocation:
        return
    external_id = invocation[TRANSCRIPT_ARCHIVE_KEY]
    spec = json.loads(FIXTURES_FILE.read_text(encoding="utf-8"))[TRANSCRIPT_ARCHIVE_KEY]
    if (
        not isinstance(external_id, str)
        or _CASE_DIR_NAME.fullmatch(external_id) is None
        or external_id not in spec["variants"]
    ):
        raise CliSandboxError(f"invalid {TRANSCRIPT_ARCHIVE_KEY} variant {external_id!r}")
    data = base64.b64decode(spec["variants"][external_id]["gzip_base64"], validate=True)
    directory = sandbox.home / spec["dir"]
    archive = directory / f"{external_id}.jsonl.gz"
    if directory.parent != sandbox.home or archive.resolve() != archive:
        raise CliSandboxError("the transcript archive must stay in the sealed CLI home")
    directory.mkdir(exist_ok=True)
    archive.write_bytes(data)


def stage_aged_build_cache(sandbox: CliSandbox, invocation: Mapping[str, Any]) -> None:
    """Stage an unowned build folder with a fixed age under the CLI build root."""
    if AGED_BUILD_CACHE_KEY not in invocation:
        return
    name = invocation[AGED_BUILD_CACHE_KEY]
    spec = json.loads(FIXTURES_FILE.read_text(encoding="utf-8"))[AGED_BUILD_CACHE_KEY]
    if (
        not isinstance(name, str)
        or _CASE_DIR_NAME.fullmatch(name) is None
        or name not in spec["variants"]
    ):
        raise CliSandboxError(f"invalid {AGED_BUILD_CACHE_KEY} variant {name!r}")
    variant = spec["variants"][name]
    folder = sandbox.home / spec["dir"] / name
    built = folder / variant["file"]
    if (
        not folder.is_relative_to(sandbox.home)
        or built.parent != folder
        or built.resolve() != built
    ):
        raise CliSandboxError("the build cache fixture must stay in the sealed CLI home")
    folder.mkdir(parents=True, exist_ok=True)
    built.write_bytes(variant["text"].encode())
    mtime = spec["mtime"]
    for path in (built, folder):
        os.utime(path, (mtime, mtime))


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


def _archive_members(spec: Mapping[str, Any], variant: str) -> list[tuple[str, bytes]]:
    """The archive variant's members in archive order: its manifest, then each fixture file."""
    members: list[tuple[str, bytes]] = []
    if spec["variants"][variant]["manifest"]:
        manifest = json.dumps(spec["manifest"], indent=2, sort_keys=True)
        members.append((ARCHIVE_MANIFEST, manifest.encode("utf-8")))
    files: Mapping[str, str] = spec["files"]
    members.extend((name, files[name].encode("utf-8")) for name in sorted(files))
    return members


def _archive_tar(spec: Mapping[str, Any], variant: str) -> bytes:
    """The variant's USTAR tar stream, every member a fixed-metadata regular file."""
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w", format=tarfile.USTAR_FORMAT) as archive:
        for name, data in _archive_members(spec, variant):
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mtime = int(spec["mtime"])
            info.mode = 0o644
            info.uid = info.gid = 0
            info.uname = info.gname = ""
            archive.addfile(info, io.BytesIO(data))
    return buffer.getvalue()


def _gzip_stored(data: bytes) -> bytes:
    """``data`` as a gzip file of one stored deflate block, zero mtime and the unknown-OS byte."""
    if len(data) > _STORED_BLOCK_MAX:
        raise CliSandboxError(f"the archive fixture's tar stream of {len(data)} bytes is too large")
    header = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\xff"
    block = b"\x01" + struct.pack("<HH", len(data), len(data) ^ 0xFFFF) + data
    trailer = struct.pack("<II", zlib.crc32(data) & 0xFFFFFFFF, len(data) & 0xFFFFFFFF)
    return header + block + trailer


def archive_variant(case: Mapping[str, Any]) -> str:
    """The archive variant an ``archive`` cwd case names, else the fixture's default variant.

    Refused when the named variant is not a string the fixture file lists.
    """
    spec = _archive_spec()
    invocation = case.get("invocation") or {}
    variant = invocation.get(ARCHIVE_KEY, spec["default_variant"])
    if not isinstance(variant, str) or variant not in spec["variants"]:
        raise CliSandboxError(
            f"cli case {case.get('name', '<unnamed>')!r} names the archive variant {variant!r}, "
            f"which the archive fixture does not list ({sorted(spec['variants'])})"
        )
    return variant


def archive_path(case: Mapping[str, Any], cwd: Path) -> Path | None:
    """The archive beside ``cwd`` when ``case`` runs in the ``archive`` cwd, else None."""
    if (case.get("invocation") or {}).get(CWD_KEY, DEFAULT_CWD) != "archive":
        return None
    return cwd / str(_archive_spec()["file"])


def build_archive_fixture(directory: Path, variant: str) -> Path:
    """Build the archive fixture's ``variant`` afresh at ``directory``; refuse a drifted archive."""
    spec = _archive_spec()
    if variant not in spec["variants"]:
        raise CliSandboxError(f"the archive fixture lists no archive variant {variant!r}")
    blob = _gzip_stored(_archive_tar(spec, variant))
    digest = hashlib.sha256(blob).hexdigest()
    pinned = spec["variants"][variant]["sha256"]
    if digest != pinned:
        raise CliSandboxError(
            f"the {variant} archive fixture built {digest}, not the pinned sha256 {pinned}"
        )
    if directory.exists():
        shutil.rmtree(directory)
    directory.mkdir(parents=True)
    (directory / str(spec["file"])).write_bytes(blob)
    return directory


def _plan_spec() -> dict[str, Any]:
    spec: dict[str, Any] = json.loads(FIXTURES_FILE.read_text(encoding="utf-8"))["plan"]
    return spec


def plan_variant(case: Mapping[str, Any]) -> str:
    """The plan variant a ``plan`` cwd case names, else the fixture's default variant.

    Refused when the named variant is not a string the fixture file lists.
    """
    spec = _plan_spec()
    variant = (case.get("invocation") or {}).get(PLAN_KEY, spec["default_variant"])
    if not isinstance(variant, str) or variant not in spec["variants"]:
        raise CliSandboxError(
            f"cli case {case.get('name', '<unnamed>')!r} names the plan variant {variant!r}, "
            f"which the plan fixture does not list ({sorted(spec['variants'])})"
        )
    return variant


def build_plan_fixture(directory: Path, variant: str) -> Path:
    """Build the plan fixture's ``variant`` afresh at ``directory``; the directory.

    The directory holds the fixture's ``files`` (each a relative path under it) and the
    variant's plan file. Refused before anything is written when the fixture lists no such
    variant or a file path leaves the directory.
    """
    spec = _plan_spec()
    if variant not in spec["variants"]:
        raise CliSandboxError(f"the plan fixture lists no plan variant {variant!r}")
    files = {**spec["files"], str(spec["file"]): spec["variants"][variant]["text"]}
    for relative in files:
        parts = Path(relative).parts
        if Path(relative).is_absolute() or not parts or ".." in parts:
            raise CliSandboxError(f"the plan fixture file {relative!r} leaves its directory")
    if directory.exists():
        shutil.rmtree(directory)
    directory.mkdir(parents=True)
    for relative, text in files.items():
        target = directory / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(str(text), encoding="utf-8")
    return directory


def open_case_cwd(
    sandbox: CliSandbox,
    case: Mapping[str, Any],
    *,
    project_dir: Path | None,
    seeded_checkout: Path | None = None,
    run_root: Path | None = None,
) -> Path:
    """The cwd ``case`` runs in: its ``invocation.cwd`` fixture, opened fresh for this run.

    A ``project`` fixture is refused when no family project is open, or when its directory does
    not exist, a refusal that names that directory, so the CLI never starts in a missing cwd.
    """
    name = str(case.get("name", "<unnamed>"))
    fixture = (case.get("invocation") or {}).get(CWD_KEY, DEFAULT_CWD)
    if fixture == DEFAULT_CWD:
        return sandbox.cwd
    if fixture == "project":
        if project_dir is None:
            raise CliSandboxError(
                f"cli case {name!r} names the project cwd fixture, but no family project is open"
            )
        if not project_dir.is_dir():
            raise CliSandboxError(
                f"cli case {name!r} names the project cwd fixture, but the family project "
                f"directory {project_dir} does not exist"
            )
        return project_dir.resolve()
    if fixture == "checkout":
        if seeded_checkout is None or run_root is None:
            raise CliSandboxError(
                f"cli case {name!r} names the checkout cwd fixture, but has no seeded checkout"
            )
        root = run_root.resolve()
        checkout = seeded_checkout.resolve()
        if checkout == root or not checkout.is_relative_to(root) or not checkout.is_dir():
            raise CliSandboxError(f"cli case {name!r} has no seeded checkout inside its run root")
        return checkout
    if fixture == "git":
        if _CASE_DIR_NAME.fullmatch(name) is None:
            raise CliSandboxError(f"cli case {name!r} is not a git fixture directory name")
        return build_git_fixture(sandbox.home / str(_git_spec()["dir"]) / name)
    if fixture == "archive":
        if _CASE_DIR_NAME.fullmatch(name) is None:
            raise CliSandboxError(f"cli case {name!r} is not an archive fixture directory name")
        variant = archive_variant(case)
        if (sandbox.home / DAEMON_PID_FILE).exists():
            raise CliSandboxError(
                f"cli case {name!r} names the archive cwd, but the CLI home holds the daemon pid "
                f"file {DAEMON_PID_FILE}, whose daemon unpack would stop and then restart"
            )
        return build_archive_fixture(sandbox.home / str(_archive_spec()["dir"]) / name, variant)
    if fixture == "plan":
        if _CASE_DIR_NAME.fullmatch(name) is None:
            raise CliSandboxError(f"cli case {name!r} is not a plan fixture directory name")
        variant = plan_variant(case)
        return build_plan_fixture(sandbox.home / str(_plan_spec()["dir"]) / name, variant)
    raise CliSandboxError(
        f"cli case {name!r} names the cwd {fixture!r}, which is not a cwd fixture"
    )


@dataclass
class CliFilesCapture:
    """One ``cli_files_write`` side effect: the files the child wrote under its home or cwd.

    A cli run arms the capture once its sandbox and its cwd fixture are open, just before the
    child starts, so the sandbox's own writes fall before the snapshot. The capture root must be
    a directory that is its own resolved path when the capture arms and again when it drains; a
    root that is missing, or that is or passes through a symbolic link, fails the case loudly
    instead of being followed or skipped.
    """

    root_name: str
    glob: str
    root: Path | None = None
    before: CliFileSnapshot = field(default_factory=CliFileSnapshot)

    def arm(self, sandbox: CliSandbox) -> None:
        self.root = sandbox.home if self.root_name == "home" else sandbox.cwd
        self._check_root("at arming")
        self.before = snapshot_cli_files(self.root, self.glob)

    def drain(self) -> list[dict[str, str]]:
        """The created, modified and removed paths since the capture was armed."""
        if self.root is None:
            raise RecorderError("a cli_files_write capture was never armed by a cli run")
        self._check_root("at draining")
        return cli_files_captures(self.before, snapshot_cli_files(self.root, self.glob))

    def _check_root(self, when: str) -> None:
        root = self.root
        if root is None or root.is_symlink() or not root.is_dir() or root.resolve() != root:
            raise RecorderError(
                f"the cli_files_write capture root {self.root_name} is not a canonical "
                f"directory {when}"
            )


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
