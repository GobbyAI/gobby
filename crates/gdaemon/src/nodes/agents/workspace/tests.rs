use super::*;

#[tokio::test]
async fn active_checkout_retirement_refuses_a_remote_tracking_base() -> Result<()> {
    assert_active_preflight_refuses(
        "origin/main",
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    )
    .await
}

#[tokio::test]
async fn active_checkout_retirement_refuses_an_executable_filter() -> Result<()> {
    assert_active_preflight_refuses("main", &["config", "filter.fixture.clean", "cat"]).await
}

async fn assert_active_preflight_refuses(base: &str, config: &[&str]) -> Result<()> {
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
    };

    let error = create(&record)
        .await
        .expect_err("active preflight must refuse creation");

    assert!(
        error
            .to_string()
            .contains("cannot be verified for retirement")
    );
    assert!(!record.path.exists());
    let branches = creation_git(
        &git,
        &record.source_root,
        &["branch", "--list", &record.branch_name],
    )
    .await?;
    assert!(branches.trim().is_empty());
    Ok(())
}
