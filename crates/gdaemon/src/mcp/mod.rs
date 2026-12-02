//! The native `/mcp` gateway: per-tool backend routing and the policy seam
//! every Native dispatch passes through (docs/contracts/internal-mcp.md).

mod argument_check;
pub mod authority;
pub mod call_tool;
pub mod caller_sessions;
pub mod cancel;
pub mod compat_client;
pub mod completion;
pub mod discovery;
pub mod dispatch;
mod error_code;
pub mod guards;
pub mod intercept;
pub mod leases;
mod listed_servers;
mod metrics;
pub mod preflight;
mod py_text;
pub mod routing;
pub mod runtime;
pub mod session;
pub mod surface;
