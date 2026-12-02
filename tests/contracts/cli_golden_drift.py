"""Goldens that no longer match the CLI inputs they were recorded from.

A recording copies its template's authored fields and adds what the run observed: the
``response``, a ``head:`` provenance tag, and a ``recorded`` value on each ``db_delta`` entry and
side effect. A family golden is current when stripping those additions gives back its template
exactly, and when every input of the recording was committed, unchanged, at its recording head:
the template, each SQL seed file the golden applies, and the family's manifest startup block. A
template or seed edited after its recording, an input the head lacks, or a template with no
golden in the manifest yet, means the family needs a re-record.
"""

from __future__ import annotations

import functools
import json
import subprocess
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from tests.contracts import pilot_family

_RECORDED_FIELDS = ("db_delta", "side_effects")
_HEAD_TAG = "head:"


def _authored(golden: Mapping[str, Any]) -> dict[str, Any]:
    """The template a golden was recorded from: the golden without its recorded additions."""
    authored = {key: value for key, value in golden.items() if key != "response"}
    for field in _RECORDED_FIELDS:
        if field in authored:
            authored[field] = [
                {key: value for key, value in entry.items() if key != "recorded"}
                for entry in authored[field]
            ]
    tags = [tag for tag in authored.pop("tags", []) if not tag.startswith(_HEAD_TAG)]
    if tags:
        authored["tags"] = tags
    return authored


class _UnreadableInputError(Exception):
    """An input of a golden that cannot be read at its recording head; the message says why."""


def _git(repo_root: Path, *args: str) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", "-C", str(repo_root), *args],
        capture_output=True,
        check=False,
    )


@functools.cache
def _head_in_clone(repo_root: Path, head: str) -> bool:
    """Whether commit ``head`` is an object of the clone at ``repo_root``."""
    return _git(repo_root, "cat-file", "-e", f"{head}^{{commit}}").returncode == 0


@functools.cache
def _committed(repo_root: Path, head: str, path: Path, label: str) -> bytes:
    """The bytes ``path`` held at commit ``head`` of ``repo_root``.

    Raises _UnreadableInputError naming why when the head is not in this clone, when the head's
    tree has no ``path`` (named by ``label``), or when git fails to read it for any other reason.
    """
    if not _head_in_clone(repo_root, head):
        raise _UnreadableInputError(f"recording head {head} is not in this clone")
    relative = path.relative_to(repo_root).as_posix()
    listed = _git(repo_root, "ls-tree", "--name-only", head, "--", relative)
    if listed.returncode != 0:
        raise _UnreadableInputError(f"git cannot read {relative} at its head {head}")
    if listed.stdout.decode("utf-8", "replace").strip() != relative:
        raise _UnreadableInputError(f"{label} is not in its head {head}")
    shown = _git(repo_root, "cat-file", "blob", f"{head}:{relative}")
    if shown.returncode != 0:
        raise _UnreadableInputError(f"git cannot read {relative} at its head {head}")
    return shown.stdout


def _startup(manifest: bytes, family: str) -> object:
    """The family's startup block in the manifest bytes, or None when there is none."""
    return json.loads(manifest).get("startup", {}).get(family)


def input_drift(
    golden: Mapping[str, Any],
    *,
    v3_dir: Path = pilot_family.V3_DIR,
    repo_root: Path = pilot_family.REPO_ROOT,
) -> str | None:
    """Why the golden's inputs now differ from the ones committed at its recording head, if so.

    The inputs are the golden's template, each SQL seed file it applies and its family's manifest
    startup block, all under ``v3_dir`` in the git checkout at ``repo_root``. A recording head
    this clone lacks, an input its head lacks and an input git cannot read at its head are each
    reported as such, never as current.
    """
    heads = [tag[len(_HEAD_TAG) :] for tag in golden.get("tags", []) if tag.startswith(_HEAD_TAG)]
    if len(heads) != 1:
        return "no single recording head"
    head = heads[0]
    try:
        return _drift_at(golden, head, v3_dir=v3_dir, repo_root=repo_root)
    except _UnreadableInputError as unreadable:
        return str(unreadable)


def _drift_at(golden: Mapping[str, Any], head: str, *, v3_dir: Path, repo_root: Path) -> str | None:
    """``input_drift`` at the golden's one recording ``head``."""
    template = v3_dir / "templates" / f"{golden['name']}.json"
    if not template.is_file():
        return "template is missing"
    committed_template = _committed(repo_root, head, template, "template")
    if json.loads(committed_template) != json.loads(template.read_bytes()):
        return f"template not committed as it is now at its head {head}"
    for step in golden.get("seed", []):
        seed = step.get("sql")
        if seed is None:
            continue
        seed_path = v3_dir / "seeds" / str(seed)
        if not seed_path.is_file():
            return f"seed {seed} is missing"
        if _committed(repo_root, head, seed_path, f"seed {seed}") != seed_path.read_bytes():
            return f"seed {seed} not committed as it is now at its head {head}"
    family = str(golden["family"])
    manifest = v3_dir / "manifest.json"
    if _startup(_committed(repo_root, head, manifest, "manifest"), family) != _startup(
        manifest.read_bytes(), family
    ):
        return f"{family} startup not committed as it is now at its head {head}"
    return None


def stale_goldens(family: str) -> list[str]:
    """The family's template names whose manifest golden is missing or no longer current."""
    goldens = {case["name"]: case for case in pilot_family.family_cases(family)}
    stale = []
    for path in sorted((pilot_family.V3_DIR / "templates").glob(f"{family}_*.json")):
        template = json.loads(path.read_text(encoding="utf-8"))
        golden = goldens.get(template["name"])
        if golden is None:
            stale.append(f"{template['name']}: no recorded golden")
        elif _authored(golden) != template:
            stale.append(f"{template['name']}: recorded from an older template")
        elif (drift := input_drift(golden)) is not None:
            stale.append(f"{template['name']}: recorded from inputs that drifted: {drift}")
    return stale
