use super::*;
use gobby_core::git_child::GitExit;
use std::cell::Cell;

fn check_status(result: Result<GitOutput, GitChildError>, expected: Option<&str>) {
    let checkout = tempfile::tempdir().expect("temporary checkout");
    let called = Cell::new(false);
    let refusal = status_refusal(
        checkout.path(),
        checkout.path(),
        STATUS_TIMEOUT,
        |root, args, stdin, timeout| {
            called.set(true);
            assert_eq!(root, checkout.path());
            assert_eq!(
                args,
                &[OsString::from("status"), OsString::from("--porcelain")]
            );
            assert!(stdin.is_none());
            assert_eq!(timeout, Duration::from_secs(10));
            result
        },
    );
    assert!(called.get(), "status must use the bounded runner");
    assert_eq!(refusal.as_deref(), expected);
}

#[test]
fn timeout_refuses_adoption() {
    check_status(
        Err(GitChildError::TimedOut),
        Some("its status could not be read"),
    );
}

#[test]
fn spawn_failure_refuses_adoption() {
    check_status(
        Err(GitChildError::SpawnFailed),
        Some("its status could not be read"),
    );
}

#[test]
fn unsuccessful_git_exit_refuses_adoption() {
    check_status(
        Ok(GitOutput {
            status: GitExit::Code(1),
            stdout: vec![],
            stderr: vec![],
        }),
        Some("its status could not be read"),
    );
}

#[test]
fn clean_status_permits_adoption() {
    check_status(
        Ok(GitOutput {
            status: GitExit::Code(0),
            stdout: vec![],
            stderr: vec![],
        }),
        None,
    );
}

/// A checkout and its main checkout, each with an optional `.gobby/project.json`.
struct Trees {
    _temp: tempfile::TempDir,
    main: std::path::PathBuf,
    checkout: std::path::PathBuf,
}

impl Trees {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temporary trees");
        let root = temp
            .path()
            .canonicalize()
            .expect("canonical temporary root");
        let main = root.join("main");
        let checkout = root.join("checkout");
        for tree in [&main, &checkout] {
            fs::create_dir_all(tree.join(".gobby")).expect("fixture .gobby");
        }
        Self {
            _temp: temp,
            main,
            checkout,
        }
    }

    fn main_id(self, id: &str) -> Self {
        let body = serde_json::json!({ "id": id }).to_string();
        fs::write(self.main.join(".gobby/project.json"), body).expect("main metadata");
        self
    }

    fn checkout_ids(self, id: &str, parent_id: &str) -> Self {
        let body = serde_json::json!({
            "id": id,
            "parent_project_id": parent_id,
            "parent_project_path": self.main.to_str().expect("UTF-8 temporary path"),
        })
        .to_string();
        fs::write(self.checkout.join(".gobby/project.json"), body).expect("checkout metadata");
        self
    }

    fn generated(&self, untracked: bool, relative: &str) -> bool {
        generated_status_path(untracked, relative, &self.checkout, Some(&self.main))
    }
}

#[test]
fn generated_files_are_generated_whether_tracked_or_not() {
    let trees = Trees::new();
    for relative in [
        ".mcp.json",
        ".claude/",
        ".codex/",
        ".factory/hooks/hooks.json",
        ".gobby/isolation.json",
    ] {
        assert!(trees.generated(true, relative), "untracked {relative}");
        assert!(trees.generated(false, relative), "tracked {relative}");
    }
}

#[test]
fn untracked_files_under_provider_folders_are_generated() {
    let trees = Trees::new();
    for relative in [
        ".claude/settings.json",
        ".codex/config.toml",
        ".factory/settings.json",
    ] {
        assert!(trees.generated(true, relative), "untracked {relative}");
    }
}

#[test]
fn tracked_files_under_provider_folders_are_not_generated() {
    let trees = Trees::new();
    assert!(!trees.generated(false, ".claude/settings.json"));
}

#[test]
fn ordinary_files_are_not_generated() {
    let trees = Trees::new();
    assert!(!trees.generated(true, "uncommitted-fixture.txt"));
    assert!(!trees.generated(false, "tracked.txt"));
}

#[test]
fn project_metadata_is_generated_only_when_its_ids_match_main() {
    let id = "adoption-fixture";
    let matching = Trees::new().main_id(id).checkout_ids(id, id);
    assert!(matching.generated(true, ".gobby/project.json"));
    let other = Trees::new()
        .main_id(id)
        .checkout_ids("other-project", "other-project");
    assert!(!other.generated(true, ".gobby/project.json"));
    let without_main = Trees::new().main_id(id).checkout_ids(id, id);
    assert!(!generated_status_path(
        true,
        ".gobby/project.json",
        &without_main.checkout,
        None
    ));
}
