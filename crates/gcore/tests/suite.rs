//! Integration suite for `gobby-core`.
//!
//! Each top-level test file is one module of this program, so the crate builds a
//! single integration test binary. A module that needs a feature carries its `cfg`
//! here, where its former `required-features` gated a separate binary.

#[path = "bootstrap_mode.rs"]
mod bootstrap_mode;

#[path = "bootstrap_run_modes.rs"]
mod bootstrap_run_modes;

#[cfg(unix)]
#[path = "checkout_paths_below.rs"]
mod checkout_paths_below;

#[path = "child_layout.rs"]
mod child_layout;

#[path = "dependency_contracts.rs"]
mod dependency_contracts;

#[path = "domain_error.rs"]
mod domain_error;

#[path = "domain_error_http.rs"]
mod domain_error_http;

#[path = "domain_error_internal.rs"]
mod domain_error_internal;

#[cfg(feature = "route-family")]
#[path = "domain_error_python.rs"]
mod domain_error_python;

#[path = "invisible_unicode.rs"]
mod invisible_unicode;

#[path = "json_depth.rs"]
mod json_depth;

#[path = "json_dumps.rs"]
mod json_dumps;

#[path = "mcp_contract.rs"]
mod mcp_contract;

#[path = "pid_file_record.rs"]
mod pid_file_record;

#[cfg(feature = "postgres-pool")]
#[path = "project_fence.rs"]
mod project_fence;

#[cfg(unix)]
#[path = "project_metadata.rs"]
mod project_metadata;

#[cfg(windows)]
#[path = "project_metadata_windows.rs"]
mod project_metadata_windows;

#[path = "public_boundary.rs"]
mod public_boundary;

#[path = "redaction.rs"]
mod redaction;

#[cfg(feature = "route-family")]
#[path = "route_claims.rs"]
mod route_claims;

#[cfg(feature = "postgres-pool")]
#[path = "session_variables.rs"]
mod session_variables;

#[path = "tailscale_serve.rs"]
mod tailscale_serve;

#[path = "terminal_output.rs"]
mod terminal_output;

#[path = "tool_chat_commands.rs"]
mod tool_chat_commands;

#[path = "tool_error_text_vectors.rs"]
mod tool_error_text_vectors;

#[path = "tool_outcomes_vectors.rs"]
mod tool_outcomes_vectors;

#[path = "tool_results_config.rs"]
mod tool_results_config;

#[path = "tool_results_offload.rs"]
mod tool_results_offload;

#[cfg(all(feature = "postgres-pool", feature = "search"))]
#[path = "tool_results_store.rs"]
mod tool_results_store;
