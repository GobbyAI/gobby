use super::*;

#[test]
fn existing_workspace_requires_a_direct_child_of_the_project_root() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path().canonicalize()?;
    let worktree = home.join("worktrees/project/owned");
    let clone = home.join("clones/project/owned");
    let nested = worktree.join("nested");
    let other_project = home.join("worktrees/other/owned");
    for path in [&nested, &clone, &other_project] {
        fs::create_dir_all(path)?;
    }

    assert_eq!(
        existing_workspace_location(&worktree, &home)?,
        (WorkspaceMode::Worktree, worktree)
    );
    assert_eq!(
        existing_workspace_location(&clone, &home)?,
        (WorkspaceMode::Clone, clone)
    );
    for path in [nested, other_project, home.join("clones/project/missing")] {
        assert!(existing_workspace_location(&path, &home).is_err());
    }
    Ok(())
}

#[test]
fn existing_workspace_rejects_a_symlink_to_another_project() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path().canonicalize()?;
    let project = home.join("worktrees/project");
    let other = home.join("worktrees/other/owned");
    fs::create_dir_all(&project)?;
    fs::create_dir_all(&other)?;
    let link = project.join("escape");
    std::os::unix::fs::symlink(&other, &link)?;

    assert!(existing_workspace_location(&link, &home).is_err());
    Ok(())
}

fn existing_workspace_location(given: &Path, home: &Path) -> Result<(WorkspaceMode, PathBuf)> {
    let record = existing_record(
        "project",
        &home.join("checkout"),
        &SpawnWorkspace {
            mode: SpawnMode::Existing,
            path: Some(given.to_str().context("fixture path must be UTF-8")?.into()),
            branch_name: Some("topic".into()),
            base_branch: None,
        },
        home,
    )?;
    Ok((record.mode, record.path))
}

#[tokio::test]
async fn active_checkout_retirement_refuses_a_remote_tracking_base() -> Result<()> {
    let error = refused_creation(
        "origin/main",
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    )
    .await?;
    assert!(
        error
            .to_string()
            .contains("cannot be verified for retirement")
    );
    Ok(())
}

#[tokio::test]
async fn active_checkout_retirement_refuses_an_executable_filter() -> Result<()> {
    let error = refused_creation("main", &["config", "filter.fixture.clean", "cat"]).await?;
    assert!(
        error
            .to_string()
            .contains("cannot be verified for retirement")
    );
    Ok(())
}

async fn refused_creation(base: &str, config: &[&str]) -> Result<anyhow::Error> {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let source = root.join("source");
    fs::create_dir(&source)?;
    let git = DaemonGit::new();
    creation_git(&git, &source, &["init", "-q", "-b", "main"]).await?;
    creation_git(
        &git,
        &source,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "--allow-empty",
            "-m",
            "base",
        ],
    )
    .await?;
    creation_git(&git, &source, config).await?;
    let record = WorkspaceRecord {
        mode: WorkspaceMode::Worktree,
        path: root.join("worktrees/checkout"),
        branch_name: "agent/preflight".into(),
        base_branch: Some(base.into()),
        source_root: source,
        reused: false,
        created: false,
        removal_witness: None,
        stale_removal: None,
    };

    let error = create_for_retirement(&record, true)
        .await
        .expect_err("active preflight must refuse creation");

    assert!(!record.path.exists());
    let branches = creation_git(
        &git,
        &record.source_root,
        &["branch", "--list", &record.branch_name],
    )
    .await?;
    assert!(branches.trim().is_empty());
    Ok(error)
}
