//! The web-chat hold-open interactions: the one process-wide pending interaction store and the
//! `tool_status` frame a held tool publishes, ports of `src/gobby/servers/pending_interactions.py`
//! and the web-chat branch of `src/gobby/servers/routes/mcp/hook_hold_open.py`.
//!
//! Dormant: nothing calls [`bind`], which builds the store once for the hold-open lane and the
//! web decision host to share. The hook door's `interactions()` stays `None` until the chat
//! runtime supplies a production [`ConversationLookup`].
//!
//! What the chat runtime and the delivery that waits must keep:
//! - B1: the lookup answers `Some("")` for a client bound to an empty conversation id, never
//!   `None`, because `None` receives every session's frame.
//! - B2: the delivery resolves its turn wait from the answer it gets back; `timeout` covers both
//!   an expired and a superseded interaction.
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
//! - A second wait on an interaction already being waited on is denied as `unknown_interaction`;
//!   Python's waits share one future.
//! - The broker's `publish_where` skips a client that is not yet ready for broadcasts.
//! - `rebroadcast` leaves out the keys of a payload that is not an object; every payload stored
//!   here is one.

pub mod binding;
pub mod publish;
pub mod store;

pub use binding::{Bound, NativeInteractions, bind};
pub use publish::{ConnectionFrames, ConversationLookup, PendingToolFrames, pending_tool_frame};
pub use store::{Held, NewInteraction, PendingContext, PendingInteractionStore, wait_resolution};

#[cfg(test)]
mod binding_tests;
#[cfg(test)]
mod db_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod turn_tests;
