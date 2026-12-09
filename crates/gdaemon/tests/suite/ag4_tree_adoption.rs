//! Refusal ordering and generated-file hygiene from team_tree_adoption.py and
//! isolation_git_hygiene.py. All Git and metadata fixtures are temporary.

use anyhow::{Context, Result, ensure};
use gobby_daemon::tree_adoption::{AdoptionTree, adoption_refusal};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

const BASE: &str = "main";
const LEAF: &str = "leaf";
const PROJECT: &str = "adoption-fixture";

fn path_text(path: &Path) -> &str {
    path.to_str().expect("UTF-8 temporary path")
}

fn tree(path: &Path) -> AdoptionTree {
    AdoptionTree {
        id: "tree-fixture".into(),
        project_id: PROJECT.into(),
        task_id: None,
        branch_name: LEAF.into(),
        base_branch: Some(BASE.into()),
        worktree_path: path_text(path).into(),
        status_live: true,
    }
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "fixture git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

struct Fixture {
    _temp: TempDir,
    main: PathBuf,
    checkout: PathBuf,
    record: AdoptionTree,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let main = root.join("main");
        let checkout = root.join("leaf");
        fs::create_dir(&main)?;
        git(&main, &["init", "--initial-branch=main"])?;
        git(&main, &["config", "user.name", "Adoption fixture"])?;
        git(&main, &["config", "user.email", "adoption@example.invalid"])?;
        fs::create_dir(main.join(".gobby"))?;
        fs::write(main.join(".gobby/keep"), "tracked directory\n")?;
        fs::write(main.join("tracked.txt"), "fixture\n")?;
        git(&main, &["add", "."])?;
        git(&main, &["commit", "-m", "fixture"])?;
        git(
            &main,
            &["worktree", "add", "-b", LEAF, path_text(&checkout)],
        )?;
        fs::write(
            main.join(".gobby/project.json"),
            serde_json::to_vec(&json!({"id": PROJECT}))?,
        )?;
        let record = tree(&checkout);
        Ok(Self {
            _temp: temp,
            main,
            checkout,
            record,
        })
    }

    fn write(&self, relative: &str, content: &str) -> Result<()> {
        let path = self.checkout.join(relative);
        fs::create_dir_all(path.parent().context("fixture parent")?)?;
        fs::write(path, content)?;
        Ok(())
    }

    fn metadata(&self, id: &str, parent_id: &str) -> Result<()> {
        self.write(".gobby/project.json", &json!({
            "id": id, "parent_project_id": parent_id, "parent_project_path": path_text(&self.main),
        }).to_string())
    }

    async fn refusal(&self) -> Option<String> {
        adoption_refusal(&self.record, BASE, LEAF, path_text(&self.main)).await
    }
}

#[tokio::test]
async fn wrong_branch_precedes_checkout_inspection() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut record = tree(&temp.path().join("missing"));
    record.branch_name = "other".into();
    assert_eq!(
        adoption_refusal(&record, BASE, LEAF, path_text(temp.path()))
            .await
            .as_deref(),
        Some("it is on other, not leaf")
    );
    Ok(())
}

#[tokio::test]
async fn wrong_branch_precedes_wrong_base() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut record = tree(&temp.path().join("missing"));
    record.branch_name = "other".into();
    record.base_branch = Some("wrong".into());
    assert_eq!(
        adoption_refusal(&record, BASE, LEAF, path_text(temp.path()))
            .await
            .as_deref(),
        Some("it is on other, not leaf")
    );
    Ok(())
}

#[tokio::test]
async fn missing_base_uses_python_none_text() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut record = tree(&temp.path().join("missing"));
    record.base_branch = None;
    assert_eq!(
        adoption_refusal(&record, BASE, LEAF, path_text(temp.path()))
            .await
            .as_deref(),
        Some("it is based on None, not main")
    );
    Ok(())
}

#[tokio::test]
async fn wrong_base_precedes_dirty_tree() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.write("uncommitted-fixture.txt", "dirty")?;
    fixture.record.base_branch = Some("wrong".into());
    assert_eq!(
        fixture.refusal().await.as_deref(),
        Some("it is based on wrong, not main")
    );
    Ok(())
}

#[tokio::test]
async fn unreadable_git_status_refuses() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let record = tree(temp.path());
    assert_eq!(
        adoption_refusal(&record, BASE, LEAF, path_text(temp.path()))
            .await
            .as_deref(),
        Some("its status could not be read")
    );
    Ok(())
}

#[tokio::test]
async fn generated_only_dirt_is_eligible() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write(".mcp.json", "{}")?;
    fixture.write(".claude/settings.json", "{}")?;
    fixture.metadata(PROJECT, PROJECT)?;
    let status = git(&fixture.checkout, &["status", "--porcelain"])?;
    ensure!(
        status.lines().any(|line| line == "?? .mcp.json"),
        "unexpected fixture status: {status:?}"
    );
    ensure!(
        status.lines().any(|line| line == "?? .claude/"),
        "unexpected fixture status: {status:?}"
    );
    ensure!(
        status.lines().any(|line| line == "?? .gobby/project.json"),
        "unexpected fixture status: {status:?}"
    );
    assert_eq!(fixture.refusal().await, None);
    Ok(())
}

#[tokio::test]
async fn tracked_modified_claude_file_refuses() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write(".claude/settings.json", "{}\n")?;
    git(&fixture.checkout, &["add", ".claude/settings.json"])?;
    git(&fixture.checkout, &["commit", "-m", "tracked settings"])?;
    fixture.write(".claude/settings.json", "{\"changed\": true}\n")?;
    let status = git(&fixture.checkout, &["status", "--porcelain"])?;
    ensure!(
        status
            .lines()
            .any(|line| line == " M .claude/settings.json"),
        "unexpected fixture status: {status:?}"
    );
    assert_eq!(
        fixture.refusal().await.as_deref(),
        Some("it has uncommitted changes")
    );
    Ok(())
}

#[tokio::test]
async fn ordinary_untracked_file_refuses() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write("uncommitted-fixture.txt", "dirty")?;
    assert_eq!(
        fixture.refusal().await.as_deref(),
        Some("it has uncommitted changes")
    );
    Ok(())
}

#[tokio::test]
async fn metadata_ids_must_match_main() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.metadata("other-project", "other-project")?;
    assert_eq!(
        fixture.refusal().await.as_deref(),
        Some("it has uncommitted changes")
    );
    Ok(())
}

#[tokio::test]
async fn clean_checkout_is_eligible() -> Result<()> {
    let fixture = Fixture::new()?;
    ensure!(git(&fixture.checkout, &["status", "--porcelain"])?.is_empty());
    assert_eq!(fixture.refusal().await, None);
    Ok(())
}
