use super::*;
use gobby_agents::effects::{InspectedCheckout, LocalCheckoutInspection};
use gobby_core::route_family::BoxFut;
use std::sync::Mutex;

impl Fixture {
    async fn unregister(&self) -> Result<()> {
        let conn = self.pool.get().await?;
        match self.kind {
            Kind::Worktree => {
                conn.execute("DELETE FROM task_artifacts WHERE task_id=$1", &[&self.task])
                    .await?;
                conn.execute("DELETE FROM worktrees WHERE id=$1", &[&self.id])
                    .await?;
            }
            Kind::Clone => {
                conn.execute("DELETE FROM clones WHERE id=$1", &[&self.id])
                    .await?;
            }
        }
        Ok(())
    }

    async fn records(&self) -> Result<Vec<Uuid>> {
        let conn = self.pool.get().await?;
        let query = match self.kind {
            Kind::Worktree => "SELECT id FROM worktrees WHERE machine_id=$1 AND worktree_path=$2",
            Kind::Clone => "SELECT id FROM clones WHERE machine_id=$1 AND clone_path=$2",
        };
        Ok(conn
            .query(
                query,
                &[
                    &self.machine,
                    &self.checkout.to_str().context("checkout path")?,
                ],
            )
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect())
    }

    async fn delete_path(&self) -> Value {
        let arguments = match self.kind {
            Kind::Worktree => json!({"worktree_path": self.checkout}),
            Kind::Clone => json!({"clone_path": self.checkout}),
        };
        self.mcp_delete(&arguments).await
    }

    fn assert_path_reply(&self, reply: &Value, id: Uuid) {
        let expected = match self.kind {
            Kind::Worktree => {
                json!({"artifact_refs_cleared":0,"event":{"event_type":"worktree_deleted","worktree_id":id,"project_id":self.project,"branch_name":self.kind.branch(),"worktree_path":self.checkout,"artifact_refs_cleared":0}})
            }
            Kind::Clone => json!({"message":format!("Deleted clone {id}")}),
        };
        assert_eq!(*reply, expected);
    }

    fn adopted_id(&self, reply: &Value) -> Result<Uuid> {
        let id = match self.kind {
            Kind::Worktree => reply["event"]["worktree_id"].as_str(),
            Kind::Clone => reply["message"]
                .as_str()
                .and_then(|s| s.strip_prefix("Deleted clone ")),
        };
        assert!(id.is_some(), "adopted ID in success reply: {reply}");
        Ok(Uuid::parse_str(id.context("adopted ID in success reply")?)?)
    }
}

struct InspectionEffects {
    inspected: Mutex<Vec<LocalCheckoutInspection>>,
    removed: Mutex<Vec<LocalWorkspaceRemove>>,
    refusal: Option<&'static str>,
    keep_row: bool,
}

impl InspectionEffects {
    fn new(refusal: Option<&'static str>, keep_row: bool) -> Self {
        Self {
            inspected: Mutex::new(Vec::new()),
            removed: Mutex::new(Vec::new()),
            refusal,
            keep_row,
        }
    }
}

impl MachineEffects for InspectionEffects {
    fn workspace_merge(
        &self,
        _: Uuid,
        _: WorkspaceMerge,
    ) -> BoxFut<'_, Result<MergeOutcome, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }
    fn workspace_remove(
        &self,
        _: Uuid,
        _: WorkspaceRemove,
    ) -> BoxFut<'_, Result<RemoveOutcome, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }
    fn checkout_status(
        &self,
        _: Uuid,
        _: CheckoutStatusRequest,
    ) -> BoxFut<'_, Result<CheckoutStatus, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }
    fn checkout_read(
        &self,
        _: Uuid,
        _: CheckoutRead,
    ) -> BoxFut<'_, Result<CheckoutReadReply, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }
    fn local_checkout_inspect(
        &self,
        request: LocalCheckoutInspection,
    ) -> BoxFut<'_, Result<InspectedCheckout, String>> {
        Box::pin(async move {
            self.inspected.lock().unwrap().push(request.clone());
            if let Some(error) = self.refusal {
                return Err(error.into());
            }
            let branch = match request.mode {
                WorkspaceMode::Worktree => Kind::Worktree.branch(),
                WorkspaceMode::Clone => Kind::Clone.branch(),
            };
            Ok(InspectedCheckout {
                path: request.path,
                branch_name: Some(branch.into()),
                base_branch: "main".into(),
                remote_url: (request.mode == WorkspaceMode::Clone)
                    .then(|| request.source_root.to_str().unwrap().into()),
            })
        })
    }
    fn local_workspace_remove(
        &self,
        request: LocalWorkspaceRemove,
    ) -> BoxFut<'_, LocalRemoveOutcome> {
        Box::pin(async move {
            assert!(self.refusal.is_none(), "refused inspection must not remove");
            self.removed.lock().unwrap().push(request);
            if self.keep_row {
                LocalRemoveOutcome::Refused {
                    error: "fixture removal refusal".into(),
                    error_code: None,
                    uncommitted_changes: false,
                }
            } else {
                LocalRemoveOutcome::Removed
            }
        })
    }
}

