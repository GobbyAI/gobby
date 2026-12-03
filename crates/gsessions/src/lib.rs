//! Session records and the Sessions route family.

pub mod events;
mod family;
pub mod http;
pub mod lineage;
pub mod lookup;
pub mod mcp;
pub mod model;
pub mod mutate;
pub mod ports;
pub mod refs;
pub mod register;
pub mod status_line;
pub mod store;
pub mod terminal_kill;
pub mod variables;

pub use family::{SESSIONS, SessionServices, SessionsFamily, SessionsHost, StatusWorker};
