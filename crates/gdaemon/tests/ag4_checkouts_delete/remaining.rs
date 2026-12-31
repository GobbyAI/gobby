//! The checkpoint's additional ordinary deletion and recovery behaviors.

use super::*;
use gobby_daemon::front_door::waivers::{CaseSurface, WaiverManifest};

const DETACHED_WAIVERS: &str = include_str!("detached-waivers.json");
const DETACHED_CASE: &str = include_str!("detached-case.json");

fn detached_case(surface: &str) -> Result<Value> {
    let case: Value = serde_json::from_str(DETACHED_CASE)?;
    Ok(case[surface].clone())
}

#[tokio::test]
async fn detached_landed_ancestor_mcp_delete_obeys_fixture_waiver() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let case = detached_case("mcp")?;
    let waivers = WaiverManifest::parse(DETACHED_WAIVERS)?;
    let _entry = waivers.cite(
        case["waiver"].as_str().context("fixture waiver")?,
        CaseSurface::Keyed {
            key: case["surface"].as_str().context("fixture surface")?,
        },
    )?;
    git(&fixture.checkout, &["checkout", "--detach", "HEAD"])?;
    assert_eq!(git(&fixture.checkout, &["status", "--porcelain"])?, "");
    let reply = fixture
        .mcp_delete(&json!({
            "worktree_id": fixture.id,
            "merged_into": case["arguments"]["merged_into"]
        }))
        .await;
    assert_eq!(
        reply["event"]["event_type"], case["native_response"]["event_type"],
        "clean detached ancestor of named landing branch must delete"
    );
    fixture.assert_deleted().await?;
    fixture.assert_worktree_refs_cleared().await
}

#[tokio::test]
async fn detached_landed_ancestor_http_delete_obeys_fixture_waiver() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let case = detached_case("http")?;
    let waivers = WaiverManifest::parse(DETACHED_WAIVERS)?;
    let path = format!("/api/source-control/worktrees/{}", fixture.id);
    let _entry = waivers.cite(
        case["waiver"].as_str().context("fixture waiver")?,
        CaseSurface::Http {
            method: "DELETE",
            path: &path,
        },
    )?;
    git(&fixture.checkout, &["checkout", "--detach", "HEAD"])?;
    let landing = case["arguments"]["merged_into"]
        .as_str()
        .context("fixture landing")?;
    let mut request = Request::builder()
        .method(Method::DELETE)
        .uri(format!("{path}?merged_into={landing}"))
        .body(Body::empty())?;
    request
        .extensions_mut()
        .insert(Admission::Admitted(Caller::BreakGlass));
    let response = <CheckoutsFamily as RouteFamily<()>>::serve_claim(
        &fixture.family,
        &(),
        ([127, 0, 0, 1], 4100).into(),
        request,
    )
    .await
    .expect_err("native DELETE answers directly");
    assert_eq!(
        json!(response.status().as_u16()),
        case["native_response"]["status"],
        "detached ancestor HTTP deletion status"
    );
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await?)?;
    assert_eq!(body["success"], case["native_response"]["success"]);
    assert_eq!(body["git_deleted"], case["native_response"]["git_deleted"]);
    fixture.assert_deleted().await
}

async fn assert_mismatch(fixture: &Fixture, arguments: Value, code: &str) -> Result<()> {
    let reply = fixture.mcp_delete(&arguments).await;
    assert_eq!(reply["error_code"], code, "branch mismatch must be refused");
    assert_eq!(reply["success"], false);
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert!(fixture.checkout.exists());
    assert!(
        git(
            &fixture.source,
            &["branch", "--list", fixture.kind.branch()]
        )?
        .contains(fixture.kind.branch())
    );
    Ok(())
}

#[tokio::test]
async fn attached_worktree_branch_mismatch_stays_refused() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    git(
        &fixture.checkout,
        &["checkout", "-b", "other-fixture-branch"],
    )?;
    assert_mismatch(
        &fixture,
        json!({"worktree_id": fixture.id, "merged_into": "main"}),
        "worktree_branch_mismatch",
    )
    .await
}

#[tokio::test]
async fn detached_worktree_without_landing_stays_refused() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    git(&fixture.checkout, &["checkout", "--detach", "HEAD"])?;
    assert_mismatch(
        &fixture,
        json!({"worktree_id": fixture.id}),
        "worktree_branch_mismatch",
    )
    .await
}

fn commit_new_work(fixture: &Fixture) -> Result<()> {
    std::fs::write(
        fixture.checkout.join("tracked.txt"),
        "local fixture change\n",
    )?;
    git(&fixture.checkout, &["add", "tracked.txt"])?;
    git(
        &fixture.checkout,
        &["commit", "-m", "unmerged fixture work"],
    )?;
    Ok(())
}

#[tokio::test]
async fn detached_head_not_ancestor_of_landing_stays_refused() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    git(&fixture.checkout, &["checkout", "--detach", "HEAD"])?;
    commit_new_work(&fixture)?;
    let head = git(&fixture.checkout, &["rev-parse", "HEAD"])?;
    assert_mismatch(
        &fixture,
        json!({"worktree_id": fixture.id, "merged_into": "main"}),
        "worktree_branch_mismatch",
    )
    .await?;
    assert_eq!(git(&fixture.checkout, &["rev-parse", "HEAD"])?, head);
    Ok(())
}

