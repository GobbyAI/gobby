"""The CLI golden drift check covers every recording input, not only the template.

Each test builds a throwaway git checkout holding a v3 corpus directory, commits its inputs as a
recording head, and asks whether a golden tagged with that head is still current.
"""

from __future__ import annotations

import json
import subprocess
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import pytest

from tests.contracts.cli_golden_drift import input_drift

FAMILY = "cli_synthetic"
NAME = "cli_synthetic_case"
SEED = "cli_synthetic.sql"
TEMPLATE: dict[str, Any] = {
    "schema_version": 3,
    "name": NAME,
    "kind": "cli",
    "family": FAMILY,
    "invocation": {"argv": ["synthetic"], "stdin": None},
    "seed": [{"project": {}}, {"sql": SEED}],
    "mask": [],
}
STARTUP = {FAMILY: {"synthetic_only": True, "config": {"synthetic.flag": True}}}


def _git(repo: Path, *args: str) -> str:
    done = subprocess.run(
        [
            "git",
            "-C",
            str(repo),
            "-c",
            "user.name=Synthetic Recorder",
            "-c",
            "user.email=recorder@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            *args,
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    return done.stdout.strip()


def _write(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def _manifest(startup: Mapping[str, Any]) -> str:
    return json.dumps({"schema_version": 3, "cases": [f"{NAME}.json"], "startup": startup})


@pytest.fixture
def corpus(tmp_path: Path) -> tuple[Path, Path]:
    """A git checkout whose head commits one template, its seed and the family startup."""
    repo = tmp_path / "checkout"
    repo.mkdir()
    _git(repo, "init", "-q", "-b", "main")
    v3_dir = repo / "v3"
    _write(v3_dir / "templates" / f"{NAME}.json", json.dumps(TEMPLATE, indent=2))
    _write(v3_dir / "seeds" / SEED, "INSERT INTO synthetic VALUES (1);\n")
    _write(v3_dir / "manifest.json", _manifest(STARTUP))
    _git(repo, "add", "--", "v3")
    _git(repo, "commit", "-q", "-m", "synthetic recording head")
    return repo, v3_dir


def _golden(repo: Path) -> dict[str, Any]:
    return {**TEMPLATE, "tags": [f"head:{_git(repo, 'rev-parse', 'HEAD')}"]}


def test_a_golden_whose_inputs_are_committed_unchanged_at_its_head_is_current(
    corpus: tuple[Path, Path],
) -> None:
    repo, v3_dir = corpus
    assert input_drift(_golden(repo), v3_dir=v3_dir, repo_root=repo) is None


def test_a_seed_edited_after_the_recording_head_makes_the_golden_stale(
    corpus: tuple[Path, Path],
) -> None:
    repo, v3_dir = corpus
    golden = _golden(repo)
    _write(v3_dir / "seeds" / SEED, "DELETE FROM synthetic;\nINSERT INTO synthetic VALUES (1);\n")
    head = golden["tags"][0].removeprefix("head:")
    assert input_drift(golden, v3_dir=v3_dir, repo_root=repo) == (
        f"seed {SEED} not committed as it is now at its head {head}"
    )


def test_a_seed_the_recording_head_lacks_makes_the_golden_stale(
    corpus: tuple[Path, Path],
) -> None:
    repo, v3_dir = corpus
    later_seed = "cli_synthetic_later.sql"
    seeds = [*TEMPLATE["seed"], {"sql": later_seed}]
    template_path = v3_dir / "templates" / f"{NAME}.json"
    _write(template_path, json.dumps({**TEMPLATE, "seed": seeds}, indent=2))
    _git(repo, "add", "--", str(template_path))
    _git(repo, "commit", "-q", "-m", "synthetic template naming a seed it does not commit")
    golden = {**_golden(repo), "seed": seeds}
    _write(v3_dir / "seeds" / later_seed, "UPDATE synthetic SET id = 2;\n")
    _git(repo, "add", "--", "v3")
    _git(repo, "commit", "-q", "-m", "synthetic later seed")
    head = golden["tags"][0].removeprefix("head:")
    assert input_drift(golden, v3_dir=v3_dir, repo_root=repo) == (
        f"seed {later_seed} is not in its head {head}"
    )


def test_an_uncommitted_template_edit_makes_the_golden_stale(
    corpus: tuple[Path, Path],
) -> None:
    repo, v3_dir = corpus
    golden = _golden(repo)
    edited = {**TEMPLATE, "invocation": {"argv": ["synthetic", "--json"], "stdin": None}}
    _write(v3_dir / "templates" / f"{NAME}.json", json.dumps(edited, indent=2))
    golden["invocation"] = edited["invocation"]
    head = golden["tags"][0].removeprefix("head:")
    assert input_drift(golden, v3_dir=v3_dir, repo_root=repo) == (
        f"template not committed as it is now at its head {head}"
    )


def test_a_family_startup_change_after_the_recording_head_makes_the_golden_stale(
    corpus: tuple[Path, Path],
) -> None:
    repo, v3_dir = corpus
    golden = _golden(repo)
    changed = {FAMILY: {**STARTUP[FAMILY], "config": {"synthetic.flag": False}}}
    _write(v3_dir / "manifest.json", _manifest(changed))
    head = golden["tags"][0].removeprefix("head:")
    assert input_drift(golden, v3_dir=v3_dir, repo_root=repo) == (
        f"{FAMILY} startup not committed as it is now at its head {head}"
    )


def test_another_family_startup_change_leaves_the_golden_current(
    corpus: tuple[Path, Path],
) -> None:
    repo, v3_dir = corpus
    golden = _golden(repo)
    _write(v3_dir / "manifest.json", _manifest({**STARTUP, "cli_other": {"config": {}}}))
    assert input_drift(golden, v3_dir=v3_dir, repo_root=repo) is None


def test_a_head_that_is_not_in_the_checkout_is_reported_as_not_in_this_clone(
    corpus: tuple[Path, Path],
) -> None:
    repo, v3_dir = corpus
    absent = "0" * 40
    golden = {**TEMPLATE, "tags": [f"head:{absent}"]}
    assert input_drift(golden, v3_dir=v3_dir, repo_root=repo) == (
        f"recording head {absent} is not in this clone"
    )


def test_a_template_the_present_head_lacks_is_reported_as_not_in_its_head(
    corpus: tuple[Path, Path],
) -> None:
    repo, v3_dir = corpus
    _git(repo, "rm", "-q", "--cached", "--", f"v3/templates/{NAME}.json")
    _git(repo, "commit", "-q", "-m", "synthetic head without the template")
    golden = _golden(repo)
    head = golden["tags"][0].removeprefix("head:")
    assert input_drift(golden, v3_dir=v3_dir, repo_root=repo) == (
        f"template is not in its head {head}"
    )


def test_a_template_git_cannot_read_at_a_present_head_stays_stale(
    corpus: tuple[Path, Path],
) -> None:
    repo, v3_dir = corpus
    golden = _golden(repo)
    head = golden["tags"][0].removeprefix("head:")
    blob = _git(repo, "rev-parse", f"{head}:v3/templates/{NAME}.json")
    (repo / ".git" / "objects" / blob[:2] / blob[2:]).unlink()
    assert input_drift(golden, v3_dir=v3_dir, repo_root=repo) == (
        f"git cannot read v3/templates/{NAME}.json at its head {head}"
    )


@pytest.mark.parametrize("tags", [[], ["head:aaaa", "head:bbbb"]], ids=["none", "two"])
def test_a_golden_without_one_recording_head_is_stale(
    corpus: tuple[Path, Path], tags: list[str]
) -> None:
    repo, v3_dir = corpus
    golden = {**TEMPLATE, "tags": tags}
    assert input_drift(golden, v3_dir=v3_dir, repo_root=repo) == "no single recording head"


def test_a_seed_missing_from_the_corpus_makes_the_golden_stale(
    corpus: tuple[Path, Path],
) -> None:
    repo, v3_dir = corpus
    golden = _golden(repo)
    (v3_dir / "seeds" / SEED).unlink()
    assert input_drift(golden, v3_dir=v3_dir, repo_root=repo) == f"seed {SEED} is missing"