async fn assert_unregistered_adoption(kind: Kind) -> Result<()> {
    let fixture = Fixture::open(kind).await?;
    fixture.unregister().await?;
    assert!(fixture.records().await?.is_empty());
    let reply = fixture.delete_path().await;
    let id = fixture
        .adopted_id(&reply)
        .with_context(|| format!("adoption reply: {reply}"))?;
    fixture.assert_path_reply(&reply, id);
    assert!(fixture.records().await?.is_empty());
    fixture.assert_deleted().await?;
    Ok(())
}

#[tokio::test]
async fn unregistered_worktree_adoption_deletes_checkout() -> Result<()> {
    assert_unregistered_adoption(Kind::Worktree).await
}

#[tokio::test]
async fn unregistered_clone_adoption_deletes_checkout() -> Result<()> {
    assert_unregistered_adoption(Kind::Clone).await
}

async fn assert_inspection_routing(kind: Kind) -> Result<()> {
    let effects = Arc::new(InspectionEffects::new(None, false));
    let fixture = Fixture::open_with_effects(kind, Some(effects.clone())).await?;
    fixture.unregister().await?;
    let reply = fixture.delete_path().await;
    let id = fixture
        .adopted_id(&reply)
        .with_context(|| format!("adoption reply: {reply}"))?;
    fixture.assert_path_reply(&reply, id);
    assert!(fixture.records().await?.is_empty());
    let mode = match kind {
        Kind::Worktree => WorkspaceMode::Worktree,
        Kind::Clone => WorkspaceMode::Clone,
    };
    assert_eq!(
        *effects.inspected.lock().unwrap(),
        vec![LocalCheckoutInspection {
            project_id: fixture.project,
            project_name: "synthetic-launch-project".into(),
            mode,
            path: fixture.checkout.clone(),
            source_root: fixture.source.clone(),
        }]
    );
    let removed = effects.removed.lock().unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].project_id, fixture.project);
    assert_eq!(removed[0].mode, mode);
    assert_eq!(removed[0].path, fixture.checkout);
    assert_eq!(removed[0].source_root, fixture.source);
    assert_eq!(removed[0].branch_name.as_deref(), Some(kind.branch()));
    assert_eq!(removed[0].base_branch.as_deref(), Some("main"));
    Ok(())
}

#[tokio::test]
async fn worktree_adoption_inspects_and_removes_once() -> Result<()> {
    assert_inspection_routing(Kind::Worktree).await
}

#[tokio::test]
async fn clone_adoption_inspects_and_removes_once() -> Result<()> {
    assert_inspection_routing(Kind::Clone).await
}

async fn assert_synthetic_refusal(kind: Kind) -> Result<()> {
    let error = "fixture inspection refusal";
    let effects = Arc::new(InspectionEffects::new(Some(error), false));
    let fixture = Fixture::open_with_effects(kind, Some(effects.clone())).await?;
    fixture.unregister().await?;
    assert_eq!(
        fixture.delete_path().await,
        json!({"success":false,"error":error})
    );
    assert!(fixture.records().await?.is_empty());
    assert_eq!(effects.inspected.lock().unwrap().len(), 1);
    assert!(effects.removed.lock().unwrap().is_empty());
    assert!(fixture.checkout.exists());
    Ok(())
}

#[tokio::test]
async fn worktree_inspection_refusal_does_not_register_or_remove() -> Result<()> {
    assert_synthetic_refusal(Kind::Worktree).await
}

#[tokio::test]
async fn clone_inspection_refusal_does_not_register_or_remove() -> Result<()> {
    assert_synthetic_refusal(Kind::Clone).await
}