#[tokio::test]
async fn unmerged_detached_head_without_recorded_source_branch_stays_refused() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    git(&fixture.checkout, &["checkout", "--detach", "HEAD"])?;
    commit_new_work(&fixture)?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET branch_name=NULL WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    assert_mismatch(
        &fixture,
        json!({"worktree_id": fixture.id, "merged_into": "main"}),
        "merged_into_requires_source_branch",
    )
    .await
}

#[tokio::test]
async fn another_request_answers_while_large_tree_removal_is_pending() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let large = fixture.checkout.join("large-fixture");
    tokio::task::spawn_blocking(move || -> Result<()> {
        std::fs::create_dir(&large)?;
        for i in 0..6_000 {
            std::fs::write(large.join(format!("entry-{i:05}")), "fixture\n")?;
        }
        Ok(())
    })
    .await??;
    let args = json!({"worktree_id": fixture.id, "force": true});
    let removal = fixture.mcp_delete(&args);
    tokio::pin!(removal);
    let seen = tokio::select! {
        _ = &mut removal => false,
        seen = tokio::time::timeout(Duration::from_secs(10), async {
            let mut poll = tokio::time::interval(Duration::from_millis(1));
            loop {
                poll.tick().await;
                if fixture.row_status().await? == Some("deleting".into()) {
                    return Ok::<_, anyhow::Error>(fixture.checkout.exists());
                }
            }
        }) => seen??,
    };
    assert!(
        seen,
        "large local removal must be observable while its tree still exists"
    );
    let probe_args = json!({"worktree_id": Uuid::new_v4()});
    let probe = tokio::select! {
        _ = &mut removal => None,
        result = tokio::time::timeout(Duration::from_secs(5), fixture.mcp_delete(&probe_args)) => result.ok(),
    };
    assert!(
        probe.is_some(),
        "another ordinary checkout request answers during removal"
    );
    assert_eq!(probe.expect("probe answer")["already_deleted"], true);
    let result = removal.await;
    assert!(
        result["event"]["event_type"] == "worktree_deleted",
        "expected worktree_deleted: event_present={} event_type_present={} \
         already_deleted={:?} success={:?} remote_machine_present={} \
         domain_error={:?} error_class={:?} error_kind={} git_deleted={:?} checkout_exists={}",
        result.get("event").is_some(),
        result["event"].get("event_type").is_some(),
        result["already_deleted"].as_bool(),
        result["success"].as_bool(),
        result.get("machine_id").is_some(),
        result["isError"].as_bool(),
        gobby_core::domain_error::DomainErrorClass::ALL
            .iter()
            .map(|class| class.as_str())
            .find(|class| result["structuredContent"]["class"].as_str() == Some(*class)),
        match (result["error_code"].as_str(), result["error"].as_str()) {
            (Some("cargo_target_cleanup_failed"), Some(error)) if error.starts_with(
                "Git worktree files were deleted, but Cargo target cleanup failed: agent_build.build_root is invalid:"
            ) => "cargo_target_build_root_failed",
            (Some("worktree_removal_incomplete"), Some("Git worktree removal failed")) =>
                "git_worktree_remove_failed",
            (Some("worktree_removal_incomplete"), Some("Git branch deletion failed")) =>
                "git_branch_delete_failed",
            (
                Some("worktree_removal_incomplete"),
                Some("Checkout removal could not be finalized because its reservation changed"),
            ) => "reservation_changed",
            (
                Some(code @ ("cargo_target_cleanup_failed" | "checkout_path_invalid"
                | "worktree_branch_mismatch" | "worktree_generated_cleanup_failed"
                | "worktree_in_use" | "worktree_removal_in_progress" | "worktree_removal_incomplete"
                | "worktree_removal_lock_failed" | "worktree_removal_unverified"
                | "worktree_status_unavailable")), _,
            ) => code,
            (Some(_), _) => "other_code",
            (None, Some(_)) => "uncoded_error",
            (None, None) => "none",
        },
        result["git_deleted"].as_bool(),
        fixture.checkout.exists(),
    );
    fixture.assert_deleted().await
}

async fn add_recovery_row(fixture: &Fixture) -> Result<(Uuid, PathBuf)> {
    let id = Uuid::new_v4();
    let path = fixture
        .checkout
        .parent()
        .context("checkout parent")?
        .join("recovery-landed");
    let path_text = path.to_str().context("second checkout path")?;
    git(
        &fixture.source,
        &["worktree", "add", "-b", "recovery-landed", path_text],
    )?;
    let connection = fixture.pool.get().await?;
    // Python's recovery scans newest rows first. The original row is attempted first.
    connection
        .execute(
            "UPDATE worktrees SET status='deleting' WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    connection.execute("INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path, status, created_at) VALUES ($1,$2,$3,'recovery-landed',$4,'deleting',now()-interval '1 hour')", &[&id, &fixture.project, &fixture.machine, &path_text]).await?;
    drop(connection);
    #[cfg(unix)]
    {
        save_recovery_receipt(fixture, fixture.id, &fixture.checkout).await?;
        save_recovery_receipt(fixture, id, &path).await?;
    }
    Ok((id, path))
}

