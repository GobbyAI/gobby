//! The nightly memory dream as a native cron handler.

use anyhow::Result;
use gobby_cron::executor::ActionResult;
use gobby_cron::model::RunStatus;
use gobby_cron::scheduler::RunOutcome;
use gobby_memory::MemoryFamily;

use super::NativeCronHandlers;

pub(crate) const HANDLER: &str = "memory.dream";

pub(crate) fn register(
    handlers: &mut NativeCronHandlers,
    family: &'static MemoryFamily,
) -> Result<()> {
    handlers.register(HANDLER, move |_, _, mut stop| async move {
        // The runner only signals a lost lease or a timeout. Dropping the dream ends its job.
        let result = tokio::select! {
            biased;
            _ = stop.wait_for(|stopping| *stopping) => {
                return RunOutcome::Failed("the nightly memory dream was stopped".into());
            }
            result = family.run_nightly_dream() => result,
        };
        match result {
            Ok(output) => RunOutcome::Action(ActionResult {
                status: RunStatus::Completed,
                output: Some(output),
                error: None,
            }),
            Err(error) => RunOutcome::Failed(error.to_string()),
        }
    })
}

#[cfg(test)]
pub(crate) async fn reconcile_job(
    _pool: &gobby_core::postgres_pool::Pool,
    _project: uuid::Uuid,
    _enabled: bool,
    _schedule: &str,
    _action_config: &serde_json::Value,
) -> Result<()> {
    Ok(())
}
