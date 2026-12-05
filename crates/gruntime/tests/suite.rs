//! Integration suite for `gobby-runtime`.
//!
//! Each top-level test file is one module of this program, so the crate builds a
//! single integration test binary. A module that needs a feature carries its `cfg`
//! here, where its former `required-features` gated a separate binary.

// Shared helpers load once here; every test module reaches them through `super`.
#[path = "common/mod.rs"]
mod common;

#[path = "candidate.rs"]
mod candidate;

#[path = "capabilities.rs"]
mod capabilities;

#[path = "classifier.rs"]
mod classifier;

#[path = "config.rs"]
mod config;

#[path = "config_write.rs"]
mod config_write;

#[path = "embedding_switch_journal.rs"]
mod embedding_switch_journal;

#[path = "endpoint_probe.rs"]
mod endpoint_probe;

#[path = "grant.rs"]
mod grant;

#[path = "handshake.rs"]
mod handshake;

#[path = "preview.rs"]
mod preview;

#[path = "prompts.rs"]
mod prompts;

#[path = "secret_routes.rs"]
mod secret_routes;

#[path = "secret_write.rs"]
mod secret_write;

#[path = "secrets.rs"]
mod secrets;

#[path = "shlex.rs"]
mod shlex;

#[path = "validation.rs"]
mod validation;

#[path = "verify.rs"]
mod verify;

#[path = "yaml12.rs"]
mod yaml12;
