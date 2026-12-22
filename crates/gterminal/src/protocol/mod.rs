//! Shared wire protocol and presentation encoding code.

#[cfg(unix)]
pub(crate) mod render_ansi;
mod wire;

pub use wire::*;

/// Version of the newline-delimited host control protocol.
pub const CONTROL_PROTOCOL_VERSION: u32 = 1;
