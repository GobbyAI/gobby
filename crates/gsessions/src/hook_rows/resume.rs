//! Explicit SessionStart resume: rebind a persisted terminal row to a fresh runtime.

use chrono::Utc;
use serde_json::{Map, Value};

use super::{
    DomainError, HookMutationScope, HookRows, Row, SessionRow, TransactionError, Uuid, cacheable,
    locked_row,
};

/// Python's `rebind_resumed_terminal_session` write: the external ID and source stay as
/// the lock confirmed them, and an explicit resume revives any non-deleted row.
const RESUME_TERMINAL: &str = "UPDATE sessions
    SET project_id = $2,
        transcript_path = $3,
        terminal_context = $4,
        workflow_name = COALESCE($5, workflow_name),
        agent_depth = $6,
        sandbox_enabled = COALESCE($7, sandbox_enabled),
        status = 'active',
        transcript_processed = FALSE,
        updated_at = $8,
        last_activity = $8
    WHERE id = $1";

/// One explicit resume of a persisted terminal session.
#[derive(Clone, Copy)]
pub struct HookResumeRebind<'a> {
    /// The resumed row. The caller has already verified it: a reported external ID is
    /// only a candidate, and a verified caller or launch witness decides before this call.
    pub session_id: Uuid,
    /// The admitted machine and the row's current project.
    pub scope: HookMutationScope,
    /// The project the resumed session runs in from now on.
    pub target_project_id: Uuid,
    /// The admitted provider source, as its wire string.
    pub source: &'a str,
    /// The external ID the resuming CLI reported; it must equal the stored one.
    pub observed_external_id: &'a str,
    pub transcript_path: Option<&'a str>,
    pub terminal_context: Option<&'a Map<String, Value>>,
    pub workflow_name: Option<&'a str>,
    pub agent_depth: i32,
    pub sandbox_enabled: Option<bool>,
}

impl HookRows<'_> {
    /// Rebind a non-deleted terminal row to the resumed runtime, in one transaction under
    /// the row lock.
    ///
    /// Precondition: `session_id` is caller-verified. This owner enforces only the scope
    /// (machine, current project, source, terminal kind, not deleted) and that the stored
    /// external ID equals the observed one; it never writes the external ID. Any miss is
    /// `Ok(None)` with the row and the mapping cache untouched.
    pub async fn rebind_resumed_terminal(&self, resume: HookResumeRebind<'_>) -> Row {
        let context = Value::Object(
            resume
                .terminal_context
                .into_iter()
                .flatten()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        let row = self
            .pool
            .transaction(None, async |tx| -> Result<_, TransactionError> {
                let Some(current) = locked_row(tx, resume.session_id).await?.filter(|row| {
                    resume.scope.matches(row)
                        && row.source == resume.source
                        && row.session_type == "terminal"
                        && row.status.as_deref() != Some("deleted")
                        && row.external_id == resume.observed_external_id
                }) else {
                    return Ok(None);
                };
                let now = Utc::now();
                tx.execute(
                    RESUME_TERMINAL,
                    &[
                        &resume.session_id,
                        &resume.target_project_id,
                        &resume.transcript_path,
                        &context,
                        &resume.workflow_name,
                        &resume.agent_depth,
                        &resume.sandbox_enabled,
                        &now,
                    ],
                )
                .await?;
                self.updated_status_row(tx, &current, Some("active"), now)
                    .await
            })
            .await
            .map_err(DomainError::internal)?;
        if let Some(row) = &row {
            self.publish_resumed_mapping(row, resume.source).await;
        }
        Ok(row)
    }

    /// Publish the resumed row's mapping after its commit, under the row lock, and only
    /// while the row still carries the committed binding: a later resume or launch change
    /// that has already committed wins. A resume may move the project, so every older
    /// mapping to the row goes first; a stale one, once read, would evict the new one.
    async fn publish_resumed_mapping(&self, resumed: &SessionRow, source: &str) {
        let result: Result<(), TransactionError> = self
            .pool
            .transaction(None, async |tx| {
                if let Some(row) = locked_row(tx, resumed.id).await?
                    && row.machine_id == resumed.machine_id
                    && row.project_id == resumed.project_id
                    && row.source == source
                    && row.session_type == resumed.session_type
                    && row.external_id == resumed.external_id
                    && cacheable(&row)
                {
                    self.mappings
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .retain(|_, (cached, _)| *cached != row.id);
                    self.cache_row(&row, source);
                }
                Ok(())
            })
            .await;
        if let Err(error) = result {
            tracing::debug!(%error, "Failed to publish resumed session mapping");
        }
    }
}
