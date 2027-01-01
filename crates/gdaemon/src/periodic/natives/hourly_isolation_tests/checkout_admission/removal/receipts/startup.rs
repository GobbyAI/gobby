use gobby_agents::CheckoutsFamily;
use gobby_agents::recovery::{WorktreeDeleteRecovery, WorktreeRecoverySlot};
use gobby_core::checkout_admission::{
    Kind as CheckoutKind,
    removal::{Receipt, ReceiptIntent, Reservation, Witness},
};
use gobby_core::family::lifecycle::SpawnKind;
use gobby_core::recovery_step::{NativeRecoveryStep, StepInput, StepOutput};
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

/// The fixture's context in a daemon whose recovery slot owns the worktree rows.
fn slot_context(fixture: &Fixture) -> FamilyContext {
    let mut extensions = Extensions::new();
    let effects: Arc<dyn MachineEffects> = Arc::new(AgentEffects::new(
        fixture.home.clone(),
        None,
        Arc::clone(&fixture.pool),
    ));
    extensions.insert(effects);
    extensions.insert(WorktreeRecoverySlot);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&fixture.pool)),
        config,
        home: fixture.home.clone(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

/// Waits until `id` has left `kind`'s table.
async fn gone(fixture: &Fixture, kind: Kind, id: Uuid) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(20), async {
        while fixture.rows(kind).await?.contains(&id) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    })
    .await
    .with_context(|| format!("{} row {id} was not recovered", kind.directory()))?
}

/// With the slot owning worktree rows, the family's startup pass finishes the clone and leaves
/// the younger worktree, which it would take first; the slot's step then finishes that
/// worktree and no row that started deleting after it ran.
#[tokio::test]
async fn the_recovery_slot_finishes_the_worktrees_the_family_leaves() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let mut checkouts = Vec::new();
    for (kind, branch) in [
        (Kind::Clone, "family-clone"),
        (Kind::Worktree, "slot-tree"),
        (Kind::Worktree, "late-tree"),
        (Kind::Clone, "late-clone"),
    ] {
        let path = fixture.checkout(kind, branch)?;
        let id = fixture.register_expired(kind, branch, &path).await?;
        checkouts.push((kind, branch, path, id));
    }
    for (kind, branch, path, id) in &checkouts[..2] {
        reserve(&fixture, *kind, *id, path, branch).await?;
    }
    let context = slot_context(&fixture);
    let family = CheckoutsFamily::new();
    <CheckoutsFamily as RouteFamily<()>>::start(&family, &context)
        .await
        .map_err(|error| anyhow::anyhow!("checkout family start: {error:?}"))?;
    gone(&fixture, Kind::Clone, checkouts[0].3).await?;
    assert!(
        fixture
            .rows(Kind::Worktree)
            .await?
            .contains(&checkouts[1].3)
            && checkouts[1].2.exists(),
        "the family leaves the worktree to the slot"
    );

    let step = WorktreeDeleteRecovery::default();
    let output = step
        .run(
            &context,
            StepInput {
                spawn: SpawnKind::FirstStart,
                restart_horizon_ms: 0,
                drain: None,
                outcome: None,
                barrier: None,
                barrier_complete: None,
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("recovery step: {error:?}"))?;
    assert_eq!(output, StepOutput::Done);
    for (kind, branch, path, id) in &checkouts[2..] {
        reserve(&fixture, *kind, *id, path, branch).await?;
    }
    gone(&fixture, Kind::Worktree, checkouts[1].3).await?;
    assert!(!checkouts[1].2.exists());
    assert_eq!(
        fixture.rows(Kind::Worktree).await?,
        BTreeSet::from([checkouts[2].3])
    );
    assert_eq!(
        fixture.rows(Kind::Clone).await?,
        BTreeSet::from([checkouts[3].3])
    );
    assert!(checkouts[2].2.exists() && checkouts[3].2.exists());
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