#[cfg(unix)]
async fn save_recovery_receipt(fixture: &Fixture, id: Uuid, path: &Path) -> Result<()> {
    use gobby_core::checkout_admission::{
        Kind as CheckoutKind,
        removal::{Receipt, ReceiptIntent, Reservation, Witness},
    };

    let row = fixture.pool.get().await?.query_one(
        "SELECT xmin::text, branch_name, base_branch FROM worktrees WHERE id=$1 AND status='deleting'",
        &[&id],
    ).await?;
    let kind = CheckoutKind::Worktree;
    let witness = Witness::observe(kind, path, &fixture.source, row.get(1), row.get(2))?;
    let receipt = Receipt {
        reservation: Reservation {
            machine: fixture.machine,
            project: fixture.project,
            row: id,
            version: row.get(0),
            kind,
            path: path.to_owned(),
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
    Ok(receipt.save(fixture.context.home())?)
}

async fn other_worktree_status(fixture: &Fixture, id: Uuid) -> Result<Option<String>> {
    Ok(fixture
        .pool
        .get()
        .await?
        .query_opt("SELECT status FROM worktrees WHERE id=$1", &[&id])
        .await?
        .map(|row| row.get(0)))
}

#[tokio::test]
async fn recovery_refuses_unmerged_branch_and_finishes_later_landed_row() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    commit_new_work(&fixture)?;
    let head = git(&fixture.checkout, &["rev-parse", "HEAD"])?;
    let (landed_id, landed_path) = add_recovery_row(&fixture).await?;
    let report = gobby_agents::recovery::recover_deleting(&fixture.context).await;
    assert_eq!(
        report.attempted, 2,
        "recovery must attempt both rows even when the first is unmerged"
    );
    assert_eq!(report.refused, 1);
    assert_eq!(report.completed, 1);
    assert_eq!(report.failed, 0);
    assert_eq!(fixture.row_status().await?, Some("deleting".into()));
    assert!(fixture.checkout.exists());
    assert_eq!(git(&fixture.checkout, &["rev-parse", "HEAD"])?, head);
    assert!(
        git(
            &fixture.source,
            &["branch", "--list", fixture.kind.branch()]
        )?
        .contains(fixture.kind.branch())
    );
    assert_eq!(other_worktree_status(&fixture, landed_id).await?, None);
    assert!(!landed_path.exists());
    assert_eq!(
        git(&fixture.source, &["branch", "--list", "recovery-landed"])?,
        ""
    );
    Ok(())
}

#[derive(Default)]
struct RecoveryEffects {
    removals: std::sync::Mutex<Vec<LocalWorkspaceRemove>>,
    started: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl MachineEffects for RecoveryEffects {
    fn workspace_merge(
        &self,
        _machine: Uuid,
        _request: WorkspaceMerge,
    ) -> gobby_core::route_family::BoxFut<'_, Result<MergeOutcome, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }
    fn workspace_remove(
        &self,
        _machine: Uuid,
        _request: WorkspaceRemove,
    ) -> gobby_core::route_family::BoxFut<'_, Result<RemoveOutcome, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }
    fn checkout_status(
        &self,
        _machine: Uuid,
        _request: CheckoutStatusRequest,
    ) -> gobby_core::route_family::BoxFut<'_, Result<CheckoutStatus, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }
    fn checkout_read(
        &self,
        _machine: Uuid,
        _request: CheckoutRead,
    ) -> gobby_core::route_family::BoxFut<'_, Result<CheckoutReadReply, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }
    fn local_workspace_remove(
        &self,
        request: LocalWorkspaceRemove,
    ) -> gobby_core::route_family::BoxFut<'_, LocalRemoveOutcome> {
        Box::pin(async move {
            if request.surface == gobby_agents::effects::LocalRemovalSurface::Mcp {
                self.removals
                    .lock()
                    .expect("recorded removals")
                    .push(request);
                self.started.notify_one();
                self.resume.notified().await;
                return LocalRemoveOutcome::Removed;
            }
            let mut calls = self.removals.lock().expect("recovery fixture effects");
            calls.push(request);
            if calls.len() == 1 {
                LocalRemoveOutcome::Incomplete {
                    error: "fixture interrupted removal".into(),
                    error_code: "fixture_interrupted".into(),
                    git_deleted: false,
                }
            } else {
                LocalRemoveOutcome::Removed
            }
        })
    }
}

#[tokio::test]
async fn recovery_keeps_failed_row_and_attempts_the_next_row() -> Result<()> {
    let effects = Arc::new(RecoveryEffects::default());
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    let (landed_id, landed_path) = add_recovery_row(&fixture).await?;
    let report = gobby_agents::recovery::recover_deleting(&fixture.context).await;
    assert_eq!(
        report.attempted, 2,
        "recovery continues after an incomplete removal"
    );
    assert_eq!(report.failed, 1);
    assert_eq!(report.completed, 1);
    assert_eq!(report.refused, 0);
    assert_eq!(fixture.row_status().await?, Some("deleting".into()));
    assert_eq!(other_worktree_status(&fixture, landed_id).await?, None);
    let calls = effects.removals.lock().expect("recovery fixture effects");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].path, fixture.checkout);
    assert_eq!(calls[1].path, landed_path);
    for request in calls.iter() {
        assert_eq!(
            request.surface,
            gobby_agents::effects::LocalRemovalSurface::Recovery
        );
        assert!(!request.force);
        assert!(!request.force_delete_branch);
    }
    Ok(())
}

