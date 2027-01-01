use super::*;
use crate::nodes::registry::Registry;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::write_fence::WriteFence;
use std::sync::Arc;

const PROJECT: &str = "d4000000-0000-4000-8000-000000000001";
const MERGE_SHA: &str = "1111111111111111111111111111111111111111";
const TARGET_SHA: &str = "2222222222222222222222222222222222222222";

fn nodes() -> anyhow::Result<HubNodes> {
    let db = Pool::build(
        "postgresql://fixture@127.0.0.1:1/fixture",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-workspace-merge-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?
    .with_fence(WriteFence::new("workspace-merge-fixture", 1));
    Ok(HubNodes {
        db: Arc::new(db),
        registry: Registry::default(),
        timing: Default::default(),
    })
}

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
    let nodes = nodes()?;
    let machine = Uuid::from_u128(1);
    let (connection, _closed, mut receiver) = nodes.registry.register(machine);
    assert!(nodes.registry.mark_live(machine, connection));

    let outcome = send(Some(&nodes), &nodes.db, machine, request());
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
                "merge_sha": MERGE_SHA,
                "target_head_sha": TARGET_SHA,
                "conflicted_files": [],
                "dirty_paths": [],
            },
        }))?);
    }
    assert_eq!(
        outcome.await.ok(),
        Some(MergeOutcome::Merged {
            merge_sha: MERGE_SHA.into(),
            target_head_sha: TARGET_SHA.into(),
        }),
    );
    Ok(())
}

#[tokio::test]
async fn workspace_merge_refuses_before_sending_when_node_is_offline() -> anyhow::Result<()> {
    let nodes = nodes()?;
    let error = send(Some(&nodes), &nodes.db, Uuid::from_u128(1), request())
        .await
        .expect_err("the selected node is not connected");
    assert_eq!(error.code, "node_offline");
    assert_eq!(error.stage, Some(DeliveryStage::None));
    Ok(())
}

#[test]
fn workspace_merge_refuses_commit_ids_on_an_unmerged_reply() {
    let reply = wire::MergeResult {
        outcome: wire::MergeOutcome::Busy,
        merge_sha: Some(MERGE_SHA.into()),
        target_head_sha: Some(TARGET_SHA.into()),
        conflicted_files: Vec::new(),
        dirty_paths: Vec::new(),
    };
    assert!(outcome(reply).is_none());
}
