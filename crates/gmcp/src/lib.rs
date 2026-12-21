//! Native MCP wrapper transport for the Gobby daemon.

pub mod arguments;
pub mod call_tool;
pub use gobby_core::mcp_canonical as canonical;
pub mod contract;
pub mod daemon;
pub mod daemon_start;
mod handshake_bound;
mod restart_hold;
pub mod server;
mod session_binding;
pub mod shaping;
pub mod terminal_context;
pub mod tools;
pub mod transport;
