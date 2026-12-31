//! The nightly memory dream as a native cron handler.

use anyhow::Result;
use gobby_cron::scheduler::RunOutcome;
use gobby_memory::MemoryFamily;

use super::NativeCronHandlers;

#[allow(dead_code, reason = "the serve composition does not register it yet")]
pub(crate) const HANDLER: &str = "memory.dream";

#[allow(dead_code, reason = "the serve composition does not register it yet")]
pub(crate) fn register(
    handlers: &mut NativeCronHandlers,
    _family: &'static MemoryFamily,
) -> Result<()> {
    handlers.register(HANDLER, |_, _, _| async {
        RunOutcome::Failed("the native memory dream is not implemented".into())
    })
}
