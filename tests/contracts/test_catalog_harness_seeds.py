"""File and symlink seeds with fixed mtimes, and the loader's new seed steps and git_delta channel."""

from __future__ import annotations

import json
import os
from collections.abc import Callable
from datetime import UTC, datetime
from functools import partial
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import corpus_v3
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_v3_seeds import (
    FILE_SEED_KINDS,
    SEED_KINDS,
    SeedError,
    apply_file_seed,
)

pytestmark = pytest.mark.unit

FIRST = "2026-01-02T03:04:05+00:00"
SECOND = "2026-02-03T04:05:06+00:00"


def _epoch(text: str) -> float:
    return datetime.fromisoformat(text).astimezone(UTC).timestamp()


def _seed_refusal(call: Callable[[], object]) -> str | None:
    try:
        call()
    except SeedError as error:
        return str(error)
    return None


def test_a_file_seed_writes_its_text_with_the_fixed_mtime(tmp_path: Path) -> None:
    checkout = tmp_path / "checkout"
    body = {"path": "notes/plan.md", "text": "synthetic\n", "mtime": FIRST}
    written = apply_file_seed("file", body, checkout=checkout)
    target = checkout / "notes" / "plan.md"
    assert written == target, f"the seed answered {written}"
    assert target.is_file() and target.read_text() == "synthetic\n", "the text differs"
    assert os.lstat(target).st_mtime == _epoch(FIRST), "the mtime differs"


def test_a_symlink_seed_sets_the_links_own_mtime_and_not_its_targets(tmp_path: Path) -> None:
    checkout = tmp_path / "checkout"
    real = {"path": "plans/real.md", "text": "synthetic\n", "mtime": FIRST}
    apply_file_seed("file", real, checkout=checkout)
    link_body = {"path": "plans/link.md", "target": "real.md", "mtime": SECOND}
    written = apply_file_seed("symlink", link_body, checkout=checkout)
    link = checkout / "plans" / "link.md"
    assert written == link and link.is_symlink(), "no symlink was written"
    assert os.readlink(link) == "real.md", "the link target is not written as given"
    assert os.lstat(link).st_mtime == _epoch(SECOND), "the link's own mtime differs"
    assert os.stat(link).st_mtime == _epoch(FIRST), "the link's target mtime moved"


def test_seeds_outside_the_checkout_or_without_an_aware_mtime_are_refused(tmp_path: Path) -> None:
    checkout = tmp_path / "checkout"
    accepted = {"path": "kept.md", "text": "kept\n", "mtime": FIRST}
    written = _seed_refusal(lambda: apply_file_seed("file", accepted, checkout=checkout))
    assert written is None and (checkout / "kept.md").is_file(), f"a valid seed: {written}"
    refused: dict[str, tuple[str, dict[str, Any], str]] = {
        "an escaping path": (
            "file",
            {"path": "../escape.md", "text": "x", "mtime": FIRST},
            "outside",
        ),
        "an absolute path": (
            "file",
            {"path": str(tmp_path / "abs.md"), "text": "x", "mtime": FIRST},
            "outside",
        ),
        "an escaping target": (
            "symlink",
            {"path": "out.md", "target": "../../x", "mtime": FIRST},
            "outside",
        ),
        "no mtime": ("file", {"path": "late.md", "text": "x"}, "mtime"),
        "a naive mtime": (
            "file",
            {"path": "late.md", "text": "x", "mtime": "2026-01-02T03:04:05"},
            "naive",
        ),
        "an unknown kind": ("socket", {"path": "s.md", "mtime": FIRST}, "kind"),
    }
    for what, (kind, body, word) in refused.items():
        refusal = _seed_refusal(partial(apply_file_seed, kind, body, checkout=checkout))
        assert refusal is not None and word in refusal, f"{what}: {refusal}"
    left = _left_files(tmp_path)
    assert left == ["kept.md"], f"a refused seed left files: {left}"


def _left_files(root: Path) -> list[str]:
    """The names of the files and symlinks a seed left under ``root``."""
    return sorted(path.name for path in root.rglob("*") if path.is_symlink() or path.is_file())


def _leaky_seed(checkout: Path) -> None:
    """A seed double that leaves a dangling symlink behind before it refuses."""
    checkout.mkdir(parents=True, exist_ok=True)
    (checkout / "dangling.md").symlink_to("missing.md")
    raise SeedError("a synthetic seed refusal")


