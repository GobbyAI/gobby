//! Scoped transcript association after bounded filesystem discovery.

use chrono::Utc;
use gobby_core::domain_error::DomainError;

use super::{HookMutationScope, HookRows, Row, RowEffect, locked_row};
use crate::model::SessionRow;

impl HookRows<'_> {
    /// Associate the transcript if the admitted row still matches the discovery snapshot.
    pub async fn update_transcript_path_in_scope(
        &self,
        scope: HookMutationScope,
        previous: &SessionRow,
        path: &str,
    ) -> Row {
        self.pool
            .transaction(None, async |tx| {
                let Some(current) = locked_row(tx, previous.id)
                    .await?
                    .filter(|row| scope.matches(row))
                else {
                    return Ok(None);
                };
                if current.source != previous.source || current.external_id != previous.external_id
                {
                    return Ok(None);
                }
                if current.transcript_path != previous.transcript_path {
                    return Ok(Some(current));
                }
                self.change_row_in(
                    tx,
                    current.id,
                    "UPDATE sessions SET transcript_path = $2, updated_at = $3 WHERE id = $1",
                    &[&current.id, &path, &Utc::now()],
                    RowEffect::Notify,
                )
                .await
            })
            .await
            .map_err(DomainError::internal)
    }
}
