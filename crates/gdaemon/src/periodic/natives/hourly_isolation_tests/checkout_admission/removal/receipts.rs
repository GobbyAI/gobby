use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::Mutex;

use tracing::instrument::WithSubscriber;

use super::*;

mod abandoned;
mod startup;

fn receipts(fixture: &Fixture) -> PathBuf {
    fixture.home.join("state/checkout-removal")
}

fn receipt(fixture: &Fixture, id: Uuid) -> PathBuf {
    receipts(fixture).join(format!("{id}.json"))
}

async fn run_captured_expiry(fixture: &Fixture) -> Result<()> {
    use gobby_agents::hourly_isolation::{self, Step};

    hourly_isolation::run(&fixture.family, Step::ExpiredWorktrees, || false).await?;
    Ok(())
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
async fn receipt_recovery_deletes_only_the_admitted_branch_after_tree_removal() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-partial-effects").await?;
    interrupt_before_effect(&fixture, &gate).await?;
    git(&fixture.source, &["worktree", "remove", path(&checkout)?])?;

    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;

    assert_eq!(report.completed, 1);
    assert!(!fixture.rows(Kind::Worktree).await?.contains(&id));
    assert!(!receipt(&fixture, id).exists());
    let branch = Command::new("git")
        .current_dir(&fixture.source)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/receipt-partial-effects",
        ])
        .status()?;
    assert_eq!(branch.code(), Some(1));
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
        .scope(at_expiry(
            run_captured_expiry(&fixture),
            &gate,
            async || {
                assert!(receipt(&fixture, id).is_file());
                assert_eq!(status(&fixture, id).await?, "deleting");
                fixture.pool.revoke_fence();
                Ok(())
            },
        ))
        .await;
    assert!(outcome.is_err());
    assert!(capture.refused());
    assert!(checkout.join("tracked.txt").is_file());
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(receipt(&fixture, id).is_file());
    Ok(())
}

#[tokio::test]
async fn abandoned_receipt_and_temporary_file_do_not_block_new_expiry() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-abandoned").await?;
    interrupt_before_effect(&fixture, &gate).await?;
    let file = receipt(&fixture, id);
    fs::copy(
        &file,
        receipts(&fixture).join(format!(".{id}.json.tmp-abandoned")),
    )?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET status = 'merged' WHERE id = $1",
            &[&id],
        )
        .await?;

    gate.resume.notify_one();
    tokio::time::timeout(Duration::from_secs(10), fixture.run(EXPIRED_WORKTREES)).await??;
    assert!(!checkout.exists());
    assert!(!file.exists());
    assert!(!fixture.rows(Kind::Worktree).await?.contains(&id));
    Ok(())
}

#[tokio::test]
async fn publication_and_cleanup_serialize_even_when_a_reservation_moves() -> Result<()> {
    use gobby_core::checkout_admission::removal::{Receipt, ReceiptError};
    use gobby_core::durable_file::try_exclusive_lock;

    let (fixture, gate, _, id) = setup("receipt-publish-lock").await?;
    interrupt_before_effect(&fixture, &gate).await?;
    let original: Receipt = serde_json::from_slice(&fs::read(receipt(&fixture, id))?)?;
    let mut successor = original.clone();
    successor.reservation.version = "successor".into();
    successor.reservation.path = fixture.home.join("moved-checkout");

    let directory = fs::File::open(receipts(&fixture))?;
    assert!(try_exclusive_lock(&directory)?);
    assert_eq!(successor.save(&fixture.home), Err(ReceiptError::Busy));
    assert_eq!(
        original.remove_completed(&fixture.home),
        Err(ReceiptError::Busy)
    );
    assert_eq!(
        Receipt::load(&fixture.home, &original.reservation)?,
        original
    );
    drop(directory);

    successor.save(&fixture.home)?;
    assert_eq!(
        original.remove_completed(&fixture.home),
        Err(ReceiptError::Changed)
    );
    assert_eq!(
        Receipt::load(&fixture.home, &successor.reservation)?,
        successor
    );
    Ok(())
}

struct ReceiptLog(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for ReceiptLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("receipt log writer lock"))?
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn one_missing_receipt_is_reported_without_stopping_other_recovery() -> Result<()> {
    let (fixture, gate, valid, valid_id) = setup("receipt-valid-later").await?;
    git(
        &fixture.source,
        &[
            "config",
            "remote.privacy.url",
            "https://privacy-fixture-only@example.invalid/repo",
        ],
    )?;
    interrupt_before_effect(&fixture, &gate).await?;
    let invalid = fixture.checkout(Kind::Worktree, "receipt-private-path")?;
    let invalid_id = fixture
        .register_expired(Kind::Worktree, "receipt-private-path", &invalid)
        .await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET status = 'deleting', created_at = now() + interval '1 second'
             WHERE id = $1",
            &[&invalid_id],
        )
        .await?;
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

    assert_eq!(report.completed, 1);
    assert_eq!(report.refused, 1);
    assert!(!valid.exists());
    assert!(!fixture.rows(Kind::Worktree).await?.contains(&valid_id));
    assert_eq!(status(&fixture, invalid_id).await?, "deleting");
    assert!(invalid.join("tracked.txt").is_file());
    let bytes = logs
        .lock()
        .map_err(|_| anyhow::anyhow!("capture receipt diagnostics"))?;
    let log = std::str::from_utf8(&bytes)?;
    let id = invalid_id.to_string();
    let notices: Vec<_> = log.lines().filter(|line| line.contains(&id)).collect();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("receipt_missing"));
    assert!(!log.contains(path(&invalid)?));
    assert!(!log.contains("privacy-fixture-only"));
    Ok(())
}

