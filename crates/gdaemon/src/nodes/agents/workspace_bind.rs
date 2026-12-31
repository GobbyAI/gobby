//! Node-owned workspace binding outside the per-run queue.

use std::path::PathBuf;

use crate::agent_workspaces::folders::{FolderBinding, FolderRefusal, bind_node_folder};
use crate::node_commands::Stage;
use crate::node_commands::workspace_bind::{WorkspaceBindPayload, WorkspaceBindResult};

pub(super) async fn bind(
    home: PathBuf,
    payload: WorkspaceBindPayload,
) -> Result<WorkspaceBindResult, FolderRefusal> {
    tokio::task::spawn_blocking(move || {
        let session_id = payload.session_id.to_string();
        let path = bind_node_folder(
            &home,
            FolderBinding {
                project_id: payload.project_id,
                project_name: &payload.project_name,
                definition: &payload.definition,
                session_id: &session_id,
                seq: payload.session_seq.into(),
                persistent: payload.persistent,
                fence: payload.fence,
            },
        )?;
        let path = path
            .into_os_string()
            .into_string()
            .map_err(|_| FolderRefusal::Changed)?;
        Ok(WorkspaceBindResult { path })
    })
    .await
    .map_err(|_| FolderRefusal::Changed)?
}

pub(super) fn refusal_reply(refusal: FolderRefusal) -> (&'static str, &'static str, Stage) {
    match refusal {
        FolderRefusal::Conflict => (
            "workspace_conflict",
            "workspace binding conflicts with existing state",
            Stage::None,
        ),
        FolderRefusal::Stale => (
            "workspace_stale",
            "workspace ownership request is stale",
            Stage::None,
        ),
        FolderRefusal::Unavailable | FolderRefusal::Invalid => (
            "workspace_unavailable",
            "workspace binding unavailable",
            Stage::None,
        ),
        FolderRefusal::Changed => (
            "workspace_unavailable",
            "workspace binding unavailable",
            Stage::Partial,
        ),
    }
}
