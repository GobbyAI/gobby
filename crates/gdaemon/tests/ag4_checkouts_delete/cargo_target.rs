use super::*;
use gobby_daemon::nodes::agents::sandbox::checkout_component;

fn targets(fixture: &Fixture) -> Result<[PathBuf; 3]> {
    let build = fixture._home.path().canonicalize()?.join("cache");
    let component = checkout_component(&fixture.checkout);
    let project = build
        .join("cargo-target-v2")
        .join(fixture.project.to_string());
    Ok([
        project.join(&component),
        project.join(format!("{component}-agent")),
        build.join("sandbox/cargo-target").join(component),
    ])
}

fn arguments(fixture: &Fixture) -> Value {
    match fixture.kind {
        Kind::Worktree => json!({"worktree_id": fixture.id}),
        Kind::Clone => json!({"clone_id": fixture.id}),
    }
}

async fn removes_targets(kind: Kind) -> Result<()> {
    let fixture = Fixture::open(kind).await?;
    let targets = targets(&fixture)?;
    for target in &targets {
        std::fs::create_dir_all(target.join("debug"))?;
        std::fs::write(target.join("debug/artifact"), "temporary build artifact")?;
    }
    let unrelated = targets[0]
        .parent()
        .context("project cache")?
        .join("unrelated-checkout");
    std::fs::create_dir(&unrelated)?;
    let _reply = fixture.mcp_delete(&arguments(&fixture)).await;
    fixture.assert_deleted().await?;
    for target in targets {
        assert!(
            !target.exists(),
            "Cargo target remains: {}",
            target.display()
        );
    }
    assert!(unrelated.is_dir());
    Ok(())
}

#[tokio::test]
async fn worktree_delete_removes_three_cargo_targets() -> Result<()> {
    removes_targets(Kind::Worktree).await
}

#[tokio::test]
async fn clone_delete_removes_three_cargo_targets() -> Result<()> {
    removes_targets(Kind::Clone).await
}

#[tokio::test]
async fn missing_cargo_targets_are_clean() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let targets = targets(&fixture)?;
    assert!(targets.iter().all(|target| !target.exists()));
    let _reply = fixture.mcp_delete(&arguments(&fixture)).await;
    fixture.assert_deleted().await?;
    assert!(targets.iter().all(|target| !target.exists()));
    Ok(())
}

async fn keeps_row_on_cleanup_error(kind: Kind, deleted_field: &str, prefix: &str) -> Result<()> {
    let fixture = Fixture::open(kind).await?;
    let [target, ..] = targets(&fixture)?;
    // A regular file where a cache directory is expected is a safe, deterministic
    // removal error, independent of the uid running this fixture.
    std::fs::create_dir_all(target.parent().context("project cache")?)?;
    std::fs::write(&target, "not a directory")?;
    let reply = fixture.mcp_delete(&arguments(&fixture)).await;
    assert_eq!(reply["error_code"], "cargo_target_cleanup_failed");
    assert_eq!(reply["success"], false);
    assert_eq!(reply[deleted_field], true);
    assert!(
        reply["error"]
            .as_str()
            .is_some_and(|message| message.starts_with(prefix)),
        "{reply}"
    );
    assert_eq!(fixture.row_status().await?, Some("deleting".into()));
    assert!(!fixture.checkout.exists());
    assert!(target.is_file());
    Ok(())
}

#[tokio::test]
async fn worktree_cargo_cleanup_failure_keeps_row() -> Result<()> {
    keeps_row_on_cleanup_error(
        Kind::Worktree,
        "git_deleted",
        "Git worktree files were deleted, but Cargo target cleanup failed: ",
    )
    .await
}

#[tokio::test]
async fn clone_cargo_cleanup_failure_keeps_row() -> Result<()> {
    keeps_row_on_cleanup_error(
        Kind::Clone,
        "files_deleted",
        "Clone files were deleted, but Cargo target cleanup failed: ",
    )
    .await
}
