//! The daemon's composition of the native hook runtime (HOOK-3 plan pairs 16-17). It stays
//! dormant: serve.rs binds none of it until the joint switch leaves Proxy.

pub mod allow_audit;
mod command_effects;
#[cfg(all(test, unix))]
pub(crate) use command_effects::command_host as test_command_host;
mod gateway;
pub mod gateway_slot;
pub mod git_operation_ownership;
pub mod helper_queries;
pub mod hold_open;
pub mod hook_extensions;
pub mod observer_host;
pub mod path_host;
pub mod policy;
pub(crate) mod pre_dispatch_failure;
pub mod proxy_hooks;

#[cfg(test)]
mod model_context_tests;
