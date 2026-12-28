//! Dormant native event bodies for the hook dispatch seam.

use chrono::{DateTime, Utc};

pub mod after_tool;
pub mod agent;
pub mod compact_continuation;
pub mod compaction;
pub mod composer;
pub mod continuation_delivery;
pub mod droid_compact_start;
pub mod observation;
pub mod session_end;
pub mod session_start;
pub mod shell_receipts;
pub mod stop;
pub mod tool;
pub mod worktree;

/// When the CLI raised `event`, which is earlier than its delivery for a replayed hook.
pub(crate) fn event_time(event: &gobby_workflows::event::HookEvent) -> DateTime<Utc> {
    let raised = event.timestamp;
    DateTime::from_timestamp(raised.unix_timestamp(), raised.nanosecond()).unwrap_or_else(Utc::now)
}

#[cfg(test)]
pub(crate) mod test_support;
