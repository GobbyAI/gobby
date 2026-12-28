pub mod admission;
pub mod attachments;
pub mod mailbox;
pub mod operator;
pub mod wake;

/// The hub fixture shared by the mailbox and attachment storage tests.
#[cfg(test)]
#[path = "../../tests/mailbox_support/mod.rs"]
mod mailbox_support;

pub use admission::{acknowledge_in, lock_represented_messages_in};
pub use mailbox::{Mailbox, Message, WakeDispatcher, WakeOutcome};
