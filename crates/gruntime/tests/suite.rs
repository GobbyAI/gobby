//! Integration suite for `gobby-runtime`.
//!
//! Each top-level test file is one module of this program, so the crate builds a
//! single integration test binary. A module that needs a feature carries its `cfg`
//! here, where its former `required-features` gated a separate binary.

// Shared helpers load once here; every test module reaches them through `super`.
#[path = "common/mod.rs"]
mod common;

#[path = "active_credentials.rs"]
mod active_credentials;

#[path = "capabilities.rs"]
mod capabilities;

#[path = "challenge.rs"]
#[cfg(unix)]
mod challenge;

#[path = "config.rs"]
mod config;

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

#[path = "managed_credential.rs"]
#[cfg(unix)]
mod managed_credential;

#[path = "managed_launch.rs"]
#[cfg(unix)]
mod managed_launch;

#[path = "managed_rotation.rs"]
#[cfg(unix)]
mod managed_rotation;

#[path = "renewal.rs"]
#[cfg(unix)]
mod renewal;

#[path = "secrets.rs"]
mod secrets;

#[path = "signed.rs"]
#[cfg(unix)]
mod signed;

#[path = "vectors_a1.rs"]
#[cfg(unix)]
mod vectors_a1;

#[path = "verify.rs"]
mod verify;
