"""Git delta commit identities for catalog record and replay."""

from __future__ import annotations

import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest

from tests.contracts.catalog.daemon_cases import case_boundary, git_delta_items
from tests.contracts.recorder_v3_git import GitHistoryError
from tests.contracts.recorder_v3_support import RecorderError

pytestmark = pytest.mark.unit


def git(repo: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(repo), *args],
        check=True,
        capture_output=True,
        text=True,
        env={
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "Synthetic Author",
            "GIT_AUTHOR_EMAIL": "author@example.test",
            "GIT_COMMITTER_NAME": "Synthetic Committer",
            "GIT_COMMITTER_EMAIL": "committer@example.test",
        },
    )
    return result.stdout.strip()


@pytest.fixture
def repo(tmp_path: Path) -> Path:
    git(tmp_path, "init", "-b", "trunk")
    git(tmp_path, "commit", "--allow-empty", "-m", "Synthetic base")
    return tmp_path


def test_git_delta_names_created_commits_and_preserves_topology(repo: Path) -> None:
    first_parent = git(repo, "rev-parse", "HEAD")
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"], "new_commits": "ordinal"}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)

    git(repo, "commit", "--allow-empty", "-m", "Synthetic first")
    git(repo, "commit", "--allow-empty", "-m", "Synthetic second")
    git(repo, "branch", "synthetic-copy")
    tree = git(repo, "rev-parse", "HEAD^{tree}")

    items = git_delta_items(daemon, effect, before[0], repo)

    assert items == [
        {
            "repo": "checkout",
            "delta": {
                "head": {
                    "before": {"ref": "refs/heads/trunk", "sha": first_parent},
                    "after": {"ref": "refs/heads/trunk", "sha": "<new-commit-1>"},
                },
                "refs": {
                    "added": {"refs/heads/synthetic-copy": "<new-commit-1>"},
                    "changed": {
                        "refs/heads/trunk": {"before": first_parent, "after": "<new-commit-1>"}
                    },
                },
                "commits": {
                    "<new-commit-1>": {
                        "tree": tree,
                        "parents": ["<new-commit-2>"],
                        "message": "Synthetic second",
                    },
                    "<new-commit-2>": {
                        "tree": tree,
                        "parents": [first_parent],
                        "message": "Synthetic first",
                    },
                },
            },
        }
    ]


def test_git_delta_keeps_preexisting_commits_even_when_their_refs_move(repo: Path) -> None:
    base = git(repo, "rev-parse", "HEAD")
    git(repo, "commit", "--allow-empty", "-m", "Synthetic newer")
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"], "new_commits": "ordinal"}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)
    git(repo, "checkout", "--detach", base)

    delta = git_delta_items(daemon, effect, before[0], repo)[0]["delta"]

    assert delta["head"]["after"] == {"ref": None, "sha": base}
    assert "commits" not in delta


def test_git_delta_compares_equivalent_histories_and_detects_extra_commits(repo: Path) -> None:
    base = git(repo, "rev-parse", "HEAD")
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"], "new_commits": "ordinal"}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]

    git(repo, "commit", "--allow-empty", "-m", "Synthetic first")
    git(repo, "commit", "--allow-empty", "--date=2026-01-01T00:00:01Z", "-m", "Synthetic second")
    first_sha = git(repo, "rev-parse", "HEAD")
    first = git_delta_items(daemon, effect, before, repo)

    git(repo, "checkout", "-B", "trunk", base)
    git(repo, "commit", "--allow-empty", "-m", "Synthetic first")
    with_missing = git_delta_items(daemon, effect, before, repo)
    git(repo, "commit", "--allow-empty", "--date=2026-01-01T00:00:02Z", "-m", "Synthetic second")
    second_sha = git(repo, "rev-parse", "HEAD")
    second = git_delta_items(daemon, effect, before, repo)
    git(repo, "commit", "--allow-empty", "-m", "Synthetic extra")
    with_extra = git_delta_items(daemon, effect, before, repo)

    assert first_sha != second_sha
    assert first == second
    assert first != with_extra
    assert first != with_missing
    assert len(first[0]["delta"]["commits"]) == 2
    assert len(with_missing[0]["delta"]["commits"]) == 1


