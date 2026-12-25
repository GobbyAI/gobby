use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitExit, GitOutput, run_git};

use super::FakeReads;
use crate::engine::facts::ownership_evidence::{Paths, TIMEOUT, operation_paths, unavailable};
use crate::engine::facts::reads::OwnershipReadError;
use crate::seams::PathKind;

#[derive(Default)]
pub(super) struct LocalReads {
    unreadable_marker: bool,
    foreign_marker: Option<PathBuf>,
    failed_probe: bool,
}

impl LocalReads {
    pub(super) fn git(
        &self,
        cwd: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<GitOutput, GitChildError> {
        let mut output = git(Path::new(cwd), args, timeout)?;
        if !args.contains(&"--git-path") || !args.contains(&"rebase-merge") {
            return Ok(output);
        }
        if self.failed_probe {
            output.status = GitExit::Code(128);
        }
        if let Some(foreign_marker) = &self.foreign_marker {
            let text = std::str::from_utf8(&output.stdout).unwrap();
            output.stdout = text
                .lines()
                .map(|line| {
                    if Path::new(line).file_name() == Some("rebase-merge".as_ref()) {
                        foreign_marker.to_str().unwrap()
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes();
        }
        Ok(output)
    }

    pub(super) fn path_kinds(
        &self,
        cwd: &str,
        paths: &[&str],
    ) -> Result<Vec<PathKind>, OwnershipReadError> {
        if self.unreadable_marker {
            return Err(unavailable("rebase marker permission denied"));
        }
        let root = Path::new(cwd).canonicalize().unwrap();
        paths
            .iter()
            .map(|path| scoped_path_kind(&root, &root.join(path)))
            .collect()
    }
}

fn scoped_path_kind(root: &Path, path: &Path) -> Result<PathKind, OwnershipReadError> {
    // Like the local ownership reader, resolve the path before comparing scope,
    // even if the leaf does not exist.
    match path.canonicalize() {
        Ok(resolved) if !resolved.starts_with(root) => Ok(PathKind::Outside),
        Ok(resolved) => {
            let metadata = resolved
                .metadata()
                .map_err(|error| unavailable(error.to_string()))?;
            Ok(if metadata.is_dir() {
                PathKind::Dir
            } else {
                PathKind::File
            })
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let parent = path.parent().unwrap().canonicalize().unwrap();
            Ok(if parent.starts_with(root) {
                PathKind::Missing
            } else {
                PathKind::Outside
            })
        }
        Err(error) => Err(unavailable(error.to_string())),
    }
}

fn git(root: &Path, args: &[&str], timeout: Duration) -> Result<GitOutput, GitChildError> {
    let args: Vec<OsString> = [
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.test",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "rebase.backend=merge",
    ]
    .into_iter()
    .chain(args.iter().copied())
    .map(OsString::from)
    .collect();
    run_git(root, &args, None, timeout)
}

fn git_ok(root: &Path, args: &[&str]) -> String {
    let output = git(root, args, TIMEOUT).unwrap();
    assert_eq!(
        output.status,
        GitExit::Code(0),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

struct Repo {
    _temp: tempfile::TempDir,
    main: PathBuf,
}

impl Repo {
    fn new(separate_git_dir: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        fs::create_dir(&main).unwrap();
        if separate_git_dir {
            let admin = temp.path().join("admin");
            git_ok(
                &main,
                &[
                    "init",
                    "-b",
                    "main",
                    "--separate-git-dir",
                    admin.to_str().unwrap(),
                ],
            );
        } else {
            git_ok(&main, &["init", "-b", "main"]);
        }
        fs::write(main.join("conflict.txt"), "base\n").unwrap();
        git_ok(&main, &["add", "conflict.txt"]);
        git_ok(&main, &["commit", "-m", "base"]);
        Self { _temp: temp, main }
    }

    fn linked(&self, name: &str) -> PathBuf {
        let root = self.main.with_file_name(name);
        git_ok(
            &self.main,
            &["worktree", "add", "-b", name, root.to_str().unwrap()],
        );
        root
    }
}

fn admin(root: &Path) -> PathBuf {
    PathBuf::from(git_ok(root, &["rev-parse", "--absolute-git-dir"]).trim_end())
}

fn stale_rebase_head(root: &Path) {
    fs::write(
        admin(root).join("REBASE_HEAD"),
        git_ok(root, &["rev-parse", "HEAD"]),
    )
    .unwrap();
    git_ok(root, &["rev-parse", "--verify", "REBASE_HEAD"]);
}

async fn paths(root: &Path, local: LocalReads) -> Result<Paths, OwnershipReadError> {
    let reads = FakeReads {
        local: Some(local),
        ..FakeReads::scripted("local operation evidence", Default::default())
    };
    operation_paths(&reads, root.to_str().unwrap()).await
}

#[tokio::test]
async fn clean_linked_worktree_ignores_stale_rebase_head() {
    let repo = Repo::new(false);
    let linked = repo.linked("linked");
    stale_rebase_head(&linked);
    assert_eq!(
        paths(&linked, LocalReads::default()).await.unwrap(),
        Paths::new()
    );
}

#[tokio::test]
async fn conflicted_linked_rebase_reports_picked_and_conflicted_paths() {
    let repo = Repo::new(false);
    let linked = repo.linked("linked");
    fs::write(linked.join("conflict.txt"), "linked\n").unwrap();
    fs::write(linked.join("picked.txt"), "picked\n").unwrap();
    git_ok(&linked, &["add", "."]);
    git_ok(&linked, &["commit", "-m", "picked"]);
    fs::write(repo.main.join("conflict.txt"), "main\n").unwrap();
    git_ok(&repo.main, &["commit", "-am", "main"]);
    assert_eq!(
        git(&linked, &["rebase", "main"], TIMEOUT).unwrap().status,
        GitExit::Code(1)
    );
    assert!(admin(&linked).join("rebase-merge").is_dir());
    assert_eq!(
        git_ok(&linked, &["diff", "--name-only", "--diff-filter=U"]),
        "conflict.txt\n"
    );
    let expected = Paths::from(["conflict.txt".into(), "picked.txt".into()]);
    assert_eq!(
        paths(&linked, LocalReads::default()).await.unwrap(),
        expected
    );
}

#[tokio::test]
async fn main_checkout_ignores_stale_rebase_head_with_either_git_dir_layout() {
    for separate_git_dir in [false, true] {
        let repo = Repo::new(separate_git_dir);
        stale_rebase_head(&repo.main);
        assert_eq!(
            paths(&repo.main, LocalReads::default()).await.unwrap(),
            Paths::new()
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn escaping_rebase_marker_is_unavailable() {
    let repo = Repo::new(false);
    let linked = repo.linked("linked");
    std::os::unix::fs::symlink(&repo.main, admin(&linked).join("rebase-merge")).unwrap();
    assert!(matches!(
        paths(&linked, LocalReads::default()).await,
        Err(OwnershipReadError::Unavailable(_))
    ));
}

#[tokio::test]
async fn unreadable_rebase_marker_is_unavailable() {
    let repo = Repo::new(false);
    let linked = repo.linked("linked");
    let reads = LocalReads {
        unreadable_marker: true,
        ..Default::default()
    };
    assert!(matches!(
        paths(&linked, reads).await,
        Err(OwnershipReadError::Unavailable(detail)) if detail == "rebase marker permission denied"
    ));
}

#[tokio::test]
async fn unsuccessful_rebase_metadata_probe_is_unavailable() {
    let repo = Repo::new(false);
    let reads = LocalReads {
        failed_probe: true,
        ..Default::default()
    };
    assert!(matches!(
        paths(&repo.main, reads).await,
        Err(OwnershipReadError::Unavailable(_))
    ));
}

#[tokio::test]
async fn marker_reported_under_another_worktree_admin_dir_is_unavailable() {
    let repo = Repo::new(false);
    let linked = repo.linked("linked");
    let other = repo.linked("other");
    let marker = admin(&other).join("rebase-merge");
    fs::create_dir(&marker).unwrap();
    let reads = LocalReads {
        foreign_marker: Some(marker),
        ..Default::default()
    };
    assert!(matches!(
        paths(&linked, reads).await,
        Err(OwnershipReadError::Unavailable(_))
    ));
}
