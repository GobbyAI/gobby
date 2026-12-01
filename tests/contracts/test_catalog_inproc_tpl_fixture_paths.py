"""The catalog_tpl fixture writers keep every entry beneath their temporary root.

A fixture tree's paths are install-relative. ``write_tree``, ``generate_tree``, the ``rule_sync``
target and the sync runner's ``unreadable`` step refuse, before touching anything, a path that
leaves the root by ``..``, by being absolute, or through a symlink inside the root that points
outside it.
"""

from __future__ import annotations

import stat
import tempfile
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path

import pytest

from tests.contracts.catalog.catalog_tpl import dryrun, fixture_tree, targets

pytestmark = pytest.mark.unit

REFUSED = "outside the fixture root"


@pytest.fixture
def layout(tmp_path: Path) -> tuple[Path, Path]:
    """A fixture root and a sibling outside directory holding a victim file."""
    root = tmp_path / "root"
    outside = tmp_path / "outside"
    root.mkdir()
    outside.mkdir()
    (outside / "victim.txt").write_text("kept", encoding="utf-8")
    (root / "link").symlink_to(outside, target_is_directory=True)
    return root, outside


def _escaping(kind: str, outside: Path) -> str:
    """A path naming ``outside/victim.txt`` by ``..``, absolutely, or through ``root/link``."""
    return {
        "dotdot": "../outside/victim.txt",
        "absolute": str(outside / "victim.txt"),
        "symlink": "link/victim.txt",
    }[kind]


@pytest.mark.parametrize("kind", ["dotdot", "absolute", "symlink"])
def test_write_tree_refuses_an_escaping_write_before_writing_anything(
    layout: tuple[Path, Path], kind: str
) -> None:
    root, outside = layout
    escaping = _escaping(kind, outside)
    with pytest.raises(ValueError, match=REFUSED):
        fixture_tree.write_tree(root, {"kept/valid.txt": "valid", escaping: "overwritten"})
    assert (outside / "victim.txt").read_text(encoding="utf-8") == "kept"
    assert not (root / "kept").exists(), "a valid entry was written before the refusal"


@pytest.mark.parametrize("kind", ["dotdot", "absolute", "symlink"])
def test_write_tree_refuses_an_escaping_removal_before_removing_anything(
    layout: tuple[Path, Path], kind: str
) -> None:
    root, outside = layout
    (root / "present.txt").write_text("present", encoding="utf-8")
    escaping = _escaping(kind, outside)
    with pytest.raises(ValueError, match=REFUSED):
        fixture_tree.write_tree(root, {"present.txt": None, escaping: None})
    assert (outside / "victim.txt").exists(), "an outside file was unlinked"
    assert (root / "present.txt").exists(), "a valid entry was removed before the refusal"


def test_write_tree_refuses_the_root_itself(layout: tuple[Path, Path]) -> None:
    root, _ = layout
    with pytest.raises(ValueError, match=REFUSED):
        fixture_tree.write_tree(root, {".": None})
    assert root.is_dir()


def test_write_tree_still_writes_and_removes_nested_entries(layout: tuple[Path, Path]) -> None:
    root, _ = layout
    fixture_tree.write_tree(root, {"a/b/c.yaml": "text", "gone.txt": "x"})
    fixture_tree.write_tree(root, {"gone.txt": None, "a/./b/d.yaml": "more"})
    assert (root / "a/b/c.yaml").read_text(encoding="utf-8") == "text"
    assert (root / "a/b/d.yaml").read_text(encoding="utf-8") == "more"
    assert not (root / "gone.txt").exists()


@pytest.mark.parametrize("kind", ["dotdot", "absolute"])
def test_generate_tree_refuses_an_escaping_write(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, kind: str
) -> None:
    scratch = tmp_path / "scratch"
    scratch.mkdir()
    # The generator's temporary root lands in ``scratch``, so ``..`` names ``scratch`` itself.
    monkeypatch.setattr(tempfile, "tempdir", str(scratch))
    target = scratch / "escaped.txt" if kind == "dotdot" else tmp_path / "escaped.txt"
    escaping = "../escaped.txt" if kind == "dotdot" else str(target)
    with pytest.raises(ValueError, match=REFUSED):
        dryrun.generate_tree({escaping: "overwritten"})
    assert not target.exists(), "the generator wrote outside its temporary root"


@pytest.mark.parametrize("kind", ["dotdot", "absolute", "symlink"])
def test_make_unreadable_refuses_an_escaping_chmod_before_changing_any_mode(
    layout: tuple[Path, Path], kind: str
) -> None:
    root, outside = layout
    (root / "inside.txt").write_text("inside", encoding="utf-8")
    victim = outside / "victim.txt"
    victim_mode = stat.S_IMODE(victim.stat().st_mode)
    inside_mode = stat.S_IMODE((root / "inside.txt").stat().st_mode)
    escaping = _escaping(kind, outside)
    with pytest.raises(ValueError, match=REFUSED):
        fixture_tree.make_unreadable(root, ["inside.txt", escaping])
    assert stat.S_IMODE(victim.stat().st_mode) == victim_mode, "an outside mode changed"
    assert stat.S_IMODE((root / "inside.txt").stat().st_mode) == inside_mode


def test_make_unreadable_clears_the_mode_of_an_inside_file(layout: tuple[Path, Path]) -> None:
    root, _ = layout
    (root / "dir").mkdir()
    (root / "dir/file.txt").write_text("x", encoding="utf-8")
    try:
        fixture_tree.make_unreadable(root, ["dir/file.txt"])
        assert stat.S_IMODE((root / "dir/file.txt").stat().st_mode) == 0
    finally:
        (root / "dir/file.txt").chmod(0o644)


@pytest.mark.parametrize("kind", ["dotdot", "absolute", "symlink"])
def test_rule_sync_refuses_an_escaping_rule_file_before_writing_it(
    layout: tuple[Path, Path], monkeypatch: pytest.MonkeyPatch, kind: str
) -> None:
    root, outside = layout

    @contextmanager
    def fixed_scratch(prefix: str = "") -> Iterator[str]:
        """The layout's root in place of the target's fresh temporary directory."""
        yield str(root)

    monkeypatch.setattr(tempfile, "TemporaryDirectory", fixed_scratch)
    escaping = _escaping(kind, outside)
    with pytest.raises(ValueError, match=REFUSED):
        targets.dryrun_targets()["rule_sync"]("rules: {}\n", relative=escaping)
    assert (outside / "victim.txt").read_text(encoding="utf-8") == "kept"
    assert not (outside / "group").exists(), "a parent directory was made outside the root"
