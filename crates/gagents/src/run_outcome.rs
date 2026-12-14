//! What a run's stored row tells its waiters.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::completion_wait::{CompletionRead, CompletionUnread, DurableCompletion};
use crate::runs::RunReadError;

/// Answers waits on agent runs from their rows.
pub struct RunOutcomes<'a>(pub &'a Pool);

impl CompletionRead for RunOutcomes<'_> {
    fn read(&self, run_id: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        Box::pin(async move {
            get_run_outcome(self.0, run_id)
                .await
                .map_err(|_| CompletionUnread)
        })
    }
}

/// Not built yet: every run reads as pending.
///
/// # Errors
///
/// None yet.
pub async fn get_run_outcome(
    _pool: &Pool,
    _run_id: Uuid,
) -> Result<DurableCompletion, RunReadError> {
    Ok(DurableCompletion::Pending)
}