#[tokio::test]
async fn generated_cleanup_removes_only_checkout_entries() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let generated = fixture.checkout.join(".codex").join("fixture");
    std::fs::create_dir_all(generated.parent().context("generated parent")?)?;
    std::fs::write(&generated, "generated fixture\n")?;
    let retained = fixture.source.join("retained-fixture.txt");
    std::fs::write(&retained, "retain this file\n")?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET status='deleting' WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    #[cfg(unix)]
    save_recovery_receipt(&fixture, fixture.id, &fixture.checkout).await?;
    let report = gobby_agents::recovery::recover_deleting(&fixture.context).await;
    assert_eq!(report.completed, 1);
    fixture.assert_deleted().await?;

    assert_eq!(std::fs::read_to_string(retained)?, "retain this file\n");
    Ok(())
}

#[tokio::test]
async fn recovery_is_scheduled_after_readiness_returns() -> Result<()> {
    let effects = Arc::new(RecoveryEffects::default());
    let fixture = {
        let effects: Arc<dyn MachineEffects> = effects.clone();
        tokio::task::spawn_blocking(move || Fixture::prepare(Kind::Worktree, Some(effects)))
            .await??
    };
    add_recovery_row(&fixture).await?;
    tokio::time::timeout(
        Duration::from_secs(1),
        <CheckoutsFamily as RouteFamily<()>>::start(&fixture.family, &fixture.context),
    )
    .await?
    .map_err(|error| anyhow::anyhow!("checkout family start: {error:?}"))?;
    assert!(
        effects.removals.lock().expect("recovery calls").is_empty(),
        "startup returns before recovery attempts a removal"
    );
    let recovery = tokio::time::timeout(Duration::from_secs(10), async {
        let mut poll = tokio::time::interval(Duration::from_millis(25));
        loop {
            poll.tick().await;
            if effects.removals.lock().expect("recovery calls").len() == 2 {
                break;
            }
        }
    })
    .await;
    assert!(
        recovery.is_ok(),
        "the delayed startup recovery must attempt both rows"
    );

    Ok(())
}

async fn deleting_version(fixture: &Fixture) -> Result<Option<String>> {
    Ok(fixture
        .pool
        .get()
        .await?
        .query_opt(
            "SELECT xmin::text FROM worktrees WHERE id=$1 AND status='deleting'",
            &[&fixture.id],
        )
        .await?
        .map(|row| row.get(0)))
}

async fn wait_for_older_removal(fixture: &Fixture, older: Uuid) -> Result<()> {
    // The older row is last in the sweep. Its disappearance proves recovery ran.
    tokio::time::timeout(Duration::from_secs(15), async {
        while other_worktree_status(fixture, older).await?.is_some() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("startup recovery did not finish the older deletion")?
}

#[tokio::test]
async fn startup_recovery_skips_a_replaced_deletion() -> Result<()> {
    let effects = RemoteEffects::new(RemoveOutcome::Removed, false);
    let fixture = {
        let effects: Arc<dyn MachineEffects> = effects.clone();
        tokio::task::spawn_blocking(move || Fixture::prepare(Kind::Worktree, Some(effects)))
            .await??
    };
    let (older, older_path) = add_recovery_row(&fixture).await?;
    let captured = deleting_version(&fixture).await?.context("captured row")?;
    <CheckoutsFamily as RouteFamily<()>>::start(&fixture.family, &fixture.context)
        .await
        .map_err(|error| anyhow::anyhow!("checkout family start: {error:?}"))?;
    // Same identity and status, new reservation. Only xmin distinguishes them.
    let replacement: String = fixture
        .pool
        .get()
        .await?
        .query_one(
            "UPDATE worktrees SET updated_at=now() WHERE id=$1 RETURNING xmin::text",
            &[&fixture.id],
        )
        .await?
        .get(0);
    assert_ne!(replacement, captured);
    wait_for_older_removal(&fixture, older).await?;
    assert_eq!(deleting_version(&fixture).await?, Some(replacement));
    assert!(fixture.checkout.exists());
    let calls = effects.local_calls.lock().expect("recorded removals");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, older_path);
    assert_eq!(
        calls[0].surface,
        gobby_agents::effects::LocalRemovalSurface::Recovery
    );
    Ok(())
}

#[tokio::test]
async fn startup_recovery_leaves_a_live_deletion_alone() -> Result<()> {
    let effects = Arc::new(RecoveryEffects::default());
    let fixture = {
        let effects: Arc<dyn MachineEffects> = effects.clone();
        tokio::task::spawn_blocking(move || Fixture::prepare(Kind::Worktree, Some(effects)))
            .await??
    };
    let (older, older_path) = add_recovery_row(&fixture).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET status='active' WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    <CheckoutsFamily as RouteFamily<()>>::start(&fixture.family, &fixture.context)
        .await
        .map_err(|error| anyhow::anyhow!("checkout family start: {error:?}"))?;

    let arguments = json!({"worktree_id": fixture.id, "force": true});
    let removal = fixture.mcp_delete(&arguments);
    tokio::pin!(removal);
    tokio::select! {
        started = tokio::time::timeout(Duration::from_secs(10), effects.started.notified()) =>
            started.context("live deletion did not reach the paused effect")?,
        _ = &mut removal => anyhow::bail!("live deletion finished before its effect paused"),
    }
    let original = deleting_version(&fixture)
        .await?
        .context("live deletion must reserve its row")?;
    assert_eq!(
        other_worktree_status(&fixture, older).await?.as_deref(),
        Some("deleting")
    );
    wait_for_older_removal(&fixture, older).await?;
    let retained = deleting_version(&fixture).await?;
    let source = fixture.source.clone();
    let checkout = fixture.checkout.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        git(
            &source,
            &[
                "worktree",
                "remove",
                "--force",
                checkout.to_str().context("checkout")?,
            ],
        )?;
        git(&source, &["branch", "-D", Kind::Worktree.branch()])?;
        Ok(())
    })
    .await??;
    effects.resume.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(10), removal).await?;
    assert_eq!(
        result["event"]["event_type"],
        "worktree_deleted",
        "live deletion failed with code {:?}",
        result["error_code"].as_str()
    );
    assert_eq!(retained.as_deref(), Some(original.as_str()));
    fixture.assert_deleted().await?;
    let calls = effects.removals.lock().expect("recorded removals");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].path, fixture.checkout);
    assert_eq!(
        calls[0].surface,
        gobby_agents::effects::LocalRemovalSurface::Mcp
    );
    assert_eq!(calls[1].path, older_path);
    assert_eq!(
        calls[1].surface,
        gobby_agents::effects::LocalRemovalSurface::Recovery
    );
    Ok(())
}

