"""Local import fixtures and normalized outcomes through the MCP install handler."""

from __future__ import annotations

import os
import stat
import subprocess
import tempfile
from collections.abc import Iterator
from contextlib import chdir, contextmanager
from pathlib import Path
from typing import TYPE_CHECKING, Any
from unittest.mock import patch
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

from gobby.mcp_proxy.tools.skills import create_skills_registry
from gobby.skills import _loader_github
from gobby.storage.skills import LocalSkillManager

if TYPE_CHECKING:
    from gobby.mcp_proxy.tools.skills import SkillsToolRegistry
    from gobby.storage.hub.protocol import HubDatabase

SKILL = "synthetic-source-guide"
OWNER_REPO = f"synthetic-owner/{SKILL}"
README = "references/note.synthetic"


def skill_text(note: str) -> str:
    return f"---\nname: {SKILL}\ndescription: Synthetic source fixture.\n---\n\n{note}\n"


async def install_result(
    db: HubDatabase,
    source: str,
    root: Path,
    *,
    registry: SkillsToolRegistry | None = None,
) -> dict[str, Any]:
    """Record the install answer, persisted payload and companion inventory."""
    registry = registry or create_skills_registry(db)
    answer = dict(await registry.call("install_skill", {"source": source}))
    skill_id = answer.pop("skill_id", None)
    if not skill_id:
        for field in ("error", "message"):
            if isinstance(answer.get(field), str):
                answer[field] = answer[field].replace(str(root), "<fixture>")
        scan = answer.get("scan_result")
        if isinstance(scan, dict):
            scan.pop("scan_duration_seconds", None)
        return answer
    storage = LocalSkillManager(db)
    try:
        skill = storage.get_skill(skill_id)
        return {
            **answer,
            "content": skill.content,
            "source_ref": skill.source_ref,
            "files": {
                entry.path: {"bytes": entry.size_bytes, "hash": entry.content_hash}
                for entry in storage.get_skill_files(skill_id)
            },
        }
    finally:
        db.execute("DELETE FROM skills WHERE id = %s", (skill_id,))


def _git(cwd: Path, *argv: str) -> None:
    subprocess.run(
        ["git", "-C", str(cwd), *argv],
        check=True,
        capture_output=True,
        timeout=20,
    )


def _write_skill(folder: Path, note: str) -> None:
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "SKILL.md").write_text(skill_text(note), encoding="utf-8")


def _bare_fixture(root: Path) -> Path:
    work = root / "work"
    bare_parent = root / "remotes" / "synthetic-owner"
    bare_parent.mkdir(parents=True)
    _write_skill(work, "Read the default branch notes.")
    _write_skill(work / "guides" / SKILL, "Read the nested guide.")
    (work / README).parent.mkdir()
    (work / README).write_text("Synthetic companion.\n", encoding="utf-8")
    (work / "assets").mkdir()
    (work / "assets" / "ignored.bin").write_bytes(b"\x00\xfe\xff")
    _git(work, "init", "-b", "main")
    _git(work, "add", ".")
    _git(work, "-c", "commit.gpgsign=false", "commit", "-m", "Synthetic default")
    _git(work, "switch", "-c", "synthetic-branch")
    _write_skill(work, "Read the alternate branch notes.")
    _git(work, "-c", "commit.gpgsign=false", "commit", "-am", "Synthetic alternate")
    _git(work, "switch", "main")
    _git(work, "clone", "--bare", ".", str(bare_parent / f"{SKILL}.git"))
    return bare_parent.parent


@contextmanager
def local_git_remote(root: Path) -> Iterator[None]:
    with (
        patch.dict(
            os.environ,
            {
                "GIT_ALLOW_PROTOCOL": "file",
                "GIT_CONFIG_GLOBAL": os.devnull,
                "GIT_CONFIG_SYSTEM": os.devnull,
                "GIT_CONFIG_COUNT": "3",
                "GIT_CONFIG_KEY_0": "user.name",
                "GIT_CONFIG_VALUE_0": "Synthetic Fixture",
                "GIT_CONFIG_KEY_1": "user.email",
                "GIT_CONFIG_VALUE_1": "fixture@example.invalid",
                "GIT_CONFIG_KEY_2": f"url.{(root / 'remotes').as_uri()}/.insteadOf",
                "GIT_CONFIG_VALUE_2": "https://github.com/",
            },
        ),
        patch.object(_loader_github, "DEFAULT_CACHE_DIR", root / "cache"),
    ):
        _bare_fixture(root)
        yield


async def github_source(
    db: HubDatabase, source: str, *, local_copy: bool = False
) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="synthetic-git-source-") as directory:
        root = Path(directory)
        checkout = root / "checkout"
        checkout.mkdir()
        if local_copy:
            _write_skill(checkout / OWNER_REPO, "Read the local guide.")
        with local_git_remote(root), chdir(checkout):
            return await install_result(db, source, root)


def _zip_fixture(path: Path, scenario: str, absolute_member: Path) -> None:
    if scenario == "zip_malformed":
        path.write_bytes(b"Synthetic invalid archive.")
        return
    with ZipFile(path, "w", ZIP_DEFLATED) as archive:
        archive.writestr("SKILL.md", skill_text("Read the archive guide."))
        archive.writestr(README, "Synthetic companion.\n")
        if scenario == "zip_failure_cleanup":
            archive.writestr("references/copied-before-refusal.txt", "Synthetic staged member.")
            archive.writestr("../synthetic-cleanup.txt", "Synthetic refused member.")
        elif scenario == "zip_traversal":
            archive.writestr("../synthetic-outside.txt", "Synthetic fixture.")
        elif scenario == "zip_absolute":
            archive.writestr(str(absolute_member), "Synthetic fixture.")
        elif scenario == "zip_symlink":
            member = ZipInfo("references/synthetic-link")
            member.create_system = 3
            member.external_attr = (stat.S_IFLNK | 0o777) << 16
            archive.writestr(member, "note.synthetic")
        elif scenario == "zip_many_members":
            for index in range(96):
                archive.writestr(f"references/member-{index:02d}.txt", "Synthetic fixture.")
        elif scenario == "zip_ratio":
            archive.writestr("references/repeated.txt", "x" * 32768)


async def zip_source(db: HubDatabase, scenario: str) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="synthetic-zip-source-") as directory:
        root = Path(directory)
        path = root / "fixture.zip"
        extraction = root / "extract"
        extraction.mkdir()
        absolute_member = root / "synthetic-outside.txt"
        _zip_fixture(path, scenario, absolute_member)
        assert path.stat().st_size < 64 * 1024
        with patch.object(tempfile, "tempdir", str(extraction)):
            result = await install_result(db, str(path), root)
        return {
            **result,
            "extraction_residue": sorted(entry.name for entry in extraction.iterdir()),
            "outside_written": absolute_member.exists(),
        }
