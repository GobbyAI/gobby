//! The web-chat hold-open interactions: the one process-wide pending interaction store and the
//! `tool_status` frame a held tool publishes, ports of `src/gobby/servers/pending_interactions.py`
//! and the web-chat branch of `src/gobby/servers/routes/mcp/hook_hold_open.py`.
//!
//! Dormant: serve composes the one [`startup::WebChatStart`], which the hook lane, the web
//! decision host and the reconnect host share, only when `pending_interaction_cut` is on. It is
//! off, so the hook door's `interactions()` answers `None` and nothing is registered. An active
//! cut also needs the web chat runtime (the production [`ConversationLookup`]); without it the
//! lane refuses every hold.
//!
//! The store enters each interaction's turn wait after its row is inserted and before the frame
//! is published. It resolves that wait at resolve, expire, timeout, supersede and startup expiry,
//! through gagents' `TurnReducer`, with the interaction id as the token. It never goes through the
//! hook composer, so the seat's composer wait is never touched here. Shutdown and an unknown
//! interaction never resolve it. Python's manager does the same.
//!
//! What the chat runtime must keep:
//! - B1: the lookup answers `Some("")` for a client bound to an empty conversation id, never
//!   `None`, because `None` receives every session's frame.
//!   `ChatRuntime::connection_conversation_id` keeps it.
//!
//! Named limit: when a timeout's expire fails, the turn wait is abandoned and the waiter gets the
//! timeout, but the row stays pending until startup expiry. Until then `count_pending` still
//! counts it and `rebroadcast` still re-sends it. An answer to it gets `false` and writes nothing.
//!
//! Named differences from Python:
//! - N5: each settle writes its turn wait before it wakes the waiter; Python wakes first. Startup
//!   expiry follows the same order. One store-wide turn gate serializes every create and settle
//!   that writes a turn wait, so no interaction is resolved before it is entered.
//! - N3: the pending-tool frame reaches Python's recipients, every client whose conversation is
//!   unset or equal, only when the client may answer for the session's project and session.
//!   Python also sends it to clients that may not. Until the chat runtime's
//!   [`ConversationLookup`] is bound nothing is published, and there is never a wider fallback.
//! - A web answer settles only a pending tool of its own session and project; Python resolves
//!   any interaction id from any live conversation.
//! - N4: no Telegram question is asked until COMMS-2 activates, because the Python worker owns
//!   every live channel and every inbound answer until then. The web-chat start adds the question
//!   controller only when serve has one published, and nothing publishes one before that;
//!   [`bind`] always leaves it out.
//! - A terminal question needs the proof its hook delivery was admitted with. Without it, or
//!   after any failure, nobody is asked and the terminal's own prompt decides.
//! - A second wait on an interaction already being waited on is denied as `unknown_interaction`;
//!   Python's waits share one future.
//! - The broker's `publish_where` skips a client that is not yet ready for broadcasts.
//! - `rebroadcast` leaves out the keys of a payload that is not an object; every payload stored
//!   here is one.

pub mod answers;
pub mod binding;
pub mod publish;
mod question;
pub mod startup;
pub mod store;

pub use binding::{Bound, NativeInteractions, bind};

#[derive(Clone)]
pub(crate) enum IngressAuthority {
    Worker(crate::front_door::worker_admission::LegFence),
    Native(gobby_core::postgres_pool::FenceCapture),
}

#[derive(Debug)]
pub(crate) struct HoldAuthorityUnavailable;

impl std::fmt::Display for HoldAuthorityUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Hold-open approval authority is unavailable.")
    }
}

impl std::error::Error for HoldAuthorityUnavailable {}
pub use publish::{ConnectionFrames, ConversationLookup, PendingToolFrames, pending_tool_frame};
pub use store::{Held, NewInteraction, PendingContext, PendingInteractionStore, wait_resolution};

#[cfg(test)]
mod answers_tests;
#[cfg(test)]
mod binding_tests;
#[cfg(test)]
mod db_tests;
#[cfg(test)]
pub(crate) mod question_tests;
#[cfg(all(test, unix))]
mod startup_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod turn_tests;
