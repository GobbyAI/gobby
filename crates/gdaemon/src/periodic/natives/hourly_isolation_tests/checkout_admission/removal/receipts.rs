use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;

fn receipts(fixture: &Fixture) -> PathBuf {
    fixture.home.join("state/checkout-removal")
}

fn receipt(fixture: &Fixture, id: Uuid) -> PathBuf {
    receipts(fixture).join(format!("{id}.json"))
}

/// Dropping the expiry future at the effect seam simulates a stop after the
/// reservation commits, before the removal runner starts.
async fn interrupt_before_effect(fixture: &Fixture, gate: &PausedRemoval) -> Result<()> {
    let mut expiry = Box::pin(fixture.run(EXPIRED_WORKTREES));
    tokio::select! {
        result = &mut expiry => {
            result?;
            anyhow::bail!("expiry stopped before it reached the first effect");
        }
        result = tokio::time::timeout(Duration::from_secs(5), gate.entered.notified()) => result?,
    }
    Ok(())
}

#[tokio::test]
async fn failed_receipt_creation_keeps_the_unreserved_row_and_tree() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "no-receipt-writer")?;
    let id = fixture
        .register_expired(Kind::Worktree, "no-receipt-writer", &checkout)
        .await?;
    let outside = tempfile::tempdir()?;
    fs::create_dir_all(receipts(&fixture).parent().context("state directory")?)?;
    symlink(outside.path(), receipts(&fixture))?;

    let _ = fixture.run(EXPIRED_WORKTREES).await;

    assert_eq!(status(&fixture, id).await?, "merged");
    assert!(checkout.join("tracked.txt").is_file());
    assert!(fs::read_dir(outside.path())?.next().is_none());
    Ok(())
}

#[tokio::test]
async fn receipt_before_first_effect_is_private_and_allows_exact_recovery() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-before-effect").await?;
    const SYNTHETIC_CREDENTIAL: &str = "receipt-fixture-user-secret";
    git(
        &fixture.source,
        &[
            "config",
            "remote.receipt.url",
            "https://fixture:receipt-fixture-user-secret@example.invalid/repo",
        ],
    )?;
    interrupt_before_effect(&fixture, &gate).await?;

    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(checkout.join("tracked.txt").is_file());
    let file = receipt(&fixture, id);
    assert_eq!(
        fs::symlink_metadata(&file)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::symlink_metadata(receipts(&fixture))?
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(!fs::read_to_string(&file)?.contains(SYNTHETIC_CREDENTIAL));

    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;
    assert_eq!(report.completed, 1);
    assert!(!checkout.exists());
    assert!(!fixture.rows(Kind::Worktree).await?.contains(&id));
    assert!(!file.exists());
    Ok(())
}

#[tokio::test]
async fn missing_receipt_with_a_tree_preserves_the_row_for_attention() -> Result<()> {
    let (fixture, _, checkout, id) = setup("missing-receipt").await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET status = 'deleting' WHERE id = $1",
            &[&id],
        )
        .await?;

    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;

    assert_eq!(report.completed, 0);
    assert_eq!(report.refused, 1);
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(checkout.join("tracked.txt").is_file());
    Ok(())
}

#[tokio::test]
async fn another_reservation_version_cannot_reuse_a_valid_receipt() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-version").await?;
    interrupt_before_effect(&fixture, &gate).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET updated_at = now() WHERE id = $1",
            &[&id],
        )
        .await?;

    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;

    assert_eq!(report.completed, 0);
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(checkout.join("tracked.txt").is_file());
    Ok(())
}

#[tokio::test]
async fn receipt_symlink_does_not_admit_recovery() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-link").await?;
    interrupt_before_effect(&fixture, &gate).await?;
    let original = receipt(&fixture, id);
    let moved = fixture.home.join("untrusted-receipt.json");
    fs::rename(&original, &moved)?;
    symlink(&moved, &original)?;

    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;

    assert_eq!(report.completed, 0);
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(checkout.join("tracked.txt").is_file());
    assert!(moved.is_file());
    Ok(())
}

#[tokio::test]
async fn receipt_keeps_a_surviving_branch_after_tree_removal() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-partial-effects").await?;
    interrupt_before_effect(&fixture, &gate).await?;
    git(&fixture.source, &["worktree", "remove", path(&checkout)?])?;

    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;

    assert_eq!(report.completed, 0);
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(receipt(&fixture, id).is_file());
    git(
        &fixture.source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/receipt-partial-effects",
        ],
    )?;
    Ok(())
}

#[tokio::test]
async fn receipt_recovers_after_the_tree_and_branch_are_already_removed() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-completed-effects").await?;
    interrupt_before_effect(&fixture, &gate).await?;
    git(&fixture.source, &["worktree", "remove", path(&checkout)?])?;
    git(
        &fixture.source,
        &["branch", "-d", "receipt-completed-effects"],
    )?;

    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;

    assert_eq!(report.completed, 1);
    assert!(!fixture.rows(Kind::Worktree).await?.contains(&id));
    assert!(!receipt(&fixture, id).exists());
    Ok(())
}

#[tokio::test]
async fn absent_checkout_below_a_replaced_parent_does_not_finalize() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-replaced-parent").await?;
    interrupt_before_effect(&fixture, &gate).await?;
    git(&fixture.source, &["worktree", "remove", path(&checkout)?])?;
    git(
        &fixture.source,
        &["branch", "-d", "receipt-replaced-parent"],
    )?;
    let parent = checkout.parent().context("checkout parent")?;
    fs::rename(parent, parent.with_extension("original"))?;
    fs::create_dir(parent)?;

    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;

    assert_eq!(report.completed, 0);
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(receipt(&fixture, id).is_file());
    Ok(())
}

#[tokio::test]
async fn receipt_does_not_let_a_revoked_capture_remove_the_checkout() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-lost-lease").await?;
    let capture = fixture.pool.capture_fence();
    let outcome = capture
        .clone()
        .scope(at_removal(&fixture, &gate, async || {
            assert!(receipt(&fixture, id).is_file());
            assert_eq!(status(&fixture, id).await?, "deleting");
            fixture.pool.revoke_fence();
            Ok(())
        }))
        .await;
    assert!(outcome.is_err());
    assert!(capture.refused());
    assert!(checkout.join("tracked.txt").is_file());
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(receipt(&fixture, id).is_file());
    Ok(())
}
