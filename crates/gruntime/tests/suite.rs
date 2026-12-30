//! Integration suite for `gobby-runtime`.
//!
//! Each top-level test file is one module of this program, so the crate builds a
//! single integration test binary. A module that needs a feature carries its `cfg`
//! here, where its former `required-features` gated a separate binary.

// Shared helpers load once here; every test module reaches them through `super`.
#[path = "common/mod.rs"]
mod common;

#[path = "activation.rs"]
#[cfg(unix)]
mod activation;

#[path = "active_credentials.rs"]
mod active_credentials;

#[path = "active_reads.rs"]
mod active_reads;

#[path = "candidate.rs"]
mod candidate;

#[path = "capabilities.rs"]
mod capabilities;

#[path = "challenge.rs"]
#[cfg(unix)]
mod challenge;

#[path = "classifier.rs"]
mod classifier;

#[path = "config.rs"]
mod config;

#[path = "config_write.rs"]
mod config_write;

#[path = "embedding_switch_journal.rs"]
mod embedding_switch_journal;

#[path = "endpoint_probe.rs"]
#[cfg(unix)]
mod endpoint_probe;

mod export;

#[path = "grant.rs"]
mod grant;

#[path = "handshake.rs"]
mod handshake;

#[path = "handshake_maintenance.rs"]
#[cfg(unix)]
mod handshake_maintenance;

#[path = "handshake_managed.rs"]
#[cfg(unix)]
mod handshake_managed;

#[path = "maintenance_grant.rs"]
#[cfg(unix)]
mod maintenance_grant;

#[path = "managed_credential.rs"]
#[cfg(unix)]
mod managed_credential;

#[path = "managed_launch.rs"]
#[cfg(unix)]
mod managed_launch;

#[path = "managed_rotation.rs"]
#[cfg(unix)]
mod managed_rotation;

#[path = "preview.rs"]
mod preview;

#[path = "prompts.rs"]
mod prompts;

#[path = "renewal.rs"]
#[cfg(unix)]
mod renewal;

#[path = "reserved_names.rs"]
mod reserved_names;

#[path = "secret_routes.rs"]
mod secret_routes;

// The proxied-save cases initialize a file-backed key in the shared hub fixture.
#[path = "secret_save.rs"]
#[cfg(unix)]
mod secret_save;

#[path = "secret_scope.rs"]
mod secret_scope;

#[path = "secret_write.rs"]
mod secret_write;

#[path = "secrets.rs"]
mod secrets;

#[path = "shlex.rs"]
mod shlex;

#[path = "signed.rs"]
#[cfg(unix)]
mod signed;

#[path = "vectors_a1.rs"]
#[cfg(unix)]
mod vectors_a1;

#[path = "validation.rs"]
mod validation;

#[path = "validation_preview.rs"]
mod validation_preview;

#[path = "values_patch.rs"]
mod values_patch;

#[path = "verify.rs"]
mod verify;

#[path = "yaml12.rs"]
mod yaml12;
