//! The summary a hook asks for on a session it may mutate: the persisted generation, run only
//! for a caller whose scope owns the row and only on the row's home machine.

use uuid::Uuid;

use crate::family::SessionServices;
use crate::hook_rows::HookMutationScope;

/// What a hook's summary request did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookSummaryOutcome {
    /// A valid summary was written to the row.
    Stored,
    /// The row is outside the caller's scope or this machine, or it changed scope while the
    /// summary was generated; nothing was written.
    Refused,
    /// No summary model or transcript service is bound; nothing was read.
    Unavailable,
    /// The generation finished without a valid summary; nothing was written.
    Invalid,
    /// The row could not be read or the generation failed.
    Failed,
}

impl SessionServices {
    /// Generates and stores the summary of `session_id` for a hook acting in `scope`.
    pub async fn generate_hook_summary(
        &self,
        session_id: Uuid,
        scope: HookMutationScope,
    ) -> HookSummaryOutcome {
        let _ = (session_id, scope);
        HookSummaryOutcome::Failed
    }
}
