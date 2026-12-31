//! Explicit SessionStart resume: rebind a persisted terminal row to a fresh runtime.

use chrono::Utc;
use gobby_core::session_variables::SessionVariableMutation;
use serde_json::{Map, Value};

use super::{
    DomainError, HookMutationScope, HookRows, Row, SessionRow, TransactionError, Uuid, cacheable,
    locked_row,
};
use crate::mutate::SessionLock;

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

/// The thread's newest non-deleted terminal row on a machine (`$1` machine, `$2` source,
/// `$3` external ID), whatever its project or status: the only row a resume proof may
/// verify, and the rebind requires it to still be the newest. The context is read as text.
pub const NEWEST_RESUMABLE: &str =
    "SELECT id, project_id, terminal_context::text AS terminal_context
    FROM sessions
    WHERE machine_id = $1 AND source = $2 AND external_id = $3
      AND session_type = 'terminal' AND status IS DISTINCT FROM 'deleted'
    ORDER BY created_at DESC, id
    LIMIT 1";

/// The terminal owner a resume proof saw on the row: the CLI pid and start time stored in
/// its terminal context.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResumeOwner {
    pub parent_pid: u32,
    pub parent_create_time: Option<f64>,
}

impl ResumeOwner {
    /// The owner a stored terminal context names. A context stored as JSON text reads as
    /// the object it encodes. A context without an integer pid names no owner.
    pub fn stored_in(terminal_context: Option<&Value>) -> Option<Self> {
        let decoded;
        let context = match terminal_context? {
            Value::String(text) => {
                decoded = serde_json::from_str::<Value>(text).ok()?;
                &decoded
            }
            other => other,
        };
        let parent_pid = context
            .get("parent_pid")?
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())?;
        Some(Self {
            parent_pid,
            parent_create_time: context.get("parent_create_time").and_then(Value::as_f64),
        })
    }
}

/// One explicit resume of a persisted terminal session.
#[derive(Clone, Copy)]
pub struct HookResumeRebind<'a> {
    /// The resumed row. The caller has already verified it: a reported external ID is
    /// only a candidate, and a verified caller or launch witness decides before this call.
    pub session_id: Uuid,
    /// The owner the caller's proof saw on the row; the row must still store it.
    pub observed_owner: ResumeOwner,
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
    /// (machine, current project, source, terminal kind, not deleted), that the stored
    /// external ID equals the observed one, that the row is still the thread's newest
    /// non-deleted terminal row and that it still stores the owner the proof saw; it never
    /// writes the external ID. Any miss is `Ok(None)` with the row
    /// and the mapping cache untouched.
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
                // Every creation of a terminal row for this thread (Rust registration and
                // fresh child, and Python's registration) holds this lock, so no newer row
                // can appear between the newest-row check below and the commit.
                tx.acquire_lock(&SessionLock::Registration {
                    external_id: resume.observed_external_id,
                    source: resume.source,
                    session_type: "terminal",
                })
                .await?;
                // A revive takes the session's variable lock before its row.
                tx.acquire_lock(&SessionVariableMutation {
                    session_id: resume.session_id,
                })
                .await?;
                let Some(current) = locked_row(tx, resume.session_id).await?.filter(|row| {
                    resume.scope.matches(row)
                        && row.source == resume.source
                        && row.session_type == "terminal"
                        && row.status.as_deref() != Some("deleted")
                        && row.external_id == resume.observed_external_id
                        && ResumeOwner::stored_in(row.terminal_context.as_ref())
                            == Some(resume.observed_owner)
                }) else {
                    return Ok(None);
                };
                let newest: Option<Uuid> = tx
                    .query_opt(
                        NEWEST_RESUMABLE,
                        &[&current.machine_id, &current.source, &current.external_id],
                    )
                    .await?
                    .map(|row| row.try_get("id"))
                    .transpose()?;
                if newest != Some(resume.session_id) {
                    return Ok(None);
                }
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
                let pane_cleared = current.terminal_context.as_ref().is_some_and(|stored| {
                    let decoded = stored
                        .as_str()
                        .and_then(|text| serde_json::from_str(text).ok());
                    let stored = decoded.as_ref().unwrap_or(stored);
                    ["gobby_terminal_id", "gobby_pane_ref"]
                        .into_iter()
                        .any(|key| stored.get(key).is_some() && context.get(key).is_none())
                });
                if pane_cleared {
                    let session_id = resume.session_id;
                    tx.after_commit(Box::new(move || {
                        tracing::info!(
                            target: "gobby.sessions",
                            %session_id,
                            reason = %"native_resume_context_replaced",
                            "session pane context cleared"
                        );
                        Ok(())
                    }));
                }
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