#[tokio::test]
async fn checkout_start_warns_when_snapshot_read_fails() -> Result<()> {
    use tracing::instrument::WithSubscriber;

    let database = crate::fixture_database::empty_database().context("isolated empty test hub")?;
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("machine_id"), Uuid::new_v4().to_string())?;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-ag4-recovery-warning".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let worktrees: Option<String> = pool
        .get()
        .await?
        .query_one("SELECT to_regclass('worktrees')::text", &[])
        .await?
        .get(0);
    assert_eq!(worktrees, None);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home: home.path().to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    });
    let file = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_target(false)
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(file.reopen()?))
        .finish();
    let family = CheckoutsFamily::new();
    <CheckoutsFamily as RouteFamily<()>>::start(&family, &context)
        .with_subscriber(subscriber)
        .await
        .map_err(|error| anyhow::anyhow!("checkout start: {error:?}"))?;
    let log = std::fs::read_to_string(file.path())?;
    let warnings: Vec<_> = log
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("Checkout startup recovery"))
        .collect();
    assert_eq!(
        warnings,
        ["WARN Checkout startup recovery could not read pending deletions"]
    );
    Ok(())
}

#[tokio::test]
async fn startup_recovery_runs_its_snapshot_under_the_first_managed_lease() -> Result<()> {
    use gobby_core::{
        bootstrap::RouteBackend,
        family::{
            LeaseState,
            lifecycle::{ActivationEntry, StopMode, activate_families},
        },
    };

    static FAMILY: CheckoutsFamily = CheckoutsFamily::new();
    let (lease, receiver) = tokio::sync::watch::channel(LeaseState::Standby);
    let effects = RemoteEffects::new(RemoveOutcome::Removed, false);
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(Arc::clone(&effects) as Arc<dyn MachineEffects>);
    let context = FamilyContext::new(ContextParts {
        publisher: fixture.context.publisher(),
        backend: None,
        lease: Some(receiver),
        budget: None,
        serve_pool: Some(Arc::clone(&fixture.pool)),
        config,
        home: fixture.context.home().to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let (older, older_path) = add_recovery_row(&fixture).await?;
    fixture.pool.revoke_fence();
    <CheckoutsFamily as RouteFamily<()>>::start(&FAMILY, &context)
        .await
        .map_err(|error| anyhow::anyhow!("managed checkout start: {error:?}"))?;
    let replacement: String = fixture
        .pool
        .get()
        .await?
        .query_one(
            "UPDATE worktrees SET updated_at=now() WHERE id=$1 RETURNING xmin::text",
            &[&fixture.id],
        )
        .await?
        .get(0);
    bind_recovery_epoch(&fixture, 1).await?;
    lease.send_replace(LeaseState::Active);
    activate_families::<()>(
        &[ActivationEntry {
            family: &FAMILY,
            backend: RouteBackend::Native,
        }],
        &context,
        Duration::from_secs(5),
    )
    .await
    .map_err(|error| anyhow::anyhow!("managed checkout activation: {error:?}"))?;
    wait_for_older_removal(&fixture, older).await?;
    <CheckoutsFamily as RouteFamily<()>>::deactivate(&FAMILY, StopMode::Stop)
        .await
        .map_err(|error| anyhow::anyhow!("managed checkout deactivation: {error:?}"))?;
    assert_eq!(deleting_version(&fixture).await?, Some(replacement));
    let calls = effects.local_calls.lock().expect("recorded removals");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, older_path);
    Ok(())
}

#[tokio::test]
async fn recovery_refuses_revoked_authority_before_removal() -> Result<()> {
    let effects = RemoteEffects::new(RemoveOutcome::Removed, false);
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    let (older, _) = add_recovery_row(&fixture).await?;
    let original = deleting_version(&fixture).await?.context("original row")?;
    fixture.pool.revoke_fence();
    let report = gobby_agents::recovery::recover_deleting(&fixture.context).await;
    assert_eq!(report.completed, 0);
    assert!(report.failed > 0);
    assert_eq!(deleting_version(&fixture).await?, Some(original));
    assert_eq!(
        other_worktree_status(&fixture, older).await?.as_deref(),
        Some("deleting")
    );
    assert!(
        effects
            .local_calls
            .lock()
            .expect("recorded removals")
            .is_empty()
    );
    Ok(())
}

async fn paused_recovery_fixture() -> Result<(Fixture, Arc<RemoteEffects>)> {
    let effects = RemoteEffects::new(RemoveOutcome::Removed, true);
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET status='deleting' WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    Ok((fixture, effects))
}

async fn bind_recovery_epoch(fixture: &Fixture, epoch: i64) -> Result<()> {
    use gobby_core::write_fence::WriteFence;
    const TOKEN: &str = "recoveryfixture1";
    fixture
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, $2, 'fixture-signing-placeholder')
         ON CONFLICT (deployment_token) DO UPDATE SET fencing_epoch=EXCLUDED.fencing_epoch",
            &[&TOKEN, &epoch],
        )
        .await?;
    fixture.pool.rebind_fence(WriteFence::new(TOKEN, epoch));
    Ok(())
}

