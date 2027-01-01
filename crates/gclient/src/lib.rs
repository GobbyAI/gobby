//! Gobby terminal workspace client (`gclient`).

#[cfg(test)]
#[path = "../tests/mock_daemon/transport.rs"]
mod mock_daemon;

#[cfg(test)]
#[path = "../tests/variables_verb.rs"]
mod variables_verb;

pub mod app;
pub mod command;
pub mod copy_mode;
pub mod daemon;
pub mod frame_source;
pub mod input;
pub mod key_input;
pub mod logging;
#[doc(hidden)]
pub mod mcp_server;
pub mod prefs;
pub mod startup;
pub mod teardown;
pub mod theme;
pub mod ui;
pub mod views;

pub use app::Workspace;
pub use daemon::{decode_message, encode_message, GOLDEN_NAMES, TERMINAL_WS_SAFE_INTEGER_MAX};
pub use frame_source::{
    AttachLocator, FrameDelivery, FrameError, FrameSource, ScriptedFrameSource,
};
