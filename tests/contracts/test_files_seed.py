"""The files seed writes bytes, symlinks and modes under its root, and refuses any other place."""

from __future__ import annotations

import base64
import stat
from pathlib import Path
from typing import Any

from tests.contracts import recorder_v3, recorder_v3_case, recorder_v3_seeds
from tests.contracts.pilot_format_cases import FAMILY, _case, _load
from tests.contracts.recorder_v3_files_seed import (
    FILES_SEED_KIND,
    FilesSeedError,
    apply_files_seed,
)

CASE = "files_hub_seed_probe"
PNG = b"\x89PNG\r\n\x1a\n"


def _roots(tmp_path: Path) -> tuple[Path, Path, Path]:
    run_root = tmp_path / "run"
    files_home = run_root / ".gobby-home" / "files"
    checkout = run_root / ".gobby-home" / "projects" / CASE
    files_home.mkdir(parents=True)
    checkout.mkdir(parents=True)
    return run_root, files_home, checkout


def _apply(tmp_path: Path, step: dict[str, Any]) -> tuple[list[str], Path, Path]:
    run_root, files_home, checkout = _roots(tmp_path)
    written = apply_files_seed(
        step, files_home=files_home, checkout=checkout, run_root=run_root, case_name=CASE
    )
    return written, files_home, checkout


def _refusal(tmp_path: Path, step: dict[str, Any], *, checkout: bool = True) -> str | None:
    run_root, files_home, case_checkout = _roots(tmp_path)
    try:
        apply_files_seed(
            step,
            files_home=files_home,
            checkout=case_checkout if checkout else None,
            run_root=run_root,
            case_name=CASE,
        )
    except FilesSeedError as error:
        return str(error)
    return None


def test_files_seed_writes_text_bytes_and_a_symlink_in_order(tmp_path: Path) -> None:
    step = {
        "root": "files_home",
        "entries": [
            {"path": "USER.md", "text": "profile\n"},
            {"path": "a/b/pixel.png", "base64": base64.b64encode(PNG).decode()},
            {"path": "a/link.png", "symlink": "b/pixel.png"},
        ],
    }
    written, files_home, _checkout = _apply(tmp_path, step)
    found = (
        written,
        (files_home / "USER.md").read_bytes() if (files_home / "USER.md").is_file() else None,
        (files_home / "a/b/pixel.png").read_bytes()
        if (files_home / "a/b/pixel.png").is_file()
        else None,
        (files_home / "a/link.png").readlink().as_posix()
        if (files_home / "a/link.png").is_symlink()
        else None,
    )
    assert found == (
        ["USER.md", "a/b/pixel.png", "a/link.png"],
        b"profile\n",
        PNG,
        "b/pixel.png",
    ), f"the files seed wrote (paths, text, bytes, link target) {found}"


def test_files_seed_writes_under_the_checkout_with_its_mode(tmp_path: Path) -> None:
    step = {"root": "checkout", "entries": [{"path": "locked.txt", "text": "x", "mode": "000"}]}
    written, _files_home, checkout = _apply(tmp_path, step)
    target = checkout / "locked.txt"
    mode = stat.S_IMODE(target.lstat().st_mode) if target.exists() else None
    assert (written, mode) == (["locked.txt"], 0), (
        f"the checkout seed wrote {written} with mode {mode}"
    )


def test_files_seed_refuses_every_place_outside_its_roots(tmp_path: Path) -> None:
    steps = {
        "dotdot": {"root": "files_home", "entries": [{"path": "../escape.txt", "text": "x"}]},
        "absolute": {"root": "files_home", "entries": [{"path": "/tmp/escape.txt", "text": "x"}]},
        "link_out": {
            "root": "checkout",
            "entries": [{"path": "out", "symlink": "../../../../outside-run"}],
        },
        "unknown_root": {"root": "home", "entries": [{"path": "x.txt", "text": "x"}]},
        "two_payloads": {
            "root": "files_home",
            "entries": [{"path": "x.txt", "text": "x", "base64": "eA=="}],
        },
        "bad_base64": {"root": "files_home", "entries": [{"path": "x.bin", "base64": "e"}]},
        "bad_mode": {"root": "files_home", "entries": [{"path": "x", "text": "x", "mode": "9"}]},
    }
    refused = {label: _refusal(tmp_path / label, step) is not None for label, step in steps.items()}
    no_checkout = _refusal(
        tmp_path / "no_checkout",
        {"root": "checkout", "entries": [{"path": "x.txt", "text": "x"}]},
        checkout=False,
    )
    refused["no_checkout"] = no_checkout is not None
    assert refused == dict.fromkeys(refused, True), f"the files seed refuses {refused}"


