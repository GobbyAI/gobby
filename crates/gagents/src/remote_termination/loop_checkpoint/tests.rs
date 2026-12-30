use super::*;
use gobby_core::git_child::{GitExit, run_git};
use std::{ffi::OsString, fs, time::Duration};

const TASK: Uuid = Uuid::from_u128(1);
const RUN: Uuid = Uuid::from_u128(0x12345678000000000000000000000002);
const MESSAGE: &str =
    "gobby: auto-checkpoint for task 00000000-0000-0000-0000-000000000001 (run 12345678)";

fn git(cwd: &Path, args: &[&str]) -> String {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let output = run_git(cwd, &args, None, Duration::from_secs(30)).expect("run fixture Git");
    assert_eq!(output.status, GitExit::Code(0), "fixture Git failed");
    String::from_utf8(output.stdout).expect("fixture Git stdout is UTF-8")
}

fn init_repo(cwd: &Path) {
    git(cwd, &["init", "--quiet", "--template=", "-b", "fixture"]);
    git(cwd, &["config", "user.name", "Checkpoint Fixture"]);
    git(cwd, &["config", "user.email", "fixture@example.invalid"]);
    git(cwd, &["config", "commit.gpgsign", "false"]);
    git(cwd, &["config", "core.hooksPath", ".git/no-hooks"]);
    git(cwd, &["config", "status.showUntrackedFiles", "normal"]);
    git(cwd, &["config", "core.autocrlf", "false"]);
}

fn commit_file(cwd: &Path) -> String {
    fs::write(cwd.join("tracked"), "original\n").unwrap();
    git(cwd, &["add", "tracked"]);
    git(cwd, &["commit", "--quiet", "-m", "initial"]);
    git(cwd, &["rev-parse", "HEAD"]).trim_end().to_owned()
}

#[test]
fn checkpoints_tracked_work_under_sequenced_ref_and_restores_staging() {
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    init_repo(cwd);
    let head = commit_file(cwd);

    fs::write(cwd.join("tracked"), "staged\n").unwrap();
    git(cwd, &["add", "tracked"]);
    fs::write(cwd.join("tracked"), "unstaged\n").unwrap();
    fs::write(cwd.join("untracked"), "leave alone\n").unwrap();

    let checkpoint = create_git_commit(cwd, TASK, RUN)
        .unwrap()
        .expect("dirty repo");
    let reference = publish_git_ref(cwd, TASK, 2, &checkpoint.commit_sha).unwrap();
    assert_eq!(reference, format!("refs/gobby/ckpt/{TASK}/2"));
    assert_eq!(
        git(cwd, &["rev-parse", &reference]).trim_end(),
        checkpoint.commit_sha
    );
    assert_eq!(checkpoint.parent_sha, head);
    assert_eq!(checkpoint.message, MESSAGE);
    assert_eq!(checkpoint.files_changed, 2);
    assert_eq!(
        git(cwd, &["show", "-s", "--format=%P", &reference]).trim_end(),
        head
    );
    assert_eq!(
        git(cwd, &["show", "-s", "--format=%s", &reference]).trim_end(),
        MESSAGE
    );
    assert_eq!(
        git(cwd, &["ls-tree", "--name-only", &reference]),
        "tracked\n"
    );
    assert_eq!(
        git(cwd, &["show", &format!("{reference}:tracked")]),
        "unstaged\n"
    );
    assert_eq!(
        git(cwd, &["symbolic-ref", "HEAD"]).trim_end(),
        "refs/heads/fixture"
    );
    assert_eq!(git(cwd, &["rev-parse", "HEAD"]).trim_end(), head);
    assert_eq!(git(cwd, &["show", ":tracked"]), "staged\n");
    assert_eq!(
        fs::read_to_string(cwd.join("tracked")).unwrap(),
        "unstaged\n"
    );
    assert_eq!(
        fs::read_to_string(cwd.join("untracked")).unwrap(),
        "leave alone\n"
    );
}

#[test]
fn clean_checkout_skips_but_untracked_only_still_counts_as_dirty() {
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    init_repo(cwd);
    let head = commit_file(cwd);

    assert!(create_git_commit(cwd, TASK, RUN).unwrap().is_none());
    fs::write(cwd.join("untracked"), "leave alone\n").unwrap();
    let checkpoint = create_git_commit(cwd, TASK, RUN)
        .unwrap()
        .expect("porcelain has an untracked entry");
    assert_eq!(checkpoint.files_changed, 1);
    assert_eq!(
        git(cwd, &["show", "-s", "--format=%T", &checkpoint.commit_sha]),
        git(cwd, &["show", "-s", "--format=%T", &head])
    );
}

#[test]
fn git_failure_after_staging_restores_the_original_index() {
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    init_repo(cwd);
    fs::write(cwd.join("tracked"), "staged\n").unwrap();
    git(cwd, &["add", "tracked"]);
    fs::write(cwd.join("tracked"), "unstaged\n").unwrap();

    assert!(create_git_commit(cwd, TASK, RUN).is_err(), "HEAD is unborn");
    assert_eq!(git(cwd, &["show", ":tracked"]), "staged\n");
    assert_eq!(git(cwd, &["for-each-ref", "refs/gobby/ckpt"]), "");
}
