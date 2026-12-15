use super::*;
use gobby_core::route_family::BoxFut;

struct FailingCloneEffects;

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
            LocalRemoveOutcome::Incomplete {
                error: "fixture removal error".into(),
                error_code: "clone_removal_incomplete".into(),
                git_deleted: false,
            }
        })
    }
}

#[tokio::test]
async fn clone_file_removal_failure_restores_status_and_python_body() -> Result<()> {
    let fixture =
        Fixture::open_with_effects(Kind::Clone, Some(Arc::new(FailingCloneEffects))).await?;
    let prior = fixture.row_status().await?;
    assert!(prior.is_some());
    let reply = fixture.mcp_delete(&json!({"clone_id": fixture.id})).await;
    assert_eq!(
        reply,
        json!({"success":false,"error":"Failed to delete clone files: fixture removal error"})
    );
    assert_eq!(fixture.row_status().await?, prior);
    assert!(fixture.checkout.join("tracked.txt").is_file());
    Ok(())
}
