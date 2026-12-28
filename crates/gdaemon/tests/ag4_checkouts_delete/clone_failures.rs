use super::*;
use gobby_agents::effects::LocalRemovalSurface;
use gobby_core::route_family::BoxFut;
use gobby_daemon::agent_effects::AgentEffects;

#[derive(Default)]
struct FailingCloneEffects(std::sync::OnceLock<AgentEffects>);

impl MachineEffects for FailingCloneEffects {
    fn workspace_merge(
        &self,
        _machine_id: Uuid,
        _request: WorkspaceMerge,
    ) -> BoxFut<'_, Result<MergeOutcome, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }

    fn workspace_remove(
        &self,
        _machine_id: Uuid,
        _request: WorkspaceRemove,
    ) -> BoxFut<'_, Result<RemoveOutcome, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }

    fn checkout_status(
        &self,
        _machine_id: Uuid,
        _request: CheckoutStatusRequest,
    ) -> BoxFut<'_, Result<CheckoutStatus, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }

    fn checkout_read(
        &self,
        _machine_id: Uuid,
        _request: CheckoutRead,
    ) -> BoxFut<'_, Result<CheckoutReadReply, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }

    fn local_workspace_remove(
        &self,
        request: LocalWorkspaceRemove,
    ) -> BoxFut<'_, LocalRemoveOutcome> {
        Box::pin(async move {
            assert_eq!(request.mode, WorkspaceMode::Clone);
            if request.surface == LocalRemovalSurface::Recovery {
                return self
                    .0
                    .get()
                    .expect("recovery effects")
                    .local_workspace_remove(request)
                    .await;
            }
            std::fs::remove_file(request.path.join("already-removed"))
                .expect("partial clone removal");
            LocalRemoveOutcome::Incomplete {
                error: "fixture removal error".into(),
                error_code: "clone_removal_incomplete".into(),
                git_deleted: false,
            }
        })
    }
}

#[tokio::test]
async fn clone_file_removal_failure_retains_reservation_and_python_body() -> Result<()> {
    let effects = Arc::new(FailingCloneEffects::default());
    let fixture = Fixture::open_with_effects(Kind::Clone, Some(effects.clone())).await?;
    assert!(
        effects
            .0
            .set(AgentEffects::new(
                fixture.context.home().into(),
                None,
                fixture.pool.clone(),
            ))
            .is_ok()
    );
    let partially_removed = fixture.checkout.join("already-removed");
    std::fs::write(&partially_removed, "fixture")?;
    let reply = fixture.mcp_delete(&json!({"clone_id": fixture.id})).await;
    assert_eq!(
        reply,
        json!({"success":false,"error":"Failed to delete clone files: fixture removal error"})
    );
    assert_eq!(fixture.row_status().await?.as_deref(), Some("deleting"));
    let receipt = fixture
        .context
        .home()
        .join("state/checkout-removal")
        .join(format!("{}.json", fixture.id));
    assert!(receipt.is_file());
    assert!(!partially_removed.exists());
    assert!(fixture.checkout.join("tracked.txt").is_file());
    let recovery = gobby_agents::recovery::recover_deleting(&fixture.context).await;
    assert_eq!(recovery.completed, 1);
    fixture.assert_deleted().await?;
    assert!(!receipt.exists());
    Ok(())
}
