use std::sync::Arc;

use gobby_core::{hook_ledger::EpochScope, postgres_pool::Pool};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use uuid::Uuid;

use crate::agent_workspaces::AgentWorkspaceBinding;
use crate::front_door::hook_runtime::policy::SessionActivation;
use crate::hook_preparation::SessionStartDefinitionActivation;

pub(super) const SOURCE: SessionSource = SessionSource::Codex;

pub(super) async fn activate_spawned_session(
    pool: &Arc<Pool>,
    session_id: Uuid,
    project_id: Uuid,
    machine_id: Uuid,
    definition_id: Uuid,
) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let activation = SessionStartDefinitionActivation::new(
        Arc::clone(pool),
        AgentWorkspaceBinding::new(root.path().to_path_buf()),
        machine_id,
    );
    let event = HookEvent {
        event_type: HookEventType::SessionStart,
        session_id: session_id.to_string(),
        source: SOURCE,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Default::default(),
        machine_id: Some(machine_id.to_string()),
        cwd: None,
        user_id: None,
        project_id: Some(project_id.to_string()),
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: Default::default(),
    };
    let client = pool.get().await?;
    let read_binding = || async {
        let row = client
            .query_opt(
                "SELECT definition_id, session_project_id, xmin::text
                 FROM session_agent_definition_bindings WHERE session_id = $1",
                &[&session_id],
            )
            .await?;
        Ok::<_, anyhow::Error>(row.map(|row| {
            (
                row.get::<_, Uuid>(0),
                row.get::<_, Option<Uuid>>(1),
                row.get::<_, String>(2),
            )
        }))
    };
    let deliver = || async {
        activation
            .reconcile(
                &event,
                session_id,
                Some(project_id),
                Some(EpochScope::Local),
                std::time::Instant::now() + std::time::Duration::from_secs(5),
            )
            .await
            .map_err(|error| anyhow::anyhow!("admitted SessionStart failed: {error:?}"))
    };

    assert_eq!(read_binding().await?, None);
    deliver().await?;
    let first = read_binding()
        .await?
        .expect("SessionStart persists a binding");
    assert_eq!((first.0, first.1), (definition_id, Some(project_id)));
    deliver().await?;
    assert_eq!(
        read_binding().await?,
        Some(first),
        "replay preserves the binding row"
    );
    Ok(())
}