#[tokio::test]
async fn changed_branch_witness_preserves_the_existing_tree() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-branch-moved").await?;
    interrupt_before_effect(&fixture, &gate).await?;
    let changed = Command::new("git")
        .current_dir(&fixture.source)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-m",
            "changed removal ref",
        ])
        .output()?;
    assert!(changed.status.success());
    let changed = std::str::from_utf8(&changed.stdout)?.trim();
    git(
        &fixture.source,
        &["update-ref", "refs/heads/receipt-branch-moved", changed],
    )?;

    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;

    assert_eq!(report.completed, 0);
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(checkout.join("tracked.txt").is_file());
    let revisions = Command::new("git")
        .current_dir(&fixture.source)
        .args(["rev-parse", "--verify", "refs/heads/receipt-branch-moved"])
        .output()?;
    assert!(revisions.status.success());
    assert_eq!(std::str::from_utf8(&revisions.stdout)?.trim(), changed);
    Ok(())
}

#[tokio::test]
async fn reused_branch_at_the_same_oid_is_kept_for_the_other_worktree() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-branch-reused").await?;
    interrupt_before_effect(&fixture, &gate).await?;
    git(&fixture.source, &["worktree", "remove", path(&checkout)?])?;
    let other = checkout.with_file_name("other-worktree");
    git(
        &fixture.source,
        &["worktree", "add", path(&other)?, "receipt-branch-reused"],
    )?;

    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;

    assert_eq!(report.completed, 0);
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(other.join("tracked.txt").is_file());
    git(
        &fixture.source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/receipt-branch-reused",
        ],
    )?;
    Ok(())
}

#[tokio::test]
async fn ref_transaction_refuses_a_base_moved_after_the_final_read() -> Result<()> {
    use gobby_core::checkout_admission::{Kind as CheckoutKind, removal::Witness};

    let (fixture, _, checkout, _) = setup("conditional-ref-delete").await?;
    let witness = Witness::observe(
        CheckoutKind::Worktree,
        &checkout,
        &fixture.source,
        Some("conditional-ref-delete"),
        Some("main"),
    )?;
    git(&fixture.source, &["worktree", "remove", path(&checkout)?])?;
    let mut reached = false;
    let removal = witness.delete_branch(&checkout, &fixture.source, || {
        reached = true;
        git(
            &fixture.source,
            &["commit", "--allow-empty", "-m", "late base move"],
        )
        .expect("fixture moves the base after verification");
        true
    });
    assert!(reached);
    assert!(removal.is_err());
    git(
        &fixture.source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/conditional-ref-delete",
        ],
    )?;
    Ok(())
}

#[tokio::test]
async fn receipt_does_not_let_a_superseded_capture_remove_the_checkout() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-replaced-lease").await?;
    let capture = fixture.pool.capture_fence();
    let outcome = capture
        .clone()
        .scope(at_expiry(
            run_captured_expiry(&fixture),
            &gate,
            async || {
                assert!(receipt(&fixture, id).is_file());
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
            },
        ))
        .await;

    assert!(outcome.is_err());
    assert!(capture.refused());
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(checkout.join("tracked.txt").is_file());
    assert!(receipt(&fixture, id).is_file());
    Ok(())
}

#[tokio::test]
async fn deleting_clone_with_a_tree_needs_a_receipt_for_recovery() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Clone, "receipt-clone")?;
    let id = fixture
        .register_expired(Kind::Clone, "receipt-clone", &checkout)
        .await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE clones SET status = 'deleting' WHERE id = $1",
            &[&id],
        )
        .await?;

    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;

    assert_eq!(report.attempted, 1);
    assert_eq!(report.refused, 1);
    assert!(fixture.rows(Kind::Clone).await?.contains(&id));
    assert!(checkout.join("tracked.txt").is_file());
    Ok(())
}

#[tokio::test]
async fn malformed_or_public_receipt_preserves_the_checkout() -> Result<()> {
    let (fixture, gate, checkout, id) = setup("receipt-invalid-file").await?;
    interrupt_before_effect(&fixture, &gate).await?;
    let file = receipt(&fixture, id);
    let original = fs::read(&file)?;
    fs::write(&file, b"{missing value")?;
    let malformed = gobby_agents::recovery::recover_deleting(&fixture.family).await;
    assert_eq!(malformed.refused, 1);
    assert!(checkout.join("tracked.txt").is_file());

    fs::write(&file, original)?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
    let public = gobby_agents::recovery::recover_deleting(&fixture.family).await;
    assert_eq!(public.refused, 1);
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(checkout.join("tracked.txt").is_file());
    Ok(())
}
