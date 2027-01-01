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

    pub(super) async fn records(&self) -> Result<Vec<Uuid>> {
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
    rotate_at_removal: Mutex<Option<tokio_postgres::Client>>,
    inspected: Mutex<Vec<LocalCheckoutInspection>>,
    removed: Mutex<Vec<LocalWorkspaceRemove>>,
    refusal: Option<&'static str>,
    keep_row: bool,
}

impl InspectionEffects {
    fn new(refusal: Option<&'static str>, keep_row: bool) -> Self {
        Self {
            rotate_at_removal: Mutex::new(None),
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
            let owner = self.rotate_at_removal.lock().unwrap().take();
            if let Some(owner) = owner {
                crate::ag4_checkouts_fence::rotate(&owner)
                    .await
                    .expect("rotate after reservation");
            }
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

#[tokio::test]
async fn stale_lease_refuses_path_adoption() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rotate};
    let effects = Arc::new(InspectionEffects::new(None, true));
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    fixture.unregister().await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    rotate(&owner).await?;
    let reply = fixture.delete_path().await;
    assert_eq!(effects.inspected.lock().unwrap().len(), 1);
    assert!(fixture.records().await?.is_empty(), "{reply}");
    assert!(effects.removed.lock().unwrap().is_empty());
    assert_eq!(reply["isError"], true, "{reply}");
    Ok(())
}

async fn rotate_during_removal(refuse: bool) -> Result<(u16, Value)> {
    let effects = Arc::new(InspectionEffects::new(None, refuse));
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    let owner = crate::ag4_checkouts_fence::arm(&fixture._database, &fixture.pool).await?;
    *effects.rotate_at_removal.lock().unwrap() = Some(owner);
    let (status, reply) = fixture.http_delete().await?;
    assert_eq!(effects.removed.lock().unwrap().len(), 1);
    assert_eq!(
        fixture.row_status().await?.as_deref(),
        Some("deleting"),
        "{reply}"
    );
    let path = fixture.checkout.to_str().context("checkout path")?;
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT a.worktree_id, a.worktree_path, s.workspace_path FROM task_artifacts a
         CROSS JOIN sessions s WHERE a.task_id=$1 AND s.id=$2",
            &[&fixture.task, &fixture.session],
        )
        .await?;
    assert_eq!(row.get::<_, Option<Uuid>>(0), Some(fixture.id));
    assert_eq!(row.get::<_, Option<&str>>(1), Some(path));
    assert_eq!(row.get::<_, Option<&str>>(2), Some(path));
    Ok((status, reply))
}

#[tokio::test]
async fn stale_lease_refuses_delete_restore() -> Result<()> {
    let (status, reply) = rotate_during_removal(true).await?;
    assert!(status >= 400, "{reply}");
    Ok(())
}

#[tokio::test]
async fn stale_lease_refuses_final_delete() -> Result<()> {
    let (status, reply) = rotate_during_removal(false).await?;
    assert!(status >= 400, "{reply}");
    Ok(())
}

async fn unregistered_adoption(kind: Kind) -> Result<Vec<Uuid>> {
    let fixture = Fixture::open(kind).await?;
    fixture.unregister().await?;
    assert!(fixture.records().await?.is_empty());
    let reply = fixture.delete_path().await;
    let id = fixture
        .adopted_id(&reply)
        .with_context(|| format!("adoption reply: {reply}"))?;
    fixture.assert_path_reply(&reply, id);
    fixture.assert_deleted().await?;
    fixture.records().await
}