def test_files_is_a_per_case_seed_kind() -> None:
    found = (
        FILES_SEED_KIND in recorder_v3_seeds.SEED_KINDS,
        FILES_SEED_KIND in recorder_v3_case.PILOT_SEED_KINDS,
    )
    assert found == (True, True), f"the files kind is (a seed kind, a per-case kind) {found}"


def test_the_seed_runner_leaves_a_files_step_to_the_per_case_seeds() -> None:
    step = {FILES_SEED_KIND: {"root": "files_home", "entries": [{"path": "x", "text": "x"}]}}
    # No step here is SQL, so the run database is never dialled.
    run = recorder_v3.RunDatabase(name="unused", url="unused", base_url="unused")
    refusal: str | None = None
    try:
        recorder_v3.apply_seed(run, [step])
    except recorder_v3.RecorderError as error:
        refusal = str(error)
    assert refusal is None, f"the seed runner refuses a files step: {refusal}"


def test_an_unborn_git_history_loads_and_an_unborn_one_listing_shas_does_not(
    tmp_path: Path,
) -> None:
    case = _case("pilot_probe_unborn")
    histories = {
        "unborn": {"git_histories": {"unborn": {"commits": [], "expected_shas": []}}},
        "unborn_with_sha": {
            "git_histories": {"unborn": {"commits": [], "expected_shas": ["0" * 40]}}
        },
    }
    found = {
        label: isinstance(_load(tmp_path / label, [case], startup={FAMILY: startup}), list)
        for label, startup in histories.items()
    }
    assert found == {"unborn": True, "unborn_with_sha": False}, (
        f"the manifest loads (an unborn history, an unborn history listing a sha) {found}"
    )


UNDER_LINK = "link/sub/file.txt"


def _link_steps() -> dict[str, dict[str, Any]]:
    """Steps that place an entry beneath a symlink entry of the same step, in both orders."""
    link = {"path": "link", "symlink": "../../elsewhere"}
    beneath = {"path": UNDER_LINK, "text": "x"}
    return {
        "symlink_first": {"root": "files_home", "entries": [link, beneath]},
        "symlink_after": {"root": "files_home", "entries": [beneath, link]},
    }


def _tree(root: Path) -> list[str]:
    """Every path under ``root``, symlinks included and not followed."""
    return sorted(path.relative_to(root).as_posix() for path in root.rglob("*"))


def _apply_under_link(
    tmp_path: Path, step: dict[str, Any]
) -> tuple[tuple[str, str] | None, list[str], list[str]]:
    """Apply ``step`` with the link's target made inside the run root; report what it left."""
    run_root, files_home, checkout = _roots(tmp_path)
    elsewhere = run_root / "elsewhere"
    elsewhere.mkdir()
    outcome: tuple[str, str] | None = None
    try:
        apply_files_seed(
            step, files_home=files_home, checkout=checkout, run_root=run_root, case_name=CASE
        )
    except (FilesSeedError, OSError) as error:
        outcome = (type(error).__name__, str(error))
    return outcome, _tree(files_home), _tree(elsewhere)


def test_a_files_seed_entry_under_its_own_symlink_entry_is_refused_in_either_order(
    tmp_path: Path,
) -> None:
    found: dict[str, tuple[str, bool, bool] | None] = {}
    for label, step in _link_steps().items():
        outcome, _files, _elsewhere = _apply_under_link(tmp_path / label, step)
        found[label] = (
            None
            if outcome is None
            else (outcome[0], CASE in outcome[1], repr(UNDER_LINK) in outcome[1])
        )
    expected = ("FilesSeedError", True, True)
    assert found == dict.fromkeys(found, expected), (
        "a step with an entry under its own symlink is refused as (error, names the case, "
        f"names the path) {found}"
    )


