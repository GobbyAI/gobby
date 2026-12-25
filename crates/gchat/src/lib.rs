//! Workspace-private chat conversation storage and route family.

pub mod acp_lifecycle;
mod admission;
mod attachment_view;
pub mod caller_turn;
mod cleanup;
pub mod cli_attachments;
pub mod codex_items;
pub mod family;
pub mod hosts;
pub mod lifecycle;
mod query;
pub mod resume_read;
mod routes;
pub mod runtime_health;
pub mod session_create;
pub mod speech;
pub mod store;
pub mod sweep;
pub mod tool_approval;
pub mod turn_hooks;
pub mod turn_output;
pub mod wire;
pub mod ws_config;
pub mod ws_decisions;
pub mod ws_handoff;
pub mod ws_heartbeat;
mod ws_lifecycle;
pub mod ws_observe;
pub mod ws_reconnect;
pub mod ws_turn;

pub use admission::NodeHistoryDelete;
pub use cleanup::HistoryDeleteWaitObserver;
pub use family::{CHAT, ChatFamily, ConfinedHistory};