#[tokio::test]
async fn unregistered_worktree_adoption_deletes_checkout() -> Result<()> {
    assert!(unregistered_adoption(Kind::Worktree).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn unregistered_clone_adoption_deletes_checkout() -> Result<()> {
    assert!(unregistered_adoption(Kind::Clone).await?.is_empty());
    Ok(())
}

async fn inspect_and_remove(kind: Kind) -> Result<Vec<Uuid>> {
    let effects = Arc::new(InspectionEffects::new(None, false));
    let fixture = Fixture::open_with_effects(kind, Some(effects.clone())).await?;
    fixture.unregister().await?;
    let reply = fixture.delete_path().await;
    let id = fixture
        .adopted_id(&reply)
        .with_context(|| format!("adoption reply: {reply}"))?;
    fixture.assert_path_reply(&reply, id);
    let records = fixture.records().await?;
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
    Ok(records)
}

#[tokio::test]
async fn worktree_adoption_inspects_and_removes_once() -> Result<()> {
    assert!(inspect_and_remove(Kind::Worktree).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn clone_adoption_inspects_and_removes_once() -> Result<()> {
    assert!(inspect_and_remove(Kind::Clone).await?.is_empty());
    Ok(())
}

async fn checkout_survives_inspection_refusal(kind: Kind) -> Result<bool> {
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
    Ok(fixture.checkout.exists())
}

#[tokio::test]
async fn worktree_inspection_refusal_does_not_register_or_remove() -> Result<()> {
    assert!(checkout_survives_inspection_refusal(Kind::Worktree).await?);
    Ok(())
}

#[tokio::test]
async fn clone_inspection_refusal_does_not_register_or_remove() -> Result<()> {
    assert!(checkout_survives_inspection_refusal(Kind::Clone).await?);
    Ok(())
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
    let row = conn
        .query_one(
            "SELECT project_id, machine_id, branch_name, base_branch, status,
                    to_jsonb(w)->>'base_commit_sha' FROM worktrees w WHERE id=$1",
            &[&ids[0]],
        )
        .await?;
    assert_eq!(row.get::<_, Uuid>(0), fixture.project);
    assert_eq!(row.get::<_, Uuid>(1), fixture.machine);
    assert_eq!(
        row.get::<_, Option<String>>(2).as_deref(),
        Some(Kind::Worktree.branch())
    );
    assert_eq!(row.get::<_, Option<String>>(3).as_deref(), Some("main"));
    assert_eq!(row.get::<_, String>(4), "active");
    assert_eq!(row.get::<_, Option<String>>(5), None);
    assert_eq!(effects.removed.lock().unwrap().len(), 1);
    Ok(())
}

async fn delete_existing_row(kind: Kind) -> Result<Vec<Uuid>> {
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
    fixture.assert_deleted().await?;
    fixture.records().await
}

#[tokio::test]
async fn worktree_path_reuses_registered_row() -> Result<()> {
    assert!(delete_existing_row(Kind::Worktree).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn worktree_removal_clears_each_matching_artifact_pair_once() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let other_worktree = Uuid::new_v4();
    let integration_only = Uuid::new_v4();
    let primary_only = Uuid::new_v4();
    let other_path = fixture.source.join("other-worktree");
    let other_path = other_path.to_str().context("fixture path must be UTF-8")?;
    let checkout_path = fixture
        .checkout
        .to_str()
        .context("fixture path must be UTF-8")?;
    let base = "0123456789012345678901234567890123456789";
    let conn = fixture.pool.get().await?;
    conn.execute(
        "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path)
         VALUES ($1, $2, $3, 'other-worktree', $4)",
        &[
            &other_worktree,
            &fixture.project,
            &fixture.machine,
            &other_path,
        ],
    )
    .await?;
    conn.execute(
        "UPDATE task_artifacts SET base_commit_sha=$2, integration_branch='deleting-branch',
            integration_workspace_id=$3 WHERE task_id=$1",
        &[&fixture.task, &base, &fixture.id],
    )
    .await?;
    for (task, primary, path, integration, branch) in [
        (
            integration_only,
            other_worktree,
            other_path,
            fixture.id,
            "deleting-branch",
        ),
        (
            primary_only,
            fixture.id,
            checkout_path,
            other_worktree,
            "other-worktree",
        ),
    ] {
        conn.execute(
            "INSERT INTO tasks(id, project_id, title, validation_criteria)
             VALUES ($1, $2, 'artifact fixture', 'clear only matching pairs')",
            &[&task, &fixture.project],
        )
        .await?;
        conn.execute(
            "INSERT INTO task_artifacts(task_id, worktree_id, worktree_path, base_commit_sha,
                integration_workspace_id, integration_branch) VALUES ($1, $2, $3, $4, $5, $6)",
            &[&task, &primary, &path, &base, &integration, &branch],
        )
        .await?;
    }
    drop(conn);

    let reply = fixture.delete_path().await;
    let conn = fixture.pool.get().await?;
    for (task, expected) in [
        (fixture.task, json!([null, null, null, null, null])),
        (
            integration_only,
            json!([other_worktree, other_path, base, null, null]),
        ),
        (
            primary_only,
            json!([null, null, null, other_worktree, "other-worktree"]),
        ),
    ] {
        let row = conn
            .query_one(
                "SELECT jsonb_build_array(worktree_id, worktree_path, base_commit_sha,
                    integration_workspace_id, integration_branch) FROM task_artifacts WHERE task_id=$1",
                &[&task],
            )
            .await?;
        assert_eq!(row.get::<_, Value>(0), expected, "artifact row for {task}");
    }
    drop(conn);
    assert_eq!(reply["artifact_refs_cleared"], 3, "{reply}");
    fixture.assert_deleted().await
}

#[tokio::test]
async fn clone_path_reuses_registered_row() -> Result<()> {
    assert!(delete_existing_row(Kind::Clone).await?.is_empty());
    Ok(())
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

async fn delete_path_as(fixture: &Fixture, user: Uuid) -> Value {
    let (server, tool, arguments) = match fixture.kind {
        Kind::Worktree => (
            "gobby-worktrees",
            "delete_worktree",
            json!({"worktree_path":fixture.checkout}),
        ),
        Kind::Clone => (
            "gobby-clones",
            "delete_clone",
            json!({"clone_path":fixture.checkout}),
        ),
    };
    let caller = Caller::ApiKey {
        user_id: user.to_string(),
        machine_id: fixture.machine.to_string(),
        key_id: Uuid::nil().to_string(),
    };
    gobby_agents::mcp::call(
        &fixture.context,
        fixture.project,
        &caller,
        server,
        tool,
        &arguments,
    )
    .await
    .unwrap_or_else(|error| gobby_core::domain_error::mcp::error_result(&error))
}

// Native caller admission is required before adoption, which Python enters at
// worktrees/_lifecycle.py:185-205 and _clones_operations.py:152-206.
async fn unauthorized_adoption_reply(kind: Kind, checkout_context: bool) -> Result<Value> {
    let effects = Arc::new(InspectionEffects::new(Some("unexpected inspection"), true));
    let fixture = Fixture::open_with_effects(kind, Some(effects.clone())).await?;
    fixture.unregister().await?;
    if !checkout_context {
        let conn = fixture.pool.get().await?;
        conn.execute(
            "DELETE FROM project_checkouts WHERE project_id=$1 AND machine_id=$2",
            &[&fixture.project, &fixture.machine],
        )
        .await?;
    }
    let reply = delete_path_as(&fixture, Uuid::new_v4()).await;
    assert!(effects.inspected.lock().unwrap().is_empty());
    assert!(effects.removed.lock().unwrap().is_empty());
    assert!(fixture.records().await?.is_empty());
    assert!(fixture.checkout.exists());
    Ok(reply)
}

#[tokio::test]
async fn unauthorized_worktree_path_refuses_before_effects() -> Result<()> {
    let reply = unauthorized_adoption_reply(Kind::Worktree, true).await?;
    assert_eq!(reply["structuredContent"]["class"], "forbidden");
    Ok(())
}

#[tokio::test]
async fn unauthorized_clone_path_refuses_before_effects() -> Result<()> {
    let reply = unauthorized_adoption_reply(Kind::Clone, true).await?;
    assert_eq!(reply["structuredContent"]["class"], "forbidden");
    Ok(())
}

#[tokio::test]
async fn unauthorized_path_without_checkout_context_is_forbidden() -> Result<()> {
    let reply = unauthorized_adoption_reply(Kind::Worktree, false).await?;
    assert_eq!(reply["structuredContent"]["class"], "forbidden");
    Ok(())
}

// storage/worktrees.py:310-345 refuses a path belonging to another project.
#[tokio::test]
async fn worktree_path_owned_by_another_project_refuses_before_effects() -> Result<()> {
    let effects = Arc::new(InspectionEffects::new(None, true));
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    let foreign = Uuid::new_v4();
    let conn = fixture.pool.get().await?;
    conn.execute(
        "INSERT INTO projects(id,name) VALUES ($1,'other-fixture-project')",
        &[&foreign],
    )
    .await?;
    conn.execute(
        "UPDATE worktrees SET project_id=$1 WHERE id=$2",
        &[&foreign, &fixture.id],
    )
    .await?;
    drop(conn);
    assert_eq!(
        fixture.delete_path().await,
        json!({"success":false,"error":format!("Worktree path belongs to another project: {}", fixture.checkout.display())})
    );
    assert!(effects.inspected.lock().unwrap().is_empty());
    assert!(effects.removed.lock().unwrap().is_empty());
    assert_eq!(fixture.records().await?, vec![fixture.id]);
    let conn = fixture.pool.get().await?;
    let row = conn
        .query_one(
            "SELECT project_id,status FROM worktrees WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    assert_eq!(row.get::<_, Uuid>(0), foreign);
    assert_eq!(row.get::<_, String>(1), "active");
    assert!(fixture.checkout.exists());
    Ok(())
}

// worktrees/_lifecycle.py:185-205 inspects before register_adopted; git/_lifecycle.py:29-32
// keeps the raw path in the missing-path refusal.
#[tokio::test]
async fn registered_missing_worktree_path_is_not_reused() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    git(
        &fixture.source,
        &[
            "worktree",
            "remove",
            fixture.checkout.to_str().context("checkout path")?,
        ],
    )?;
    assert!(!fixture.checkout.exists());
    assert_eq!(
        fixture.delete_path().await,
        json!({"success":false,"error":format!("Worktree path does not exist: {}", fixture.checkout.display())})
    );
    assert_eq!(fixture.records().await?, vec![fixture.id]);
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    Ok(())
}

// _clones_operations.py:166-190 resolves the path and looks up its row before is_dir.
#[tokio::test]
async fn clone_path_spelling_reuses_existing_missing_row() -> Result<()> {
    let fixture = Fixture::open(Kind::Clone).await?;
    std::fs::rename(
        &fixture.checkout,
        fixture.checkout.with_file_name("moved-clone"),
    )?;
    assert!(!fixture.checkout.exists());
    let alias = format!("{}/.", fixture.checkout.display());
    let reply = fixture.mcp_delete(&json!({"clone_path":alias})).await;
    assert_eq!(
        reply,
        json!({"message":format!("Deleted clone {}",fixture.id)})
    );
    assert!(fixture.records().await?.is_empty());
    Ok(())
}

// storage/clones.py:346-373 refreshes the inspected metadata and revives a cleanup
// tombstone before it enters deletion. The synthetic removal refusal keeps the row.
#[tokio::test]
async fn clone_cleanup_tombstone_revives_before_removal() -> Result<()> {
    let effects = Arc::new(InspectionEffects::new(None, true));
    let fixture = Fixture::open_with_effects(Kind::Clone, Some(effects.clone())).await?;
    let conn = fixture.pool.get().await?;
    conn.execute("INSERT INTO tasks(id,project_id,title,validation_criteria) VALUES($1,$2,'fixture','fixture')", &[&fixture.task,&fixture.project]).await?;
    conn.execute("INSERT INTO sessions(id,external_id,machine_id,source,project_id,status) VALUES($1,'cleanup-fixture',$2,'test',$3,'expired')", &[&fixture.session,&fixture.machine,&fixture.project]).await?;
    conn.execute("UPDATE clones SET status='cleanup',branch_name='old-branch',base_branch='old-base',remote_url='old-origin',task_id=$2,agent_session_id=$3,cleanup_after=now(),last_sync_at=now() WHERE id=$1", &[&fixture.id,&fixture.task,&fixture.session]).await?;
    drop(conn);
    assert_eq!(
        fixture.delete_path().await["error"],
        "fixture removal refusal"
    );
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert_eq!(fixture.records().await?, vec![fixture.id]);
    let conn = fixture.pool.get().await?;
    let row = conn.query_one("SELECT branch_name,base_branch,remote_url,task_id,agent_session_id,cleanup_after IS NULL,last_sync_at IS NULL FROM clones WHERE id=$1", &[&fixture.id]).await?;
    assert_eq!(
        row.get::<_, Option<String>>(0).as_deref(),
        Some(Kind::Clone.branch())
    );
    assert_eq!(row.get::<_, Option<String>>(1).as_deref(), Some("main"));
    assert_eq!(
        row.get::<_, Option<String>>(2).as_deref(),
        fixture.source.to_str()
    );
    assert_eq!(row.get::<_, Option<Uuid>>(3), None);
    assert_eq!(row.get::<_, Option<Uuid>>(4), None);
    assert!(row.get::<_, bool>(5));
    assert!(row.get::<_, bool>(6));
    assert_eq!(effects.inspected.lock().unwrap().len(), 1);
    assert_eq!(effects.removed.lock().unwrap().len(), 1);
    assert!(fixture.checkout.exists());
    Ok(())
}

// storage/worktrees.py:310-345 inspects first, then refuses a row on another
// machine. Only the local fixture's read-only inspection effect is simulated.
#[tokio::test]
async fn worktree_path_registered_on_another_machine_refuses() -> Result<()> {
    let effects = Arc::new(InspectionEffects::new(None, true));
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    let other = Uuid::new_v4();
    let conn = fixture.pool.get().await?;
    conn.execute(
        "INSERT INTO machines(id,hostname,owner_user_id) VALUES($1,'other-fixture-machine',$2)",
        &[&other, &fixture.owner],
    )
    .await?;
    conn.execute(
        "UPDATE worktrees SET machine_id=$1 WHERE id=$2",
        &[&other, &fixture.id],
    )
    .await?;
    drop(conn);
    assert_eq!(
        fixture.delete_path().await,
        json!({"success":false,"error":format!("Worktree path is registered on another machine: {}", fixture.checkout.display())})
    );
    assert_eq!(effects.inspected.lock().unwrap().len(), 1);
    assert!(effects.removed.lock().unwrap().is_empty());
    assert!(fixture.records().await?.is_empty());
    let conn = fixture.pool.get().await?;
    let row = conn
        .query_one(
            "SELECT machine_id,project_id,status FROM worktrees WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    assert_eq!(row.get::<_, Uuid>(0), other);
    assert_eq!(row.get::<_, Uuid>(1), fixture.project);
    assert_eq!(row.get::<_, String>(2), "active");
    assert!(fixture.checkout.exists());
    Ok(())
}

// worktrees/_lifecycle.py and _clones_operations.py delete by id without comparing the row's
// project with the caller's. The owner of the row's machine decides.
async fn delete_by_id_from_another_project(kind: Kind) -> Result<()> {
    let fixture = Fixture::open(kind).await?;
    let (elsewhere, stranger, foreign_machine) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let conn = fixture.pool.get().await?;
    conn.execute(
        "INSERT INTO projects(id,name) VALUES ($1,'other-fixture-project')",
        &[&elsewhere],
    )
    .await?;
    conn.execute(
        "INSERT INTO users(id,email,name,password_hash) VALUES ($1,'stranger@example.invalid','Stranger','fixture')",
        &[&stranger],
    )
    .await?;
    conn.execute(
        "INSERT INTO machines(id,hostname,owner_user_id) VALUES ($1,'foreign-fixture-machine',$2)",
        &[&foreign_machine, &stranger],
    )
    .await?;
    drop(conn);
    let (server, tool, arguments, table) = match kind {
        Kind::Worktree => (
            "gobby-worktrees",
            "delete_worktree",
            json!({"worktree_id":fixture.id}),
            "worktrees",
        ),
        Kind::Clone => (
            "gobby-clones",
            "delete_clone",
            json!({"clone_id":fixture.id}),
            "clones",
        ),
    };
    let delete = async |user: Uuid| {
        let caller = Caller::ApiKey {
            user_id: user.to_string(),
            machine_id: fixture.machine.to_string(),
            key_id: Uuid::nil().to_string(),
        };
        gobby_agents::mcp::call(
            &fixture.context,
            elsewhere,
            &caller,
            server,
            tool,
            &arguments,
        )
        .await
        .unwrap_or_else(|error| gobby_core::domain_error::mcp::error_result(&error))
    };
    let move_to = async |machine: Uuid| -> Result<()> {
        let conn = fixture.pool.get().await?;
        conn.execute(
            &format!("UPDATE {table} SET machine_id=$1 WHERE id=$2"),
            &[&machine, &fixture.id],
        )
        .await?;
        Ok(())
    };

    let reply = delete(stranger).await;
    assert_eq!(reply["structuredContent"]["class"], "forbidden", "{reply}");
    move_to(foreign_machine).await?;
    let reply = delete(fixture.owner).await;
    assert_eq!(reply["structuredContent"]["class"], "forbidden", "{reply}");
    move_to(fixture.machine).await?;
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert!(fixture.checkout.exists());

    let reply = delete(fixture.owner).await;
    match kind {
        Kind::Worktree => {
            assert_eq!(reply["event"]["worktree_id"], json!(fixture.id), "{reply}");
            assert_eq!(reply["event"]["project_id"], json!(fixture.project));
        }
        Kind::Clone => assert_eq!(
            reply,
            json!({"message":format!("Deleted clone {}", fixture.id)})
        ),
    }
    fixture.assert_deleted().await
}

#[tokio::test]
async fn a_worktree_is_deleted_by_id_from_another_project() -> Result<()> {
    delete_by_id_from_another_project(Kind::Worktree).await
}

#[tokio::test]
async fn a_clone_is_deleted_by_id_from_another_project() -> Result<()> {
    delete_by_id_from_another_project(Kind::Clone).await
}

// worktrees/_helpers.py:63-89 resolves explicit project_path; native additionally
// refuses mismatched project identity rather than switching the validated context.
async fn checkout_survives_project_path_refusal(
    marker: Option<Uuid>,
    missing: bool,
) -> Result<bool> {
    let effects = Arc::new(InspectionEffects::new(Some("unexpected inspection"), true));
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    fixture.unregister().await?;
    let path = if missing {
        fixture.source.join("missing")
    } else {
        fixture.source.clone()
    };
    if let Some(id) = marker {
        std::fs::create_dir_all(path.join(".gobby"))?;
        std::fs::write(
            path.join(".gobby/project.json"),
            json!({"id":id}).to_string(),
        )?;
    }
    let reply = fixture
        .mcp_delete(&json!({"worktree_path":fixture.checkout,"project_path":path}))
        .await;
    if marker.is_some() {
        assert_eq!(reply["structuredContent"]["class"], "forbidden");
    } else {
        let error = if missing {
            format!("Project path does not exist: {}", path.display())
        } else {
            format!("No .gobby/project.json found in {}", path.display())
        };
        assert_eq!(reply, json!({"success":false,"error":error}));
    }
    assert!(effects.inspected.lock().unwrap().is_empty());
    assert!(effects.removed.lock().unwrap().is_empty());
    assert!(fixture.records().await?.is_empty());
    Ok(fixture.checkout.exists())
}

#[tokio::test]
async fn explicit_project_path_missing_refuses() -> Result<()> {
    assert!(checkout_survives_project_path_refusal(None, true).await?);
    Ok(())
}

#[tokio::test]
async fn explicit_project_path_without_marker_refuses() -> Result<()> {
    assert!(checkout_survives_project_path_refusal(None, false).await?);
    Ok(())
}

#[tokio::test]
async fn explicit_project_path_other_project_is_forbidden() -> Result<()> {
    assert!(checkout_survives_project_path_refusal(Some(Uuid::new_v4()), false).await?);
    Ok(())
}