def test_a_refused_symlink_step_writes_nothing_and_a_plain_directory_step_still_writes(
    tmp_path: Path,
) -> None:
    found: dict[str, tuple[list[str], list[str]]] = {}
    for label, step in _link_steps().items():
        _outcome, files, elsewhere = _apply_under_link(tmp_path / label, step)
        found[label] = (files, elsewhere)
    # The link's path is a string prefix of the directory's path, but not a path ancestor.
    plain = {
        "root": "files_home",
        "entries": [
            {"path": "lin", "symlink": "linked/sub"},
            {"path": "linked/sub/file.txt", "text": "x"},
        ],
    }
    written, files_home, _checkout = _apply(tmp_path / "plain_directory", plain)
    found["plain_directory"] = (written, _tree(files_home))
    assert found == {
        "symlink_first": ([], []),
        "symlink_after": ([], []),
        "plain_directory": (
            ["lin", "linked/sub/file.txt"],
            ["lin", "linked", "linked/sub", "linked/sub/file.txt"],
        ),
    }, f"the refused steps left (files home, link target) and the plain step wrote {found}"


def _link_spelling_steps() -> dict[str, tuple[dict[str, Any], str]]:
    """Steps that reach through their own symlink entry by another spelling, with the path the
    refusal names: a case variant of the link's path, and an entry at the link's own path."""
    link = {"path": "link", "symlink": "../../elsewhere"}
    variant = {"path": "Link", "symlink": "../../elsewhere"}
    return {
        "case_variant_first": (
            {"root": "files_home", "entries": [variant, {"path": UNDER_LINK, "text": "x"}]},
            UNDER_LINK,
        ),
        "case_variant_after": (
            {"root": "files_home", "entries": [{"path": UNDER_LINK, "text": "x"}, variant]},
            UNDER_LINK,
        ),
        "same_path_first": (
            {"root": "files_home", "entries": [link, {"path": "link", "text": "x"}]},
            "link",
        ),
        "same_path_after": (
            {"root": "files_home", "entries": [{"path": "link", "text": "x"}, link]},
            "link",
        ),
    }


def test_a_step_reaching_its_own_symlink_by_another_spelling_is_refused_and_writes_nothing(
    tmp_path: Path,
) -> None:
    found: dict[str, tuple[str | None, bool, bool, list[str], list[str]]] = {}
    for label, (step, named) in _link_spelling_steps().items():
        outcome, files, elsewhere = _apply_under_link(tmp_path / label, step)
        found[label] = (
            None if outcome is None else outcome[0],
            outcome is not None and CASE in outcome[1],
            outcome is not None and repr(named) in outcome[1],
            files,
            elsewhere,
        )
    expected: tuple[str | None, bool, bool, list[str], list[str]] = (
        "FilesSeedError",
        True,
        True,
        [],
        [],
    )
    assert found == dict.fromkeys(found, expected), (
        "a step reaching its own symlink by a case variant or at the link's own path is refused "
        f"as (error, names the case, names the path, files home, link target) {found}"
    )


def test_a_later_step_writing_through_an_earlier_steps_final_symlink_is_refused(
    tmp_path: Path,
) -> None:
    # A final symlink that a separate earlier step (or checkout setup) left at the entry's path
    # must not carry the write, or its mode, to the link's target outside the root.
    found: dict[str, tuple[bool, str | None, str | None, list[str]]] = {}
    for label, existing in (("existing_target", True), ("dangling_target", False)):
        run_root, files_home, checkout = _roots(tmp_path / label)
        elsewhere = run_root / "elsewhere"
        elsewhere.mkdir()
        outside = elsewhere / "out.txt"
        if existing:
            outside.write_text("kept")
            outside.chmod(0o644)
        first = {
            "root": "files_home",
            "entries": [{"path": "link", "symlink": "../../elsewhere/out.txt"}],
        }
        second = {"root": "files_home", "entries": [{"path": "link", "text": "x", "mode": "600"}]}
        apply_files_seed(
            first, files_home=files_home, checkout=checkout, run_root=run_root, case_name=CASE
        )
        message = _refused_message(
            second, files_home=files_home, checkout=checkout, run_root=run_root
        )
        named = message is not None and CASE in message and repr("link") in message
        kept = outside.read_text() if outside.exists() else None
        mode = oct(stat.S_IMODE(outside.stat().st_mode)) if outside.exists() else None
        found[label] = (named, kept, mode, _tree(elsewhere))
    assert found == {
        "existing_target": (True, "kept", "0o644", ["out.txt"]),
        "dangling_target": (True, None, None, []),
    }, f"a write through an earlier final symlink left (refused, bytes, mode, target) {found}"


def _refused_message(
    step: dict[str, Any], *, files_home: Path, checkout: Path, run_root: Path
) -> str | None:
    try:
        apply_files_seed(
            step, files_home=files_home, checkout=checkout, run_root=run_root, case_name=CASE
        )
    except FilesSeedError as error:
        return str(error)
    return None