#[tokio::test]
async fn startup_recovery_keeps_the_captured_epoch() -> Result<()> {
    let effects = RemoteEffects::new(RemoveOutcome::Removed, false);
    let fixture = {
        let effects: Arc<dyn MachineEffects> = effects.clone();
        tokio::task::spawn_blocking(move || Fixture::prepare(Kind::Worktree, Some(effects)))
            .await??
    };
    add_recovery_row(&fixture).await?;
    bind_recovery_epoch(&fixture, 1).await?;
    let original = deleting_version(&fixture).await?.context("captured row")?;
    let authority = fixture.pool.capture_fence();
    authority
        .clone()
        .scope(<CheckoutsFamily as RouteFamily<()>>::start(
            &fixture.family,
            &fixture.context,
        ))
        .await
        .map_err(|error| anyhow::anyhow!("checkout family start: {error:?}"))?;
    bind_recovery_epoch(&fixture, 2).await?;
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut poll = tokio::time::interval(Duration::from_millis(25));
        while !authority.refused()
            && effects
                .local_calls
                .lock()
                .expect("recorded removals")
                .is_empty()
        {
            poll.tick().await;
        }
    })
    .await
    .context("startup recovery did not attempt its captured work")?;
    assert!(authority.refused(), "recovery used the replacement epoch");
    assert_eq!(deleting_version(&fixture).await?, Some(original));
    assert!(
        effects
            .local_calls
            .lock()
            .expect("recorded removals")
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn recovery_preserves_replacement_during_removal() -> Result<()> {
    let report = check_recovery_settlement(false).await?;
    assert_eq!(report.failed, 1);
    Ok(())
}

#[tokio::test]
async fn recovery_refuses_rebound_authority_at_settlement() -> Result<()> {
    let report = check_recovery_settlement(true).await?;
    assert_eq!(report.failed, 1);
    Ok(())
}

async fn check_recovery_settlement(rebind: bool) -> Result<gobby_agents::recovery::RecoveryReport> {
    let (fixture, effects) = paused_recovery_fixture().await?;
    bind_recovery_epoch(&fixture, 1).await?;
    let recovery = gobby_agents::recovery::recover_deleting(&fixture.context);
    tokio::pin!(recovery);
    tokio::select! {
        started = tokio::time::timeout(Duration::from_secs(10), effects.started.notified()) =>
            started.context("recovery did not reach the paused effect")?,
        _ = &mut recovery => anyhow::bail!("recovery ended before the effect paused"),
    }
    let reserved = deleting_version(&fixture).await?.context("reserved row")?;
    let expected = if rebind {
        bind_recovery_epoch(&fixture, 2).await?;
        reserved
    } else {
        let replacement: String = fixture
            .pool
            .get()
            .await?
            .query_one(
                "UPDATE worktrees SET updated_at=now() WHERE id=$1 RETURNING xmin::text",
                &[&fixture.id],
            )
            .await?
            .get(0);
        assert_ne!(replacement, reserved);
        replacement
    };
    effects.resume.notify_one();
    let report = tokio::time::timeout(Duration::from_secs(5), recovery).await?;
    assert_eq!(report.completed, 0);
    assert_eq!(deleting_version(&fixture).await?, Some(expected));
    let connection = fixture.pool.get().await?;
    let refs = connection
        .query_one(
            "SELECT a.worktree_id, s.workspace_path, s.workspace_generation FROM task_artifacts a
         CROSS JOIN sessions s WHERE a.task_id=$1 AND s.id=$2",
            &[&fixture.task, &fixture.session],
        )
        .await?;
    assert_eq!(refs.get::<_, Uuid>(0), fixture.id);
    assert_eq!(
        refs.get::<_, String>(1),
        fixture.checkout.to_str().context("checkout")?
    );
    assert_eq!(refs.get::<_, i32>(2), 0);
    Ok(report)
}

#[cfg(unix)]
#[tokio::test]
async fn recovery_rechecks_reservation_under_host_lock() -> Result<()> {
    let outcome = check_host_lock(false).await?;
    assert!(matches!(outcome, LocalRemoveOutcome::Refused { .. }));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn recovery_refuses_stale_authority_under_host_lock() -> Result<()> {
    let outcome = check_host_lock(true).await?;
    assert!(matches!(outcome, LocalRemoveOutcome::Refused { .. }));
    Ok(())
}

#[cfg(unix)]
async fn check_host_lock(rebind: bool) -> Result<LocalRemoveOutcome> {
    use gobby_daemon::{agent_effects::AgentEffects, nodes::agents::removal_lock::RemovalLock};

    let (fixture, effects) = paused_recovery_fixture().await?;
    bind_recovery_epoch(&fixture, 1).await?;
    let recovery = gobby_agents::recovery::recover_deleting(&fixture.context);
    tokio::pin!(recovery);
    tokio::select! {
        started = tokio::time::timeout(Duration::from_secs(10), effects.started.notified()) =>
            started.context("recovery did not reach the paused effect")?,
        _ = &mut recovery => anyhow::bail!("recovery ended before the effect paused"),
    }
    // Replay the exact reserved request through the real host, with a writer
    // replacing the reservation before the host can lock the database row.
    let request = effects.local_calls.lock().expect("recorded removals")[0].clone();
    let host = AgentEffects::new(
        fixture.context.home().to_owned(),
        None,
        fixture.pool.clone(),
    );
    let mut competing = request.clone();
    competing.surface = gobby_agents::effects::LocalRemovalSurface::Mcp;
    // The competing live request has no checkout admission.
    competing.admission = None;
    let mut writer = fixture.pool.get().await?;
    let tx = writer.transaction().await?;
    let expected: String = if rebind {
        let version = tx
            .query_one(
                "SELECT xmin::text FROM worktrees WHERE id=$1 FOR UPDATE",
                &[&fixture.id],
            )
            .await?
            .get(0);
        tx.execute(
            "UPDATE deployment_runtime SET fencing_epoch=2 WHERE fencing_epoch=1",
            &[],
        )
        .await?;
        version
    } else {
        tx.query_one(
            "UPDATE worktrees SET updated_at=now() WHERE id=$1 RETURNING xmin::text",
            &[&fixture.id],
        )
        .await?
        .get(0)
    };
    let removal = host.local_workspace_remove(request);
    tokio::pin!(removal);
    tokio::select! {
        _ = &mut removal => anyhow::bail!("host finished while the row was still locked"),
        // The host takes the removal lock before it waits for the row. Probing that lock here could
        // take it from the host, which then refuses at once.
        waiting = tokio::time::timeout(Duration::from_secs(5), async {
            while !tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE datname = current_database()
                       AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .await?
                .get::<_, bool>(0)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
                // One transaction otherwise keeps its first pg_stat_activity snapshot.
                tx.query_one("SELECT pg_stat_clear_snapshot()", &[]).await?;
            }
            Ok::<_, anyhow::Error>(())
        }) => waiting.context("host did not wait for the locked row")??,
    }
    let duplicate = tokio::time::timeout(
        Duration::from_secs(5),
        host.local_workspace_remove(competing),
    )
    .await?;
    assert!(
        matches!(duplicate, LocalRemoveOutcome::Refused { error_code: Some(code), .. }
        if code == "worktree_removal_in_progress")
    );
    tx.commit().await?;
    let outcome = tokio::time::timeout(Duration::from_secs(5), removal).await?;
    assert!(fixture.checkout.exists());
    assert_eq!(deleting_version(&fixture).await?, Some(expected));
    assert!(RemovalLock::acquire(&fixture.checkout)?.is_some());
    Ok(outcome)
}

#[tokio::test]
async fn standalone_remote_checkout_refuses_unreachable_owner() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let remote = Uuid::new_v4();
    let recorded = materialize_remote(
        &remote_case("delete-node-worktree-removed-deletes-the-row"),
        &fixture,
        remote,
    )?;
    fixture
        .relocate_to_remote(remote, &recorded["expect"]["frames"][0]["payload"])
        .await?;
    let reply = fixture.mcp_delete(&recorded["input"]["args"]).await;
    // Python hub/machine_routing.py:54 and hub/remote_workspaces.py:266-267.
    assert_eq!(
        reply,
        json!({"success":false,"error":"Target has no live channel","error_code":"node_offline","stage":"none"})
    );
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert!(fixture.checkout.exists());
    Ok(())
}

