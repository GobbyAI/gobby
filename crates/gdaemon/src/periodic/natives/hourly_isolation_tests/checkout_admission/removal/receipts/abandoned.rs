use gobby_core::admission::Caller;

use super::*;

async fn mark_stale(fixture: &Fixture, id: Uuid) -> Result<Caller> {
    let connection = fixture.pool.get().await?;
    connection
        .execute(
            "UPDATE worktrees SET status='active', last_activity_at='2020-01-01',
                updated_at='2020-01-01' WHERE id=$1",
            &[&id],
        )
        .await?;
    let owner: Uuid = connection
        .query_one(
            "SELECT owner_user_id FROM machines WHERE id=$1",
            &[&fixture.machine],
        )
        .await?
        .get(0);
    Ok(Caller::ApiKey {
        user_id: owner.to_string(),
        machine_id: fixture.machine.to_string(),
        key_id: Uuid::nil().to_string(),
    })
}

async fn cleanup(fixture: &Fixture, caller: &Caller) -> Result<()> {
    gobby_agents::mcp::call(
        &fixture.family,
        fixture.project,
        caller,
        "gobby-worktrees",
        "cleanup_stale_worktrees",
        &json!({"dry_run": false, "delete_git": true}),
    )
    .await?;
    Ok(())
}

async fn status_after_recovery(fixture: &Fixture, id: Uuid) -> Result<Option<String>> {
    fixture
        .pool
        .get()
        .await?
        .query_opt("SELECT status FROM worktrees WHERE id = $1", &[&id])
        .await?
        .map(|row| row.try_get(0))
        .transpose()
        .context("read the recovered worktree row")
}

#[tokio::test]
async fn abandoned_cleanup_refusal_restores_the_reserved_row() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("abandoned-refusal").await?;
    let caller = mark_stale(&fixture, id).await?;
    let (reserved, saved) = at_expiry(cleanup(&fixture, &caller), &gate, async || {
        fs::write(checkout.join("dirty.txt"), "preserve this work")?;
        Ok((status(&fixture, id).await?, receipt(&fixture, id).is_file()))
    })
    .await?;

    assert_eq!(reserved, "deleting");
    assert!(saved);
    assert_eq!(status(&fixture, id).await?, "abandoned");
    assert!(checkout.join("dirty.txt").is_file());
    Ok(())
}

async fn abandon_before_recovery(
    fixture: &Fixture,
    gate: &PausedRemoval,
    checkout: &Path,
    id: Uuid,
    tree_removed: bool,
) -> Result<(String, bool, bool)> {
    let caller = mark_stale(fixture, id).await?;
    let mut observed = None;
    let outcome = at_expiry(cleanup(fixture, &caller), gate, async || {
        observed = Some((status(fixture, id).await?, receipt(fixture, id).is_file()));
        if tree_removed {
            git(&fixture.source, &["worktree", "remove", path(checkout)?])?;
        }
        fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                &[&DEPLOYMENT],
            )
            .await?;
        fixture.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
        Ok(())
    })
    .await;
    let (reserved, saved) = observed.context("cleanup must reach the physical effect")?;
    Ok((reserved, saved, outcome.is_err()))
}

#[tokio::test]
async fn interrupted_abandoned_cleanup_recovers_before_tree_removal() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("abandoned-before-tree").await?;
    let (reserved, saved, stopped) =
        abandon_before_recovery(&fixture, &gate, &checkout, id, false).await?;

    assert_eq!(reserved, "deleting");
    assert!(saved && stopped);
    assert!(checkout.exists());
    assert_eq!(status(&fixture, id).await?, "deleting");
    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;
    assert_eq!(report.completed, 1, "{report:?}");
    assert_eq!(
        status_after_recovery(&fixture, id).await?.as_deref(),
        Some("abandoned"),
        "recovery must preserve the admitted row"
    );
    assert!(!checkout.exists());
    git(
        &fixture.source,
        &["show-ref", "--verify", "refs/heads/abandoned-before-tree"],
    )?;
    Ok(())
}

#[tokio::test]
async fn interrupted_abandoned_cleanup_recovers_after_tree_removal() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("abandoned-after-tree").await?;
    let (reserved, saved, stopped) =
        abandon_before_recovery(&fixture, &gate, &checkout, id, true).await?;

    assert_eq!(reserved, "deleting");
    assert!(saved && stopped);
    assert!(!checkout.exists());
    assert_eq!(status(&fixture, id).await?, "deleting");
    git(
        &fixture.source,
        &["show-ref", "--verify", "refs/heads/abandoned-after-tree"],
    )?;
    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;
    assert_eq!(report.completed, 1, "{report:?}");
    assert_eq!(
        status_after_recovery(&fixture, id).await?.as_deref(),
        Some("abandoned"),
        "recovery must preserve the admitted row"
    );
    git(
        &fixture.source,
        &["show-ref", "--verify", "refs/heads/abandoned-after-tree"],
    )?;
    Ok(())
}

#[tokio::test]
async fn interrupted_abandoned_cleanup_preserves_new_dirty_files() -> Result<()> {
    let branch = "abandoned-new-dirty-file";
    let (fixture, gate, checkout, id) = setup(branch).await?;
    let (reserved, saved, stopped) =
        abandon_before_recovery(&fixture, &gate, &checkout, id, false).await?;
    assert_eq!(reserved, "deleting");
    assert!(saved && stopped);
    let dirty_path = checkout.join("new-local-work.txt");
    fs::write(&dirty_path, "keep this local work")?;

    let logs = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&logs);
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || ReceiptLog(Arc::clone(&writer)))
        .finish();
    let report = gobby_agents::recovery::recover_deleting(&fixture.family)
        .with_subscriber(subscriber)
        .await;

    assert_eq!((report.completed, report.refused, report.failed), (0, 1, 0));
    assert_eq!(status(&fixture, id).await?, "abandoned");
    assert_eq!(fs::read_to_string(dirty_path)?, "keep this local work");
    git(
        &fixture.source,
        &["show-ref", "--verify", &format!("refs/heads/{branch}")],
    )?;
    let bytes = logs
        .lock()
        .map_err(|_| anyhow::anyhow!("capture receipt diagnostics"))?;
    let log = std::str::from_utf8(&bytes)?;
    assert!(
        log.lines()
            .any(|line| line.contains(&id.to_string()) && line.contains("checkout_recovery_dirty"))
    );
    Ok(())
}
