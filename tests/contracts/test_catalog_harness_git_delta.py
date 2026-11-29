"""Git delta commit identities for catalog record and replay."""

from __future__ import annotations

import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest

from tests.contracts.catalog import daemon_cases
from tests.contracts.catalog.daemon_cases import case_boundary, git_delta_items
from tests.contracts.recorder_daemon_v3 import RecorderDaemon
from tests.contracts.recorder_v3_git import GitHistoryError
from tests.contracts.recorder_v3_isolation import RemovalRefusedError
from tests.contracts.recorder_v3_startup import StartupError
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


def test_git_delta_detects_extra_and_missing_commits(repo: Path) -> None:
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

    with pytest.raises(RecorderError, match="Git delta keys collide"):
        git_delta_items(daemon, effect, before, repo)


def test_git_delta_refuses_an_annotated_tree_tag_with_the_git_cause(repo: Path) -> None:
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"], "new_commits": "ordinal"}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]
    tree = git(repo, "rev-parse", "HEAD^{tree}")
    git(repo, "tag", "-a", "synthetic-tree-tag", tree, "-m", "Synthetic tree annotation")

    with pytest.raises(RecorderError, match="Git delta could not name new objects") as error:
        git_delta_items(daemon, effect, before, repo)

    assert isinstance(error.value.__cause__, GitHistoryError)


def test_git_delta_keeps_a_lightweight_tree_tag_sha(repo: Path) -> None:
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"], "new_commits": "ordinal"}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]
    tree = git(repo, "rev-parse", "HEAD^{tree}")
    git(repo, "tag", "synthetic-tree-tag", tree)

    assert git_delta_items(daemon, effect, before, repo) == [
        {"repo": "checkout", "delta": {"refs": {"added": {"refs/tags/synthetic-tree-tag": tree}}}}
    ]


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


def test_git_delta_matches_only_new_commit_ids_at_declared_response_paths(repo: Path) -> None:
    base = git(repo, "rev-parse", "HEAD")
    effect = {
        "channel": "git_delta",
        "match": {
            "repos": ["checkout"],
            "new_commits": "ordinal",
            "ordinal_response_paths": ["/response/result/commit_sha", "/response/result/stdout"],
        },
    }
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]
    observed = []
    for seconds in (1, 2):
        git(repo, "checkout", "-B", "trunk", base)
        git(repo, "commit", "--allow-empty", f"--date=2026-01-01T00:00:0{seconds}Z", "-m", "New")
        sha = git(repo, "rev-parse", "HEAD")
        # The delta helper wraps the response body in a {"response": ...} envelope.
        response = {
            "result": {
                "commit_sha": sha,
                "stdout": f"applied [{sha[:7]}] [{sha[:12]}] based on {base}",
                "original_sha": sha,
            }
        }

        delta = git_delta_items(daemon, effect, before, repo, response=response)[0]["delta"]

        assert delta["head"]["after"]["sha"] == "<new-commit-1>"
        assert response["result"]["original_sha"] == sha
        observed.append((delta, response["result"]["commit_sha"], response["result"]["stdout"]))

    assert observed[0] == observed[1]
    assert observed[0][1:] == (
        "<new-commit-1>",
        f"applied [<new-commit-1>] [<new-commit-1>] based on {base}",
    )

    sha = git(repo, "rev-parse", "HEAD")
    unknown_sha = sha[:-1] + ("a" if sha[-1] != "a" else "b")
    short_sha = sha[:6]
    wrong_stdout = f"applied [{unknown_sha}] with [{short_sha}]"
    wrong = {"result": {"commit_sha": base, "stdout": wrong_stdout}}
    git_delta_items(daemon, effect, before, repo, response=wrong)
    assert wrong["result"] == {"commit_sha": base, "stdout": wrong_stdout}


@pytest.mark.parametrize(
    ("response", "message"),
    [
        (None, "is missing"),
        ({"result": {}}, "is missing"),
        ({"result": {"commit_sha": 42}}, "must identify a string"),
    ],
)
def test_git_delta_requires_declared_response_paths_to_name_strings(
    repo: Path, response: dict[str, object] | None, message: str
) -> None:
    effect = {
        "channel": "git_delta",
        "match": {
            "repos": ["checkout"],
            "new_commits": "ordinal",
            "ordinal_response_paths": ["/response/result/commit_sha"],
        },
    }
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]

    with pytest.raises(RecorderError, match=f"/response/result/commit_sha.*{message}"):
        git_delta_items(daemon, effect, before, repo, response=response)