// Python storage/worktrees.py:226-255 resolves unique prefixes and refuses ambiguous/absent ones.
#[tokio::test]
async fn worktree_unique_prefix_deletes_registered_checkout() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let reference = fixture.id.to_string();
    let reply = fixture
        .mcp_delete(&json!({"worktree_id": &reference[..8]}))
        .await;
    assert_eq!(reply["event"]["event_type"], "worktree_deleted");
    fixture.assert_deleted().await
}

#[tokio::test]
async fn worktree_ambiguous_prefix_refuses_with_recorded_text() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let reference = fixture.id.to_string();
    let prefix = &reference[..8];
    let other = Uuid::parse_str(&format!("{prefix}{}", &Uuid::new_v4().to_string()[8..]))?;
    let path = fixture.checkout.with_file_name("other-prefix-fixture");
    fixture.pool.get().await?.execute("INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path) VALUES ($1,$2,$3,'other-prefix-fixture',$4)", &[&other,&fixture.project,&fixture.machine,&path.to_str().context("fixture path")?]).await?;
    let mut ids = [fixture.id, other];
    ids.sort();
    let reply = fixture.mcp_delete(&json!({"worktree_id": prefix})).await;
    assert_eq!(
        reply,
        json!({"success": false, "error": format!("Ambiguous worktree reference '{prefix}' matches: {}, {}. Pass the full worktree UUID to disambiguate.", ids[0], ids[1])})
    );
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert!(fixture.checkout.exists());
    Ok(())
}

