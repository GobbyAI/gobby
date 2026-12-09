//! Workspace-private chat conversation storage and route family.

mod attachment_view;
pub mod family;
mod query;
mod routes;
pub mod store;
pub mod wire;

pub use family::{CHAT, ChatFamily, ConfinedHistory};
