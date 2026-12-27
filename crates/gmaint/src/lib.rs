//! Hub maintenance that `gdaemon`'s one-shot subcommands run.
//!
//! This crate changes datastores, services and files on the hub's machine. It does not decide
//! who may ask: the subcommand admits its caller before it calls in here. Promotion, release
//! identity and generation policy stay in `gobby-core`, and nothing here copies them.

pub mod bootstrap_file;
pub mod expose;
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub mod files_archive;
pub mod hub_backup;
pub mod pack;
pub mod postgres_backup;
pub mod rotation;
pub mod services;
