//! Integration suite for `gobby-projects`.
//!
//! Each top-level test file is one module of this program, so the crate builds a
//! single integration test binary.

#[cfg(unix)]
#[path = "attachment_upload.rs"]
mod attachment_upload;
#[path = "family.rs"]
mod family;
#[path = "node_admission.rs"]
mod node_admission;
#[path = "user_document.rs"]
mod user_document;
