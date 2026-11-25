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
