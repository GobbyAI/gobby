use super::*;

const PROJECT: &str = "d4000000-0000-4000-8000-000000000001";

fn request() -> WorkspaceMerge {
    WorkspaceMerge {
        project_id: PROJECT.to_owned(),
        mode: WorkspaceMode::Worktree,
        path: "/node/worktrees/project/topic".into(),
        branch_name: "topic".into(),
        target_branch: "main".into(),
        source_root: "/node/project".into(),
    }
}

#[tokio::test]
async fn workspace_merge_round_trips_on_the_selected_node() -> anyhow::Result<()> {
    let registry = Registry::default();
    let machine = Uuid::from_u128(1);
    let (connection, _closed, mut receiver) = registry.register(machine);
    assert!(registry.mark_live(machine, connection));

    let outcome = merge(Some(&registry), machine, request());
    tokio::pin!(outcome);
    let frame = tokio::select! {
        _ = &mut outcome => anyhow::bail!("merge completed before reaching the selected node"),
        received = tokio::time::timeout(Duration::from_secs(1), receiver.recv()) => received?,
    };
    {
        let Some(wire::CommandFrame::Merge(frame)) = frame else {
            anyhow::bail!("the selected node did not receive a merge");
        };
        assert_eq!(frame.payload.project_id, PROJECT);
        assert_eq!(frame.payload.mode, wire::WorkspaceMode::Worktree);
        assert_eq!(frame.payload.path, "/node/worktrees/project/topic");
        assert_eq!(frame.payload.source_root, "/node/project");
        assert_eq!(frame.payload.branch_name, "topic");
        assert_eq!(frame.payload.target_branch, "main");
        receiver.resolve(serde_json::from_value(serde_json::json!({
            "type": "reply",
            "v": wire::CONTRACT_VERSION,
            "request_id": frame.request_id,
            "ok": true,
            "result": {
                "outcome": "merged",
                "merge_sha": "merge-commit",
                "target_head_sha": "target-commit",
                "conflicted_files": [],
                "dirty_paths": [],
            },
        }))?);
    }
    assert_eq!(
        outcome.await.ok(),
        Some(MergeOutcome::Merged {
            merge_sha: "merge-commit".into(),
            target_head_sha: "target-commit".into(),
        }),
    );
    Ok(())
}

#[tokio::test]
async fn workspace_merge_refuses_before_sending_when_node_is_offline() {
    let registry = Registry::default();
    let error = merge(Some(&registry), Uuid::from_u128(1), request())
        .await
        .expect_err("the selected node is not connected");
    assert_eq!(error.code, "node_offline");
    assert_eq!(error.stage, Some(DeliveryStage::None));
}
