use gobby_agents::CheckoutsFamily;
use gobby_core::checkout_admission::{
    Kind as CheckoutKind,
    removal::{Receipt, ReceiptIntent, Reservation, Witness},
};
use gobby_core::route_family::RouteFamily;
use postgres::fallible_iterator::FallibleIterator;

use super::*;

async fn reserve(
    fixture: &Fixture,
    kind: Kind,
    id: Uuid,
    checkout: &Path,
    branch: &str,
) -> Result<String> {
    let version: String = fixture
        .pool
        .get()
        .await?
        .query_one(
            &format!(
                "UPDATE {} SET status='deleting', updated_at=clock_timestamp()
                 WHERE id=$1 RETURNING xmin::text",
                kind.directory(),
            ),
            &[&id],
        )
        .await?
        .get(0);
    let kind = match kind {
        Kind::Worktree => CheckoutKind::Worktree,
        Kind::Clone => CheckoutKind::Clone,
    };
    let witness = Witness::observe(kind, checkout, &fixture.source, Some(branch), Some("main"))?;
    let receipt = Receipt {
        reservation: Reservation {
            machine: fixture.machine,
            project: fixture.project,
            row: id,
            version: version.clone(),
            kind,
            path: checkout.to_owned(),
            source: fixture.source.clone(),
        },
        epoch: fixture
            .pool
            .effective_capture()
            .captured_epoch()
            .context("fixture lease")?,
        intent: ReceiptIntent::Delete,
        witness,
    };
    receipt.save(&fixture.home)?;
    Ok(version)
}