def test_git_delta_names_annotated_tags_and_ids_in_refs_and_messages(repo: Path) -> None:
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"], "new_commits": "ordinal"}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]
    git(repo, "commit", "--allow-empty", "-m", "Synthetic first")
    first = git(repo, "rev-parse", "HEAD")
    git(repo, "branch", f"synthetic-ref-{first[:12]}")
    git(repo, "tag", "-a", "synthetic-tag", "-m", "Synthetic annotation")
    six, seven = first[:6], first[:7]
    message = f"Synthetic follow-up to {first}, {six}, and {seven}"
    git(repo, "commit", "--allow-empty", "-m", message)
    (repo / f"synthetic-six-{six}").touch()
    (repo / f"synthetic-seven-{seven}").touch()

    delta = git_delta_items(daemon, effect, before, repo)[0]["delta"]

    assert delta["refs"]["added"] == {
        "refs/heads/synthetic-ref-<new-commit-2>": "<new-commit-2>",
        "refs/tags/synthetic-tag": "<new-tag-1>",
    }
    assert delta["status"]["after"] == [
        "?? synthetic-seven-<new-commit-2>",
        f"?? synthetic-six-{six}",
    ]
    assert delta["tags"] == {"<new-tag-1>": {"target": "<new-commit-2>"}}
    assert delta["commits"]["<new-commit-1>"]["message"] == (
        f"Synthetic follow-up to <new-commit-2>, {six}, and <new-commit-2>"
    )


def test_git_delta_preserves_both_parents_of_a_merge_commit(repo: Path) -> None:
    base = git(repo, "rev-parse", "HEAD")
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"], "new_commits": "ordinal"}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]
    git(repo, "checkout", "-b", "synthetic-side")
    git(repo, "commit", "--allow-empty", "-m", "Synthetic side")
    git(repo, "checkout", "trunk")
    git(repo, "merge", "--no-ff", "-m", "Synthetic merge", "synthetic-side")
    tree = git(repo, "rev-parse", "HEAD^{tree}")

    delta = git_delta_items(daemon, effect, before, repo)[0]["delta"]

    assert delta["commits"]["<new-commit-1>"] == {
        "tree": tree,
        "parents": [base, "<new-commit-2>"],
        "message": "Synthetic merge",
    }


def test_git_delta_refuses_equivalent_abbreviations_in_ref_keys(repo: Path) -> None:
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"], "new_commits": "ordinal"}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]
    git(repo, "commit", "--allow-empty", "-m", "Synthetic branch tip")
    sha = git(repo, "rev-parse", "HEAD")
    git(repo, "branch", f"synthetic-ref-{sha[:7]}")
    git(repo, "branch", f"synthetic-ref-{sha[:12]}")

    with pytest.raises(RecorderError, match="Git delta keys collide") as error:
        git_delta_items(daemon, effect, before, repo)

    assert error.value.__cause__ is None


def test_git_delta_refuses_an_annotated_tree_tag_with_the_git_cause(repo: Path) -> None:
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"], "new_commits": "ordinal"}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]
    tree = git(repo, "rev-parse", "HEAD^{tree}")
    git(repo, "tag", "-a", "synthetic-tree-tag", tree, "-m", "Synthetic tree annotation")

    with pytest.raises(RecorderError, match="Git delta could not name new objects") as error:
        git_delta_items(daemon, effect, before, repo)

    assert isinstance(error.value.__cause__, GitHistoryError)


@pytest.mark.parametrize("mode", ["unknown", None])
def test_git_delta_refuses_unknown_ordinal_modes(repo: Path, mode: str | None) -> None:
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"], "new_commits": mode}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]

    with pytest.raises(RecorderError, match="git_delta new_commits must be 'ordinal'"):
        git_delta_items(daemon, effect, before, repo)


def test_git_delta_without_opt_in_keeps_the_recorded_shape(repo: Path) -> None:
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"]}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)
    git(repo, "commit", "--allow-empty", "-m", "Synthetic created")
    created = git(repo, "rev-parse", "HEAD")

    delta = git_delta_items(daemon, effect, before[0], repo)[0]["delta"]

    assert set(delta) == {"head", "refs"}
    assert delta["head"]["after"]["sha"] == created
