use super::*;

#[path = "../../../../../tests/support/paused_checkout_removal.rs"]
mod paused_checkout_removal;

use paused_checkout_removal::PausedRemoval;

async fn setup(branch: &str) -> Result<(Fixture, Arc<PausedRemoval>, PathBuf, Uuid)> {
    let effects = Arc::new(PausedRemoval::default());
    let fixture = Fixture::with_effects(Some(effects.clone())).await?;
    effects.bind(Arc::new(AgentEffects::new(
        fixture.home.clone(),
        None,
        fixture.pool.clone(),
    )));
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, branch)?;
    let id = fixture
        .register_expired(Kind::Worktree, branch, &checkout)
        .await?;
    Ok((fixture, effects, checkout, id))
}

async fn at_removal<T>(
    fixture: &Fixture,
    gate: &PausedRemoval,
    ready: impl AsyncFnOnce() -> Result<T>,
) -> Result<T> {
    let expiry = fixture.run(EXPIRED_WORKTREES);
    tokio::pin!(expiry);
    tokio::select! {
        result = &mut expiry => {
            result?;
            anyhow::bail!("expiry finished before reaching the physical removal");
        }
        result = tokio::time::timeout(Duration::from_secs(5), gate.entered.notified()) => result?,
    }
    let result = tokio::time::timeout(Duration::from_secs(5), ready()).await;
    gate.resume.notify_one();
    tokio::time::timeout(Duration::from_secs(10), expiry)
        .await
        .context("expiry must finish after the physical effect is released")??;
    result.context("ordered checkout contender must remain bounded")?
}

#[tokio::test]
async fn expiry_reserved_first_does_not_bind_a_concurrent_registration() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("expiry-first").await?;
    let state = at_removal(&fixture, &gate, async || {
        let session = register(&fixture, "arrived-during-expiry", &checkout).await?;
        workspace_for(&fixture, session).await
    })
    .await?;
    assert_eq!(state, None, "the hook bound a checkout already in removal");
    assert!(!checkout.exists());
    assert!(!fixture.rows(Kind::Worktree).await?.contains(&id));
    Ok(())
}

#[tokio::test]
async fn expiry_refuses_a_replacement_at_the_same_canonical_path() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("replaced-checkout").await?;
    at_removal(&fixture, &gate, async || {
        let parked = fixture.home.join("original-checkout");
        git(
            &fixture.source,
            &["worktree", "move", path(&checkout)?, path(&parked)?],
        )?;
        git(&parked, &["switch", "--detach"])?;
        git(
            &fixture.source,
            &["worktree", "add", path(&checkout)?, "replaced-checkout"],
        )?;
        Ok(())
    })
    .await?;
    assert!(
        checkout.join("tracked.txt").is_file(),
        "expiry removed a replacement checkout"
    );
    assert!(fixture.rows(Kind::Worktree).await?.contains(&id));
    Ok(())
}

#[tokio::test]
async fn expiry_preserves_the_checkout_after_the_admitted_base_moves() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("changed-base").await?;
    at_removal(&fixture, &gate, async || {
        git(
            &fixture.source,
            &["commit", "--allow-empty", "-m", "new base after admission"],
        )
    })
    .await?;
    assert!(
        checkout.join("tracked.txt").is_file(),
        "expiry used a different base for removal"
    );
    assert!(fixture.rows(Kind::Worktree).await?.contains(&id));
    Ok(())
}

#[tokio::test]
async fn expiry_preserves_the_checkout_after_the_admitted_config_changes() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("changed-config").await?;
    git(&fixture.source, &["config", "core.filemode", "true"])?;
    at_removal(&fixture, &gate, async || {
        git(&fixture.source, &["config", "core.filemode", "false"])
    })
    .await?;
    assert!(
        checkout.join("tracked.txt").is_file(),
        "expiry used a different configuration for removal"
    );
    assert!(fixture.rows(Kind::Worktree).await?.contains(&id));
    Ok(())
}

#[tokio::test]
async fn lost_lease_after_reservation_refuses_the_filesystem_effect() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("lost-removal-lease").await?;
    let mut reached_reservation = false;
    let outcome = at_removal(&fixture, &gate, async || {
        reached_reservation = true;
        fixture.pool.revoke_fence();
        Ok(())
    })
    .await;
    assert!(reached_reservation);
    assert!(
        outcome.is_err(),
        "lease loss must fail the maintenance step"
    );
    assert!(checkout.join("tracked.txt").is_file());
    assert!(fixture.rows(Kind::Worktree).await?.contains(&id));
    Ok(())
}
