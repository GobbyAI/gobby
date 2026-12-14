//! Workspace-private chat conversation storage and route family.

mod attachment_view;
mod cleanup;
pub mod family;
mod query;
mod routes;
pub mod store;
pub mod sweep;
pub mod wire;

pub use family::{CHAT, ChatFamily, ConfinedHistory};