#[tokio::test]
async fn startup_recovers_only_captured_checkout_versions() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let mut checkouts = Vec::new();
    for (kind, branch) in [
        (Kind::Worktree, "captured-tree"),
        (Kind::Clone, "captured-clone"),
        (Kind::Worktree, "late-tree"),
        (Kind::Clone, "late-clone"),
        (Kind::Worktree, "replaced-tree"),
        (Kind::Clone, "replaced-clone"),
    ] {
        let path = fixture.checkout(kind, branch)?;
        let id = fixture.register_expired(kind, branch, &path).await?;
        checkouts.push((kind, branch, path, id));
    }
    let mut initial = Vec::new();
    for (kind, branch, path, id) in checkouts.iter().take(2).chain(checkouts.iter().skip(4)) {
        initial.push(reserve(&fixture, *kind, *id, path, branch).await?);
    }
    let url = fixture.database.url().to_owned();
    let listener = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut listener = connect_readwrite_without_grant(&url)?;
        listener.batch_execute(
            "CREATE FUNCTION fixture_recovery_deleted() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 PERFORM pg_notify('fixture_recovery_deleted', OLD.id::text);
                 RETURN OLD;
             END;
             $$;
             CREATE TRIGGER fixture_recovery_deleted AFTER DELETE ON worktrees
             FOR EACH ROW EXECUTE FUNCTION fixture_recovery_deleted();
             CREATE TRIGGER fixture_recovery_deleted AFTER DELETE ON clones
             FOR EACH ROW EXECUTE FUNCTION fixture_recovery_deleted();
             LISTEN fixture_recovery_deleted;",
        )?;
        Ok(listener)
    })
    .await??;
    let family = CheckoutsFamily::new();
    let starting = tokio::time::Instant::now();
    <CheckoutsFamily as RouteFamily<()>>::start(&family, &fixture.family)
        .await
        .map_err(|error| anyhow::anyhow!("checkout family start: {error:?}"))?;
    let mut after_start = Vec::new();
    for (kind, branch, path, id) in &checkouts[2..] {
        after_start.push(reserve(&fixture, *kind, *id, path, branch).await?);
    }
    assert!(
        starting.elapsed() < Duration::from_secs(5),
        "late and replacement receipts must be committed before the startup effect can run"
    );
    assert_ne!(&initial[2..], &after_start[2..], "fresh deleting versions");

    // The two expected deletions are the oldest candidates. The notifications
    // arrive after commit, once the pass has visited the younger candidates.
    let deleted = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut listener = listener;
        let mut notifications = listener.notifications();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut deleted = BTreeSet::new();
        for _ in 0..2 {
            let notification = notifications
                .timeout_iter(deadline.saturating_duration_since(std::time::Instant::now()))
                .next()?
                .context("captured worktree and clone must both finish")?;
            deleted.insert(notification.payload().parse::<Uuid>()?);
        }
        Ok(deleted)
    })
    .await??;
    assert_eq!(deleted, BTreeSet::from([checkouts[0].3, checkouts[1].3]));

    let worktrees = fixture.rows(Kind::Worktree).await?;
    let clones = fixture.rows(Kind::Clone).await?;
    let retained: Vec<_> = checkouts
        .iter()
        .map(|(kind, branch, path, id)| {
            let rows = match kind {
                Kind::Worktree => &worktrees,
                Kind::Clone => &clones,
            };
            (*branch, rows.contains(id), path.exists())
        })
        .collect();
    assert_eq!(
        retained,
        [
            ("captured-tree", false, false),
            ("captured-clone", false, false),
            ("late-tree", true, true),
            ("late-clone", true, true),
            ("replaced-tree", true, true),
            ("replaced-clone", true, true),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn recovery_preserves_a_row_with_missing_or_unknown_removal_intent() -> Result<()> {
    for invalid in [None, Some("unknown-intent")] {
        let (fixture, gate, checkout, id) = setup("intent-unproven").await?;
        interrupt_before_effect(&fixture, &gate).await?;
        let receipt_path = receipt(&fixture, id);
        let mut document: Value = serde_json::from_slice(&fs::read(&receipt_path)?)?;
        let fields = document
            .as_object_mut()
            .context("checkout receipt object")?;
        match invalid {
            Some(intent) => {
                fields.insert("intent".into(), json!(intent));
            }
            None => {
                fields.remove("intent");
            }
        }
        fs::write(&receipt_path, serde_json::to_vec(&document)?)?;

        let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;
        assert_eq!(report.refused, 1, "invalid intent {invalid:?}: {report:?}");
        assert_eq!(status(&fixture, id).await?, "deleting");
        assert!(checkout.join("tracked.txt").is_file());
        git(
            &fixture.source,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                "refs/heads/intent-unproven",
            ],
        )?;
    }
    Ok(())
}

#[tokio::test]
async fn lost_authority_after_tree_removal_keeps_the_branch_for_takeover() -> Result<()> {
    use gobby_agents::effects::LocalRemovalAdmission;

    let branch = "authority-lost-after-tree";
    let (fixture, _, checkout, id) = setup(branch).await?;
    let version = reserve(&fixture, Kind::Worktree, id, &checkout, branch).await?;
    let home = fixture.home.clone();
    let pool = Arc::clone(&fixture.pool);
    let source = fixture.source.clone();
    let authority = pool.effective_capture();
    let request = LocalWorkspaceRemove {
        project_id: fixture.project,
        mode: WorkspaceMode::Worktree,
        path: checkout.clone(),
        branch_name: Some(branch.into()),
        source_root: source.clone(),
        base_branch: Some("main".into()),
        force: false,
        force_delete_branch: false,
        merged_into: None,
        surface: LocalRemovalSurface::Recovery,
        leaving_session: None,
        admission: Some(LocalRemovalAdmission {
            reservation: Reservation {
                machine: fixture.machine,
                project: fixture.project,
                row: id,
                version,
                kind: CheckoutKind::Worktree,
                path: checkout.clone(),
                source: source.clone(),
            },
            authority: authority.clone(),
        }),
    };
    let result = tokio::task::spawn_blocking(move || {
        crate::agent_effects::retire_worktree_at_branch_step(
            &home,
            &request,
            Arc::clone(&pool),
            || {
                git(&source, &["worktree", "remove", path(&request.path)?])?;
                pool.revoke_fence();
                Ok(())
            },
        )
    })
    .await??;

    assert!(
        matches!(result, LocalRemoveOutcome::Incomplete { error_code, git_deleted: true, .. } if error_code == "checkout_ref_changed")
    );
    assert!(authority.refused());
    assert!(!checkout.exists());
    assert_eq!(status(&fixture, id).await?, "deleting");
    assert!(receipt(&fixture, id).is_file());
    git(
        &fixture.source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/authority-lost-after-tree",
        ],
    )?;
    Ok(())
}