#[tokio::test]
async fn worktree_missing_prefix_refuses_with_python_text() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let reference = Uuid::new_v4().to_string();
    let prefix = &reference[..30];
    let reply = fixture.mcp_delete(&json!({"worktree_id": prefix})).await;
    assert_eq!(
        reply,
        json!({"success": false, "error": format!("Worktree '{prefix}' not found")})
    );
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    Ok(())
}

#[tokio::test]
async fn deletion_requires_exactly_one_selector() -> Result<()> {
    // Python _lifecycle.py:162-166 and _clones_operations.py:213-214.
    for kind in [Kind::Worktree, Kind::Clone] {
        let fixture = Fixture::open(kind).await?;
        let (id, path) = match kind {
            Kind::Worktree => ("worktree_id", "worktree_path"),
            Kind::Clone => ("clone_id", "clone_path"),
        };
        let expected =
            json!({"success":false,"error":format!("Provide exactly one of {id} or {path}")});
        assert_eq!(fixture.mcp_delete(&json!({})).await, expected);
        let arguments = json!({(id):fixture.id,(path):fixture.checkout});
        assert_eq!(fixture.mcp_delete(&arguments).await, expected);
        assert_eq!(fixture.row_status().await?, Some("active".into()));
    }
    Ok(())
}

#[tokio::test]
async fn registered_checkout_path_deletes_row_and_tree() -> Result<()> {
    // Python _lifecycle.py:185-205 and _clones_operations.py:152-206 adopt or reuse by path.
    for kind in [Kind::Worktree, Kind::Clone] {
        let fixture = Fixture::open(kind).await?;
        let path = match kind {
            Kind::Worktree => "worktree_path",
            Kind::Clone => "clone_path",
        };
        let reply = fixture.mcp_delete(&json!({(path):fixture.checkout})).await;
        match kind {
            Kind::Worktree => assert_eq!(reply["event"]["event_type"], "worktree_deleted"),
            Kind::Clone => assert_eq!(reply["message"], format!("Deleted clone {}", fixture.id)),
        }
        fixture.assert_deleted().await?;
    }
    Ok(())
}

async fn generated_project_json_recovery(
    fixture: &Fixture,
    source_id: Option<&str>,
    generated_id: &str,
) -> Result<()> {
    // Python's porcelain reader must see the metadata file itself, not the
    // collapsed untracked .gobby/ directory entry.
    git(
        &fixture.source,
        &["config", "status.showUntrackedFiles", "all"],
    )?;
    if let Some(source_id) = source_id {
        let source_metadata = fixture.source.join(".gobby/project.json");
        std::fs::create_dir_all(source_metadata.parent().context("source metadata parent")?)?;
        std::fs::write(
            &source_metadata,
            serde_json::to_vec(&json!({"id": source_id}))?,
        )?;
    }
    let worktree_metadata = fixture.checkout.join(".gobby/project.json");
    std::fs::create_dir_all(
        worktree_metadata
            .parent()
            .context("worktree metadata parent")?,
    )?;
    std::fs::write(
        &worktree_metadata,
        serde_json::to_vec(&json!({
            "id": generated_id,
            "parent_project_id": generated_id,
            "parent_project_path": fixture.source,
        }))?,
    )?;
    anyhow::ensure!(
        git(&fixture.checkout, &["status", "--porcelain"])?
            .lines()
            .any(|line| line == "?? .gobby/project.json"),
        "metadata file must be visible to the Python status reader"
    );
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET status='deleting' WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    #[cfg(unix)]
    save_recovery_receipt(fixture, fixture.id, &fixture.checkout).await?;
    Ok(())
}

#[tokio::test]
async fn generated_project_json_matching_source_id_is_clean() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let source_id = Uuid::new_v4().to_string();
    generated_project_json_recovery(&fixture, Some(&source_id), &source_id).await?;
    let report = gobby_agents::recovery::recover_deleting(&fixture.context).await;
    assert_eq!(
        report.completed, 1,
        "generated metadata uses main's id, not the checkout row's project id"
    );
    fixture.assert_deleted().await?;
    assert!(fixture.source.join(".gobby/project.json").is_file());
    Ok(())
}

#[tokio::test]
async fn generated_project_json_matching_parent_id_without_source_metadata_is_clean() -> Result<()>
{
    let fixture = Fixture::open(Kind::Worktree).await?;
    let generated_id = Uuid::new_v4().to_string();
    anyhow::ensure!(!fixture.source.join(".gobby/project.json").exists());
    generated_project_json_recovery(&fixture, None, &generated_id).await?;
    let report = gobby_agents::recovery::recover_deleting(&fixture.context).await;
    assert_eq!(
        report.completed, 1,
        "without main's metadata, matching nonempty ids are generated"
    );
    fixture.assert_deleted().await
}

#[tokio::test]
async fn generated_project_json_matching_row_id_but_not_source_is_dirty() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let source_id = Uuid::new_v4().to_string();
    let row_id = fixture.project.to_string();
    generated_project_json_recovery(&fixture, Some(&source_id), &row_id).await?;
    let report = gobby_agents::recovery::recover_deleting(&fixture.context).await;
    assert_eq!(
        report.completed, 0,
        "metadata inconsistent with main is dirty"
    );
    assert_eq!(report.refused, 1);
    assert_eq!(fixture.row_status().await?, Some("deleting".into()));
    assert!(fixture.checkout.join(".gobby/project.json").is_file());
    assert!(fixture.source.join(".gobby/project.json").is_file());
    Ok(())
}
