//! Integration suite for `gobby-hooks`.
//!
//! Each top-level test file is one module of this program, so the crate builds a
//! single integration test binary. A module that needs a feature carries its `cfg`
//! here, where its former `required-features` gated a separate binary.

#[path = "cli_runtime_stamp.rs"]
mod cli_runtime_stamp;

#[path = "cli_schema_identity.rs"]
mod cli_schema_identity;

#[path = "contract.rs"]
mod contract;

#[path = "inbox_fallback.rs"]
mod inbox_fallback;

#[cfg(unix)]
#[path = "agy_acp_guard.rs"]
mod agy_acp_guard;
