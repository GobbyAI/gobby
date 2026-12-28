use std::sync::Arc;

use gobby_core::hub_identity::system_session_id;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_pipelines::executor::{BoxFuture, PipelineSessions, RegisterSession, SessionRecord};
use gobby_sessions::hook_rows::{
    HookExternalSession, HookRegistration, HookRows, RegistrationParent,
};
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::variables::mark_pipeline_agent_type;
use uuid::Uuid;

/// Owns the native session operations for pipeline child sessions.
pub struct NativePipelineSessions {
    pool: Arc<Pool>,
    status: StatusSink,
    machine: Uuid,
}

impl NativePipelineSessions {
    pub fn new(pool: Arc<Pool>, status: StatusSink, machine: Uuid) -> Self {
        Self {
            pool,
            status,
            machine,
        }
    }

    fn rows(&self) -> HookRows<'_> {
        HookRows::new(&self.pool, &self.status, None, self.machine)
    }

    fn belongs_here(&self, row: &SessionRow) -> bool {
        row.machine_id == self.machine && row.source == "pipeline"
    }

    async fn register_source(
        &self,
        request: RegisterSession,
        source: &str,
    ) -> Result<SessionRecord, String> {
        if request.source != source {
            return Err("Pipeline session source was refused".to_owned());
        }
        check_lease(&self.pool.effective_capture())?;
        let rows = self.rows();
        let id = rows
            .register_session(HookRegistration {
                external_id: &request.external_id,
                source,
                project_id: Some(request.project_id),
                machine_id: Some(self.machine),
                parent: RegistrationParent::Explicit(Some(request.parent_session_id)),
                transcript_path: None,
                git_branch: None,
                project_path: None,
                terminal_context: None,
                workflow_name: None,
                agent_depth: request.agent_depth,
                sandbox_enabled: None,
            })
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "Pipeline session registration was refused".to_owned())?;
        rows.get(id)
            .await
            .map_err(|error| error.to_string())?
            .filter(|row| row.machine_id == self.machine && row.source == source)
            .filter(|row| {
                source != "cron"
                    || (row.project_id == request.project_id
                        && row.parent_session_id == Some(request.parent_session_id))
            })
            .map(record)
            .ok_or_else(|| "Pipeline session is unavailable".to_owned())
    }
}

fn record(row: SessionRow) -> SessionRecord {
    SessionRecord {
        id: row.id,
        parent_session_id: row.parent_session_id,
    }
}

fn check_lease(lease: &FenceCapture) -> Result<(), String> {
    if lease.is_current() && !lease.refused() {
        return Ok(());
    }
    lease.note_refused();
    Err("Pipeline runtime lease is no longer active".to_owned())
}

impl PipelineSessions for NativePipelineSessions {
    fn find_by_external_id<'a>(
        &'a self,
        external_id: &'a str,
        project_id: Uuid,
        source: &'a str,
    ) -> BoxFuture<'a, Result<Option<SessionRecord>, String>> {
        Box::pin(async move {
            self.rows()
                .find_by_external_id(HookExternalSession {
                    external_id,
                    source,
                    project_id: Some(project_id),
                    session_type: Some("terminal"),
                })
                .await
                .map(|row| row.filter(|row| self.belongs_here(row)).map(record))
                .map_err(|error| error.to_string())
        })
    }

    fn find_active_by_external_id<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFuture<'a, Result<Option<SessionRecord>, String>> {
        Box::pin(async move {
            self.rows()
                .find_active_by_external_id(external_id, source, "terminal")
                .await
                .map(|row| row.filter(|row| self.belongs_here(row)).map(record))
                .map_err(|error| error.to_string())
        })
    }

    fn register(&self, request: RegisterSession) -> BoxFuture<'_, Result<SessionRecord, String>> {
        Box::pin(self.register_source(request, "pipeline"))
    }

    fn register_cron(
        &self,
        request: RegisterSession,
    ) -> BoxFuture<'_, Result<SessionRecord, String>> {
        Box::pin(async move {
            if request.parent_session_id != system_session_id(self.machine) {
                return Err("Cron session parent was refused".to_owned());
            }
            self.register_source(request, "cron").await
        })
    }

    fn mark_pipeline_agent_type(&self, session_id: Uuid) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            check_lease(&self.pool.effective_capture())?;
            mark_pipeline_agent_type(&self.pool, session_id, self.machine)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn close(&self, session_id: Uuid) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let lease = self.pool.effective_capture();
            let rows = self.rows();
            let row = rows
                .get(session_id)
                .await
                .map_err(|error| error.to_string())?;
            if row.is_some_and(|row| self.belongs_here(&row)) {
                check_lease(&lease)?;
                rows.update_status(session_id, "deleted")
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        })
    }
}