@pytest.mark.parametrize(
    "match",
    [
        {"ordinal_response_paths": ["/response/sha"]},
        {"new_commits": "ordinal", "ordinal_response_paths": "/response/sha"},
        {"new_commits": "ordinal", "ordinal_response_paths": [42]},
    ],
)
def test_git_delta_refuses_malformed_ordinal_response_options(
    repo: Path, match: dict[str, object]
) -> None:
    effect = {"channel": "git_delta", "match": {"repos": ["checkout"], **match}}
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]

    with pytest.raises(RecorderError, match="ordinal_response_paths requires ordinal mode"):
        git_delta_items(daemon, effect, before, repo)


def test_git_delta_refuses_an_ambiguous_response_prefix(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    effect = {
        "channel": "git_delta",
        "match": {
            "repos": ["checkout"],
            "new_commits": "ordinal",
            "ordinal_response_paths": ["/response/commit_sha"],
        },
    }
    daemon = SimpleNamespace(home=repo / "home")
    before = case_boundary(daemon, [effect], repo)[0]
    git(repo, "commit", "--allow-empty", "-m", "Synthetic tip")
    sha = git(repo, "rev-parse", "HEAD")
    tree = git(repo, "rev-parse", "HEAD^{tree}")
    prefix = sha[:7]
    other = prefix + ("a" if sha[7] != "a" else "b") + "0" * 32
    monkeypatch.setattr(
        daemon_cases,
        "_new_git_commits",
        lambda *_: {sha: (tree, [other], "Synthetic tip"), other: (tree, [], "Synthetic parent")},
    )

    with pytest.raises(RecorderError, match=f"ambiguous.*{prefix}"):
        git_delta_items(daemon, effect, before, repo, response={"commit_sha": prefix})


@pytest.fixture
def startup_git() -> dict[str, object]:
    return {
        "startup_git": {"history": "seeded"},
        "git_histories": {
            "seeded": {
                "commits": [
                    {
                        "branch": "trunk",
                        "message": "synthetic-base",
                        "files": {"seeded.txt": "Synthetic base.\n"},
                    }
                ],
                "expected_shas": ["2048dceaeb4ef91fac8c5aa9a9236397bad4460c"],
            }
        },
    }


def test_startup_checkout_replaces_the_initial_git_state(
    repo: Path, startup_git: dict[str, object]
) -> None:
    daemon = RecorderDaemon("http://127.0.0.1", 0, repo / "home", repo, 0)
    git(repo, "branch", "synthetic-before-seed")
    (repo / "launcher-only.txt").write_text("Launcher residue.\n")
    (repo / "README.md").write_text("Launcher README.\n")
    (repo / ".gobby-home").mkdir()
    (repo / ".gobby-home/marker").touch()
    (repo / "loopback-triggers").mkdir()
    (repo / "loopback-triggers/probe").mkdir()
    (repo / "loopback-triggers/probe/marker").touch()
    git(repo, "add", "README.md", "launcher-only.txt", "loopback-triggers/probe/marker")
    git(repo, "commit", "-m", "Launcher checkout")
    unpinned = git(repo, "rev-parse", "HEAD")
    (repo / "daemon-write-audit.log").touch()
    (repo / "README.md").write_text("Unpinned checkout.\n")
    git(repo, "add", "README.md")
    effect = {
        "channel": "git_delta",
        "match": {
            "repos": ["."],
            "new_commits": "ordinal",
            "ordinal_response_paths": ["/response/commit_sha"],
        },
    }
    with daemon_cases.harness_startup(startup_git, repo) as (applied, started):
        assert applied is not None and "startup_git" not in applied
        daemon = daemon_cases.with_fakes(daemon, started)

    assert git(repo, "show-ref").splitlines() == [
        "2048dceaeb4ef91fac8c5aa9a9236397bad4460c refs/heads/trunk"
    ]
    assert git(repo, "status", "--porcelain") == ""
    assert git(repo, "symbolic-ref", "HEAD") == "refs/heads/trunk"
    assert not (repo / "launcher-only.txt").exists()
    assert (repo / ".gobby-home/marker").is_file()
    assert (repo / "loopback-triggers/probe/marker").is_file()
    assert (repo / "daemon-write-audit.log").is_file()
    assert not (repo / "README.md").exists()
    assert (repo / "seeded.txt").read_text() == "Synthetic base.\n"
    before = case_boundary(daemon, [effect], None)[0]
    with pytest.raises(RecorderError, match="only one case"):
        case_boundary(daemon, [effect], None)
    git(repo, "commit", "--allow-empty", "-m", "Synthetic new commit")
    response = {"commit_sha": git(repo, "rev-parse", "HEAD")}

    delta = git_delta_items(daemon, effect, before, None, response=response)

    assert response == {"commit_sha": "<new-commit-1>"}
    assert delta[0]["delta"]["head"]["after"]["sha"] == response["commit_sha"]
    assert unpinned not in str((before, delta, response))


@pytest.mark.parametrize("location", ["outside", "run-evil", "repo-parent", "repo-parent/top"])
def test_startup_checkout_refuses_a_project_dir_outside_the_run_root(
    tmp_path: Path, startup_git: dict[str, object], location: str
) -> None:
    root = tmp_path / "run"
    root.mkdir()
    outside = tmp_path / location
    top = tmp_path / "repo-parent/top" if location == "repo-parent" else outside
    top.mkdir(parents=True)
    git(top, "init", "-b", "trunk")
    sentinel = top / ".git/sentinel"
    sentinel.write_bytes(b"synthetic repository sentinel\0")
    daemon = RecorderDaemon("http://127.0.0.1", 0, root / "home", outside, 0)
    with daemon_cases.harness_startup(startup_git, root) as (_, started):
        with pytest.raises(RecorderError, match="startup checkout.*run root"):
            daemon_cases.with_fakes(daemon, started)
    assert sentinel.read_bytes() == b"synthetic repository sentinel\0"


@pytest.mark.parametrize("entry", [".git", "escape.txt"])
def test_startup_checkout_refuses_an_escaping_symlink_before_building(
    tmp_path: Path, startup_git: dict[str, object], monkeypatch: pytest.MonkeyPatch, entry: str
) -> None:
    root = tmp_path / "run"
    root.mkdir()
    outside = tmp_path / "outside"
    outside.mkdir()
    sentinel = outside / "sentinel"
    sentinel.write_bytes(b"synthetic outside sentinel\0")
    (root / entry).symlink_to(outside)
    startup = {**startup_git, "startup_git": {"history": "seeded", "staged": {entry: "changed"}}}
    if entry == ".git":
        startup = startup_git

    def forbid_build(*args: object, **kwargs: object) -> None:
        pytest.fail("Git initialization reached an escaping path")

    monkeypatch.setattr(daemon_cases, "build_history", forbid_build)
    daemon = RecorderDaemon("http://127.0.0.1", 0, root / "home", root, 0)
    with daemon_cases.harness_startup(startup, root) as (_, started):
        with pytest.raises(RecorderError, match="startup checkout"):
            daemon_cases.with_fakes(daemon, started)
    assert (root / entry).resolve() == outside
    assert list(outside.iterdir()) == [sentinel]
    assert sentinel.read_bytes() == b"synthetic outside sentinel\0"


@pytest.mark.parametrize(
    "exception",
    [
        OSError("synthetic disk error"),
        subprocess.TimeoutExpired("git", 1),
        RemovalRefusedError("synthetic refusal"),
    ],
)
def test_startup_checkout_translates_build_errors(
    repo: Path,
    startup_git: dict[str, object],
    monkeypatch: pytest.MonkeyPatch,
    exception: Exception,
) -> None:
    def fail_build(*args: object, **kwargs: object) -> None:
        raise exception

    monkeypatch.setattr(daemon_cases, "build_history", fail_build)
    daemon = RecorderDaemon("http://127.0.0.1", 0, repo / "home", repo, 0)
    with daemon_cases.harness_startup(startup_git, repo) as (_, started):
        with pytest.raises(RecorderError, match="could not seed") as caught:
            daemon_cases.with_fakes(daemon, started)
    assert caught.value.__cause__ is exception


def test_startup_checkout_rejects_null_histories(
    repo: Path, startup_git: dict[str, object]
) -> None:
    startup = {**startup_git, "git_histories": None}
    with pytest.raises(StartupError, match="declared git_histories"):
        with daemon_cases.harness_startup(startup, repo):
            pytest.fail("Startup accepted null histories")


def test_startup_checkout_refuses_a_linked_worktree(
    tmp_path: Path, startup_git: dict[str, object], monkeypatch: pytest.MonkeyPatch
) -> None:
    repo = tmp_path / "repo"
    repo.mkdir()
    git(repo, "init", "-b", "trunk")
    git(repo, "commit", "--allow-empty", "-m", "Synthetic base")
    linked = tmp_path / "linked"
    git(repo, "worktree", "add", "-b", "synthetic-linked", str(linked))
    marker = (linked / ".git").read_bytes()
    sentinel = repo / ".git/sentinel"
    sentinel.write_bytes(b"synthetic linked-worktree sentinel\0")

    def forbid_build(*args: object, **kwargs: object) -> None:
        pytest.fail("Git initialization reached a linked worktree")

    monkeypatch.setattr(daemon_cases, "build_history", forbid_build)
    daemon = RecorderDaemon("http://127.0.0.1", 0, linked / "home", linked, 0)
    with pytest.raises(RecorderError, match="own \\.git directory"):
        with daemon_cases.harness_startup(startup_git, linked) as (_, started):
            daemon_cases.with_fakes(daemon, started)
    assert (linked / ".git").read_bytes() == marker
    assert sentinel.read_bytes() == b"synthetic linked-worktree sentinel\0"


def test_startup_checkout_refuses_a_nested_linked_worktree(
    repo: Path, startup_git: dict[str, object]
) -> None:
    linked = repo / "linked"
    git(repo, "worktree", "add", "-b", "synthetic-linked", str(linked))
    marker = (linked / ".git").read_bytes()

    with pytest.raises(RecorderError, match="disposable temporary directory"):
        with daemon_cases.harness_startup(startup_git, linked):
            pytest.fail("Startup accepted a checkout inside another repository")

    assert (linked / ".git").read_bytes() == marker


def test_startup_checkout_refuses_dot_gobby_even_under_temp(
    tmp_path: Path, startup_git: dict[str, object], monkeypatch: pytest.MonkeyPatch
) -> None:
    home = tmp_path / "home"
    root = home / ".gobby" / "project"
    root.mkdir(parents=True)
    sentinel = home / ".gobby/sentinel"
    sentinel.write_bytes(b"synthetic home sentinel\0")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(Path, "home", staticmethod(lambda: home))
    monkeypatch.setattr(daemon_cases, "real_home", lambda: home, raising=False)

    def forbid_build(*args: object, **kwargs: object) -> None:
        pytest.fail("Git initialization reached the synthetic account home")

    monkeypatch.setattr(daemon_cases, "build_history", forbid_build)
    daemon = RecorderDaemon("http://127.0.0.1", 0, root / "home", root, 0)
    with pytest.raises(RecorderError, match="disposable temporary directory"):
        with daemon_cases.harness_startup(startup_git, root) as (_, started):
            daemon_cases.with_fakes(daemon, started)
    assert not (root / ".git").exists()
    assert list(root.iterdir()) == []
    assert sentinel.read_bytes() == b"synthetic home sentinel\0"


def test_startup_checkout_rejects_history_file_outside_root(repo: Path) -> None:
    initial = git(repo, "rev-parse", "HEAD")
    startup = {
        "startup_git": {"history": "seeded"},
        "git_histories": {
            "seeded": {"commits": [{"branch": "trunk", "files": {"../outside": "test"}}]}
        },
    }
    daemon = RecorderDaemon("http://127.0.0.1", 0, repo / "home", repo, 0)
    with daemon_cases.harness_startup(startup, repo) as (_, started):
        with pytest.raises(RecorderError, match="invalid startup checkout file"):
            daemon_cases.with_fakes(daemon, started)
    assert git(repo, "rev-parse", "HEAD") == initial


def test_startup_checkout_preserves_stub_trigger_files(
    repo: Path, startup_git: dict[str, object]
) -> None:
    stub_name = "synthetic-wake"
    startup = {
        **startup_git,
        "stubs": [{"name": stub_name, "replies": [{"argv": None}]}],
        "loopback_fakes": {
            "synthetic-probe": {
                "down_until_stub": {"name": stub_name, "argv": ["wake"]},
                "replies": [{"method": "GET", "path": "/ready", "body": {"ready": True}}],
            }
        },
    }
    stub = repo / "path-bin" / stub_name
    trigger = repo / "loopback-triggers/synthetic-probe"
    daemon = RecorderDaemon("http://127.0.0.1", 0, repo / ".gobby-home", repo, 0)
    with daemon_cases.harness_startup(startup, repo) as (_, started):
        (trigger / "marker").touch()
        git(repo, "add", "path-bin", "loopback-triggers")
        git(repo, "commit", "-m", "Launcher checkout")
        subprocess.run([str(stub), "skip"], check=True, timeout=10)
        stub_log = repo / "stub-calls.log"
        log = stub_log.read_bytes()
        assert log
        daemon_cases.with_fakes(daemon, started)

        assert stub_name in started.stub_names
        assert stub.is_file()
        assert (trigger / "marker").is_file()
        assert stub_log.read_bytes() == log
        assert "/stub-calls.log" in (repo / ".git/info/exclude").read_text().splitlines()
        assert git(repo, "status", "--porcelain") == ""


def test_startup_checkout_refuses_untracked_residue_before_unlink(
    repo: Path, startup_git: dict[str, object]
) -> None:
    tracked = repo / "launcher-only.txt"
    tracked.write_bytes(b"tracked launcher file\n")
    git(repo, "add", tracked.name)
    git(repo, "commit", "-m", "Launcher checkout")
    initial = git(repo, "rev-parse", "HEAD")
    untracked = repo / "README.md"
    untracked.write_bytes(b"untracked launcher file\n")
    daemon = RecorderDaemon("http://127.0.0.1", 0, repo / "home", repo, 0)

    with daemon_cases.harness_startup(startup_git, repo) as (_, started):
        with pytest.raises(RecorderError, match="untracked.*README\\.md"):
            daemon_cases.with_fakes(daemon, started)

    assert git(repo, "rev-parse", "HEAD") == initial
    assert tracked.read_bytes() == b"tracked launcher file\n"
    assert untracked.read_bytes() == b"untracked launcher file\n"


def test_startup_checkout_refuses_reseeding_after_the_case_starts(
    repo: Path, startup_git: dict[str, object]
) -> None:
    daemon = RecorderDaemon("http://127.0.0.1", 0, repo / "home", repo, 0)
    with daemon_cases.harness_startup(startup_git, repo) as (_, started):
        seeded = daemon_cases.with_fakes(daemon, started)
        case_boundary(seeded, [], None)
        git(repo, "commit", "--allow-empty", "-m", "Case commit")
        case_head = git(repo, "rev-parse", "HEAD")

        with pytest.raises(RecorderError, match="already started"):
            daemon_cases.with_fakes(daemon, started)

    assert git(repo, "rev-parse", "HEAD") == case_head


@pytest.mark.parametrize("name", ["outside", "other-repository", "run-evil"])
def test_startup_file_guard_refuses_an_external_git_directory(tmp_path: Path, name: str) -> None:
    root = tmp_path / "run"
    root.mkdir()
    outside = tmp_path / name
    outside.mkdir()
    if name == "other-repository":
        git(outside, "init", "-b", "trunk")
    else:
        (outside / ".git").mkdir()
    sentinel = outside / ".git/sentinel"
    sentinel.write_bytes(b"external Git sentinel\0")
    (root / "escape").symlink_to(outside)

    with pytest.raises(RecorderError, match="invalid startup checkout file"):
        daemon_cases._startup_file(root, "escape/.git/sentinel")

    assert sentinel.read_bytes() == b"external Git sentinel\0"


@pytest.mark.parametrize("inside", [False, True])
def test_disposable_startup_root_guard_refuses_the_checkout(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, inside: bool
) -> None:
    parent = tmp_path / "protected"
    top = parent / "repo"
    top.mkdir(parents=True)
    git(top, "init", "-b", "trunk")
    sentinel = top / ".git/sentinel"
    sentinel.write_bytes(b"protected Git sentinel\0")
    module = top / "tests/contracts/catalog/daemon_cases.py"
    monkeypatch.setattr(daemon_cases, "__file__", str(module))

    with pytest.raises(RecorderError, match="disposable temporary directory"):
        daemon_cases._disposable_startup_root(top if inside else parent)

    assert sentinel.read_bytes() == b"protected Git sentinel\0"
