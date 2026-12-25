//! Status writes that hook activity backs.

use chrono::Utc;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::TransactionError;
use gobby_core::session_variables::SessionVariableMutation;
use uuid::Uuid;

use super::{HookRows, Row, locked_row};
use crate::register::past_revival_horizon;

impl HookRows<'_> {
    /// Mark a session of `project_id` active unless it is past the revival horizon. True only
    /// when the committed row is active; the caller logs any error.
    pub async fn confirm_activity_in_project(
        &self,
        session_id: Uuid,
        project_id: Uuid,
    ) -> Result<bool, DomainError> {
        let row = self
            .status_from_hook(session_id, "active", true, Some(project_id))
            .await?;
        Ok(row.is_some_and(|row| row.status.as_deref() == Some("active")))
    }

    /// `project` limits the write to a session of that project.
    pub(super) async fn status_from_hook(
        &self,
        session_id: Uuid,
        status: &str,
        activity: bool,
        project: Option<Uuid>,
    ) -> Row {
        // The write can bring an ended session back, which takes this lock before the row.
        let lock = SessionVariableMutation { session_id };
        self.pool
            .transaction(Some(&lock), async |tx| -> Result<_, TransactionError> {
                let Some(current) = locked_row(tx, session_id).await? else {
                    return Ok(None);
                };
                if project.is_some_and(|project| project != current.project_id) {
                    return Ok(None);
                }
                let now = Utc::now();
                if activity && past_revival_horizon(&current, now) {
                    return Ok(Some(current));
                }
                let current_status = current.status.as_deref();
                if current_status.is_none()
                    || current_status == Some("deleted")
                    || (!activity && current_status == Some("expired"))
                {
                    return Ok(None);
                }
                tx.execute(
                    "UPDATE sessions SET status = $2, updated_at = $3,
                    transcript_processed = CASE WHEN $4 THEN FALSE ELSE transcript_processed END,
                    last_activity = CASE WHEN $4 THEN $3 ELSE last_activity END WHERE id = $1",
                    &[&session_id, &status, &now, &activity],
                )
                .await?;
                self.updated_status_row(tx, &current, Some(status), now)
                    .await
            })
            .await
            .map_err(DomainError::internal)
    }
}
