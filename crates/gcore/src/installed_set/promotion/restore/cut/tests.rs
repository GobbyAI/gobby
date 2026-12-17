use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

use super::{RestoreSource, check_runner_cut};

const TAG: &str = "port/CP-RUNNER-CUT";

pub(in crate::installed_set::promotion::restore) struct Repo {
    _root: TempDir,
    pub path: PathBuf,
    git: PathBuf,
    pub before: String,
    pub cut: String,
    pub after: String,
}

impl Repo {
    pub(in crate::installed_set::promotion::restore) fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("checkout");
        std::fs::create_dir(&path).unwrap();
        git(&path, &["init", "--quiet"]);
        let commit = |message| {
            git(
                &path,
                &["commit", "--quiet", "--allow-empty", "-m", message],
            );
            git(&path, &["rev-parse", "HEAD"])
        };
        let before = commit("before runner cut");
        let cut = commit("runner cut");
        git(&path, &["tag", TAG]);
        let after = commit("after runner cut");
        let git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|path| path.join(crate::installed_set::native_bin_name("git")))
            .find(|path| path.is_absolute() && path.is_file())
            .expect("fixture Git executable on PATH");
        Self {
            _root: root,
            path,
            git,
            before,
            cut,
            after,
        }
    }

    pub(in crate::installed_set::promotion::restore) fn source(&self) -> RestoreSource<'_> {
        RestoreSource {
            checkout: &self.path,
            git: &self.git,
        }
    }
}

fn git(path: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", path.join("unused-git-config"))
        .current_dir(path)
        .args([
            "-c",
            "user.name=Restore Fixture",
            "-c",
            "user.email=restore@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn admission(repo: &Repo, records: Value, selected: &[&str]) -> Result<(), String> {
    check_runner_cut(
        &repo.source(),
        "test-generation",
        records.as_object().unwrap(),
        selected,
    )
}

#[test]
fn a_recorded_daemon_anchors_even_a_companion_only_selection() {
    let repo = Repo::new();
    let error = admission(
        &repo,
        json!({
            "gdaemon": {"source_commit": repo.before},
            "gterm": {"source_commit": repo.after},
        }),
        &["gterm"],
    )
    .unwrap_err();
    assert!(
        error.contains("gdaemon") && error.contains("does not descend"),
        "{error}"
    );
}

#[test]
fn companion_only_generations_require_each_selected_commit_to_follow_the_cut() {
    let repo = Repo::new();
    let error = admission(
        &repo,
        json!({
            "gclient": {"source_commit": repo.cut},
            "gterm": {"source_commit": repo.before},
            "gmcp": {},
        }),
        &["gclient", "gterm"],
    )
    .unwrap_err();
    assert!(
        error.contains("gterm") && error.contains("does not descend"),
        "{error}"
    );
    admission(
        &repo,
        json!({"gclient": {"source_commit": repo.cut}, "gmcp": {}}),
        &["gclient"],
    )
    .unwrap();
}

#[test]
fn anchor_requires_a_full_commit_id() {
    let repo = Repo::new();
    for source in [Value::Null, json!("HEAD"), json!(&repo.after[..8])] {
        let error = admission(
            &repo,
            json!({"gdaemon": {"source_commit": source}}),
            &["gdaemon"],
        )
        .unwrap_err();
        assert!(error.contains("full source commit"), "{error}");
    }
}

#[test]
fn daemon_anchor_allows_a_missing_companion_commit_but_rejects_an_unknown_one() {
    let repo = Repo::new();
    let error = admission(
        &repo,
        json!({
            "gdaemon": {"source_commit": repo.after},
            "gterm": {"source_commit": "0000000000000000000000000000000000000001"},
        }),
        &["gterm"],
    )
    .unwrap_err();
    assert!(
        error.contains("gterm") && error.contains("does not know"),
        "{error}"
    );
    admission(
        &repo,
        json!({"gdaemon": {"source_commit": repo.after}, "gterm": {}}),
        &["gterm"],
    )
    .unwrap();
    admission(
        &repo,
        json!({
            "gdaemon": {"source_commit": repo.after},
            "gterm": {"source_commit": repo.before},
        }),
        &["gterm"],
    )
    .unwrap();
}

#[test]
fn refuses_when_runner_cut_tag_is_missing() {
    let repo = Repo::new();
    git(&repo.path, &["tag", "-d", TAG]);
    let error = admission(
        &repo,
        json!({"gdaemon": {"source_commit": repo.after}}),
        &["gdaemon"],
    )
    .unwrap_err();
    assert!(error.contains(TAG) && error.contains("unproven"), "{error}");
}

#[test]
fn a_subdirectory_is_not_a_trusted_checkout_root() {
    let repo = Repo::new();
    let subdir = repo.path.join("other");
    std::fs::create_dir(&subdir).unwrap();
    let manifest = json!({"gdaemon": {"source_commit": repo.after}});
    let error = check_runner_cut(
        &RestoreSource {
            checkout: &subdir,
            ..repo.source()
        },
        "test-generation",
        manifest.as_object().unwrap(),
        &["gdaemon"],
    )
    .unwrap_err();
    assert!(error.contains("checkout"), "{error}");
}

#[test]
fn a_full_blob_object_id_does_not_identify_a_source_commit() {
    let repo = Repo::new();
    std::fs::write(repo.path.join("blob"), b"not a commit").unwrap();
    let blob = git(&repo.path, &["hash-object", "-w", "--", "blob"]);
    let error = admission(
        &repo,
        json!({"gdaemon": {"source_commit": blob}}),
        &["gdaemon"],
    )
    .unwrap_err();
    assert!(error.contains("does not know as a commit"), "{error}");
}

#[test]
fn rejects_a_nonabsolute_git_executable() {
    let repo = Repo::new();
    let manifest = json!({"gdaemon": {"source_commit": repo.after}});
    let error = check_runner_cut(
        &RestoreSource {
            git: Path::new("git"),
            ..repo.source()
        },
        "test-generation",
        manifest.as_object().unwrap(),
        &["gdaemon"],
    )
    .unwrap_err();
    assert!(error.contains("absolute trusted Git executable"), "{error}");
}