def test_the_leftover_check_sees_a_dangling_symlink_a_refused_seed_left(tmp_path: Path) -> None:
    refusal = _seed_refusal(partial(_leaky_seed, tmp_path / "checkout"))
    assert refusal is not None, "the leaky seed double did not refuse"
    left = _left_files(tmp_path)
    assert left == ["dangling.md"], f"the leftover check missed a dangling symlink: {left}"


def test_a_pre_1970_fractional_mtime_is_set_to_the_exact_nanosecond(tmp_path: Path) -> None:
    checkout = tmp_path / "checkout"
    body = {"path": "old.md", "text": "synthetic\n", "mtime": "1969-12-31T23:59:59.250000+00:00"}
    written = apply_file_seed("file", body, checkout=checkout)
    found = os.lstat(written).st_mtime_ns
    assert found == -750_000_000, f"the pre-1970 mtime is {found} ns, not -750000000"


def _corpus(root: Path, *, seed: list[Any] | None = None, effects: list[Any] | None = None) -> Path:
    case: dict[str, Any] = {
        "schema_version": 3,
        "name": "synthetic_seeded",
        "kind": "http",
        "family": "synthetic",
        "backend": "up",
        "credential": "none",
        "ledger_key": "HTTP GET /api/synthetic",
        "request": {
            "method": "GET",
            "path": "/api/synthetic",
            "query": {},
            "headers": {},
            "body": None,
        },
    }
    if seed is not None:
        case["seed"] = seed
    case["response"] = {"status": 200, "headers": {}, "body": None}
    if effects is not None:
        case["side_effects"] = effects
    case["mask"] = []
    manifest = {
        "schema_version": 3,
        "cases": ["synthetic_seeded.json"],
        "families": {"synthetic": {"parity": "proxy", "origin": "python"}},
    }
    root.mkdir(parents=True)
    (root / "manifest.json").write_text(json.dumps(manifest))
    (root / "synthetic_seeded.json").write_text(json.dumps(case))
    return root


def _load_refusal(root: Path) -> str | None:
    try:
        corpus_v3.load_cases(root)
    except CorpusError as error:
        return str(error)
    return None


def test_the_loader_accepts_file_and_symlink_seeds_and_the_new_git_step_keys(
    tmp_path: Path,
) -> None:
    control = _load_refusal(_corpus(tmp_path / "control", seed=[{"project": {}}, {"git": "x"}]))
    assert control is None, f"the control case is refused: {control}"
    assert FILE_SEED_KINDS <= SEED_KINDS, f"the seed kinds are {sorted(SEED_KINDS)}"
    files = [
        {"project": {}},
        {"file": {"path": "plans/real.md", "text": "synthetic\n", "mtime": FIRST}},
        {"symlink": {"path": "plans/link.md", "target": "real.md", "mtime": FIRST}},
    ]
    refusal = _load_refusal(_corpus(tmp_path / "files", seed=files))
    assert refusal is None, f"the loader refused file and symlink seeds: {refusal}"
    git = {
        "git": "synthetic",
        "staged": {"c.txt": "c\n"},
        "removed": ["b.txt"],
        "origin": {"dir": "origins/synthetic", "push": {"trunk": "trunk"}, "hooks": {}},
        "hooks": {"pre-commit": "#!/bin/sh\nexit 1\n"},
    }
    refusal = _load_refusal(_corpus(tmp_path / "git", seed=[{"project": {}}, git]))
    assert refusal is None, f"the loader refused the new git step keys: {refusal}"


def test_the_loader_accepts_a_git_delta_effect_that_names_its_repositories(tmp_path: Path) -> None:
    listed = [{"channel": "git_delta", "match": {"repos": ["checkout", "wt-side"]}}]
    refusal = _load_refusal(_corpus(tmp_path / "listed", effects=listed))
    assert refusal is None, f"the loader refused a git_delta effect: {refusal}"
    for what, match in {
        "no repos": {},
        "an empty list": {"repos": []},
        "an absolute path": {"repos": ["/tmp/elsewhere"]},
        "an escaping path": {"repos": ["../elsewhere"]},
        "a non-list": {"repos": "checkout"},
    }.items():
        effect = [{"channel": "git_delta", "match": match}]
        refusal = _load_refusal(_corpus(tmp_path / what.replace(" ", "-"), effects=effect))
        assert refusal is not None and "repos" in refusal, f"{what} loads: {refusal}"
