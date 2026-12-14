use super::*;
use gobby_agents::effects::WorkspaceMode;
use std::{fs, path::PathBuf, process::Command};
use uuid::Uuid;

fn git(root: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init(root: &Path) {
    fs::create_dir(root).unwrap();
    git(root, &["init", "--initial-branch=main"]);
    git(root, &["config", "user.name", "Fixture"]);
    git(root, &["config", "user.email", "fixture@example.invalid"]);
    git(root, &["commit", "--allow-empty", "-m", "fixture"]);
}

struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    source: PathBuf,
    project_dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let source = home.join("source");
        init(&source);
        let project_dir = home.join("clones").join("fixture-project");
        fs::create_dir_all(&project_dir).unwrap();
        Self {
            _temp: temp,
            home,
            source,
            project_dir,
        }
    }

    fn inspect(&self, mode: WorkspaceMode, path: &Path) -> Result<InspectedCheckout, String> {
        inspect(
            &self.home,
            &LocalCheckoutInspection {
                project_id: Uuid::nil(),
                project_name: "fixture-project".into(),
                mode,
                path: path.to_owned(),
                source_root: self.source.clone(),
            },
        )
    }

    fn linked(&self) -> PathBuf {
        let path = self.home.join("linked");
        git(
            &self.source,
            &[
                "worktree",
                "add",
                "-b",
                "fixture-branch",
                path.to_str().unwrap(),
            ],
        );
        path
    }
}

#[test]
fn inspect_linked_worktree_returns_git_metadata() {
    let f = Fixture::new();
    let linked = f.linked();
    assert_eq!(
        f.inspect(WorkspaceMode::Worktree, &linked),
        Ok(InspectedCheckout {
            path: linked,
            branch_name: Some("fixture-branch".into()),
            base_branch: "main".into(),
            remote_url: None,
        })
    );
}

#[test]
fn inspect_primary_checkout_refuses() {
    let f = Fixture::new();
    assert_eq!(
        f.inspect(WorkspaceMode::Worktree, &f.source),
        Err(format!(
            "Primary checkout cannot be adopted: {}",
            f.source.display()
        ))
    );
}

#[test]
fn inspect_missing_worktree_refuses() {
    let f = Fixture::new();
    let path = f.home.join("missing");
    assert_eq!(
        f.inspect(WorkspaceMode::Worktree, &path),
        Err(format!("Worktree path does not exist: {}", path.display()))
    );
}

#[test]
fn inspect_plain_directory_refuses() {
    let f = Fixture::new();
    let path = f.home.join("plain");
    fs::create_dir(&path).unwrap();
    assert_eq!(
        f.inspect(WorkspaceMode::Worktree, &path),
        Err(format!("Path is not a linked worktree: {}", path.display()))
    );
}

#[test]
fn inspect_other_repository_worktree_refuses() {
    let f = Fixture::new();
    let other = f.home.join("other-repository");
    init(&other);
    let linked = f.home.join("other-linked");
    git(
        &other,
        &[
            "worktree",
            "add",
            "-b",
            "other-branch",
            linked.to_str().unwrap(),
        ],
    );
    assert_eq!(
        f.inspect(WorkspaceMode::Worktree, &linked),
        Err(format!(
            "Path is not a linked worktree: {}",
            linked.display()
        ))
    );
}

#[cfg(unix)]
#[test]
fn inspect_linked_worktree_alias_returns_canonical_path() {
    let f = Fixture::new();
    let linked = f.linked();
    let alias = f.home.join("linked-alias");
    std::os::unix::fs::symlink(&linked, &alias).unwrap();
    assert_eq!(
        f.inspect(WorkspaceMode::Worktree, &alias),
        Ok(InspectedCheckout {
            path: linked,
            branch_name: Some("fixture-branch".into()),
            base_branch: "main".into(),
            remote_url: None,
        })
    );
}

#[test]
fn inspect_clone_returns_git_metadata() {
    let f = Fixture::new();
    let path = f.project_dir.join("ordinary");
    git(
        &f.home,
        &[
            "clone",
            "--no-hardlinks",
            f.source.to_str().unwrap(),
            path.to_str().unwrap(),
        ],
    );
    assert_eq!(
        f.inspect(WorkspaceMode::Clone, &path),
        Ok(InspectedCheckout {
            path,
            branch_name: Some("main".into()),
            base_branch: "main".into(),
            remote_url: Some(f.source.to_str().unwrap().into()),
        })
    );
}

#[test]
fn inspect_missing_clone_refuses() {
    let f = Fixture::new();
    let path = f.project_dir.join("missing");
    assert_eq!(
        f.inspect(WorkspaceMode::Clone, &path),
        Err(format!("Clone path does not exist: {}", path.display()))
    );
}

#[test]
fn inspect_plain_clone_directory_refuses() {
    let f = Fixture::new();
    let path = f.project_dir.join("plain");
    fs::create_dir(&path).unwrap();
    assert_eq!(
        f.inspect(WorkspaceMode::Clone, &path),
        Err(format!("Path is not a valid Git clone: {}", path.display()))
    );
}

#[test]
fn inspect_unmanaged_clone_path_refuses() {
    let f = Fixture::new();
    let path = f.home.join("unmanaged");
    fs::create_dir(&path).unwrap();
    assert_eq!(
        f.inspect(WorkspaceMode::Clone, &path),
        Err(format!(
            "Clone path must be under {}",
            f.home.join("clones").display()
        ))
    );
}

#[test]
fn inspect_nested_clone_path_refuses() {
    let f = Fixture::new();
    let path = f.project_dir.join("group").join("clone");
    fs::create_dir_all(&path).unwrap();
    assert_eq!(
        f.inspect(WorkspaceMode::Clone, &path),
        Err(format!(
            "Clone path must be directly under {}",
            f.project_dir.display()
        ))
    );
}

#[test]
fn inspect_case_variant_worktree_path_keeps_caller_spelling() {
    let f = Fixture::new();
    let linked = f.linked();
    let variant = linked.with_file_name("LINKED");
    let expected = if variant.exists() {
        format!("Path is not a linked worktree: {}", variant.display())
    } else {
        format!("Worktree path does not exist: {}", variant.display())
    };
    assert_eq!(f.inspect(WorkspaceMode::Worktree, &variant), Err(expected));
}

// clones/git.py:184-205 returns stdout.strip() on a successful origin query,
// including an empty string, and None only on a nonzero Git return code.
#[test]
fn inspect_clone_keeps_successful_empty_origin_url() {
    let f = Fixture::new();
    let path = f.project_dir.join("empty-origin");
    git(
        &f.home,
        &[
            "clone",
            "--no-hardlinks",
            f.source.to_str().unwrap(),
            path.to_str().unwrap(),
        ],
    );
    git(&path, &["config", "remote.origin.url", ""]);
    let origin = Command::new("git")
        .current_dir(&path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["remote", "get-url", "origin"])
        .output()
        .unwrap();
    let expected = origin
        .status
        .success()
        .then(|| String::from_utf8(origin.stdout).unwrap().trim().to_owned());
    let inspected = f.inspect(WorkspaceMode::Clone, &path).unwrap();
    assert_eq!(inspected.remote_url, expected);
}