#[tokio::test]
async fn clone_adoption_persists_inspected_metadata_on_removal_refusal() -> Result<()> {
    let effects = Arc::new(InspectionEffects::new(None, true));
    let fixture = Fixture::open_with_effects(Kind::Clone, Some(effects.clone())).await?;
    fixture.unregister().await?;
    let reply = fixture.delete_path().await;
    assert_eq!(reply["error"], "fixture removal refusal");
    let ids = fixture.records().await?;
    assert_eq!(ids.len(), 1);
    let conn = fixture.pool.get().await?;
    let row = conn.query_one("SELECT project_id,machine_id,branch_name,base_branch,remote_url,status FROM clones WHERE id=$1", &[&ids[0]]).await?;
    assert_eq!(row.get::<_, Uuid>(0), fixture.project);
    assert_eq!(row.get::<_, Uuid>(1), fixture.machine);
    assert_eq!(
        row.get::<_, Option<String>>(2).as_deref(),
        Some(Kind::Clone.branch())
    );
    assert_eq!(row.get::<_, Option<String>>(3).as_deref(), Some("main"));
    assert_eq!(
        row.get::<_, Option<String>>(4).as_deref(),
        fixture.source.to_str()
    );
    assert_eq!(row.get::<_, String>(5), "active");
    assert_eq!(effects.removed.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn worktree_adoption_persists_inspected_metadata_on_removal_refusal() -> Result<()> {
    let effects = Arc::new(InspectionEffects::new(None, true));
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    fixture.unregister().await?;
    let reply = fixture.delete_path().await;
    assert_eq!(reply["error"], "fixture removal refusal");
    let ids = fixture.records().await?;
    assert_eq!(ids.len(), 1);
    let conn = fixture.pool.get().await?;
    let row = conn.query_one("SELECT project_id,machine_id,branch_name,base_branch,status FROM worktrees WHERE id=$1", &[&ids[0]]).await?;
    assert_eq!(row.get::<_, Uuid>(0), fixture.project);
    assert_eq!(row.get::<_, Uuid>(1), fixture.machine);
    assert_eq!(
        row.get::<_, Option<String>>(2).as_deref(),
        Some(Kind::Worktree.branch())
    );
    assert_eq!(row.get::<_, Option<String>>(3).as_deref(), Some("main"));
    assert_eq!(row.get::<_, String>(4), "active");
    assert_eq!(effects.removed.lock().unwrap().len(), 1);
    Ok(())
}

async fn assert_existing_row_reuse(kind: Kind) -> Result<()> {
    let fixture = Fixture::open(kind).await?;
    let reply = fixture.delete_path().await;
    let expected_artifacts = if matches!(kind, Kind::Worktree) { 1 } else { 0 };
    let expected = match kind {
        Kind::Worktree => {
            json!({"artifact_refs_cleared":expected_artifacts,"event":{"event_type":"worktree_deleted","worktree_id":fixture.id,"project_id":fixture.project,"branch_name":kind.branch(),"worktree_path":fixture.checkout,"artifact_refs_cleared":expected_artifacts}})
        }
        Kind::Clone => json!({"message":format!("Deleted clone {}", fixture.id)}),
    };
    assert_eq!(reply, expected);
    assert!(fixture.records().await?.is_empty());
    fixture.assert_deleted().await?;
    Ok(())
}

#[tokio::test]
async fn worktree_path_reuses_registered_row() -> Result<()> {
    assert_existing_row_reuse(Kind::Worktree).await
}

#[tokio::test]
async fn clone_path_reuses_registered_row() -> Result<()> {
    assert_existing_row_reuse(Kind::Clone).await
}

#[tokio::test]
async fn worktree_delete_requires_exactly_one_reference() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let expected =
        json!({"success":false,"error":"Provide exactly one of worktree_id or worktree_path"});
    assert_eq!(fixture.mcp_delete(&json!({})).await, expected);
    assert_eq!(
        fixture
            .mcp_delete(&json!({"worktree_id":fixture.id,"worktree_path":fixture.checkout}))
            .await,
        expected
    );
    assert_eq!(fixture.records().await?, vec![fixture.id]);
    Ok(())
}

#[tokio::test]
async fn clone_path_owned_by_another_project_refuses_before_effects() -> Result<()> {
    let effects = Arc::new(InspectionEffects::new(Some("unexpected inspection"), false));
    let fixture = Fixture::open_with_effects(Kind::Clone, Some(effects.clone())).await?;
    let foreign = Uuid::new_v4();
    let conn = fixture.pool.get().await?;
    conn.execute(
        "INSERT INTO projects(id,name) VALUES ($1,'other-fixture-project')",
        &[&foreign],
    )
    .await?;
    conn.execute(
        "UPDATE clones SET project_id=$1 WHERE id=$2",
        &[&foreign, &fixture.id],
    )
    .await?;
    drop(conn);
    assert_eq!(
        fixture.delete_path().await,
        json!({"success":false,"error":format!("Clone path belongs to another project: {}", fixture.checkout.display())})
    );
    assert!(effects.inspected.lock().unwrap().is_empty());
    assert!(effects.removed.lock().unwrap().is_empty());
    assert_eq!(fixture.records().await?, vec![fixture.id]);
    assert!(fixture.checkout.exists());
    Ok(())
}
