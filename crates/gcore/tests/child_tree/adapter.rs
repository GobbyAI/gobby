//! The public entry the environment and lookup reds run against.

pub use gobby_core::child::{
    BASE_ENV_ALLOW, EnvPolicy, KeyCase, LookupMode, ProviderEnvironment, compose_env,
    compose_env_with, is_drive_relative, resolve_executable,
};
