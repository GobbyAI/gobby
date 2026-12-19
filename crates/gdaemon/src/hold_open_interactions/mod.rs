//! The web-chat hold-open interactions: the one process-wide pending interaction store and the
//! `tool_status` frame a held tool publishes, ports of `src/gobby/servers/pending_interactions.py`
//! and the web-chat branch of `src/gobby/servers/routes/mcp/hook_hold_open.py`.
//!
//! Dormant: nothing builds the store yet. The hook door's `interactions()` builds it once on the
//! bound path, and the hold-open lane and the web decision host share that one instance.
//!
//! Named differences from Python:
//! - N2: the delivery that waits enters and resolves the session's turn wait through the turn
//!   composer. The store keeps no lifecycle state; [`PendingInteractionStore::expire_all_pending`]
//!   answers the rows it expired so startup can resolve their waits.
//! - N3 (ruled parity): the pending-tool frame reaches Python's recipients, every client whose
//!   conversation is unset or equal, through [`PendingToolFrames`]. Until the chat runtime's
//!   [`ConversationLookup`] is bound nothing is published, and there is never a wider fallback.
//! - N4: no Telegram question is asked until COMMS-2 activates, because the Python worker owns
//!   every live channel and every inbound answer until then.

pub mod publish;
pub mod store;

pub use publish::{ConnectionFrames, ConversationLookup, PendingToolFrames, pending_tool_frame};
pub use store::{NewInteraction, PendingContext, PendingInteractionStore};

#[cfg(test)]
mod db_tests;
#[cfg(test)]
mod tests;
