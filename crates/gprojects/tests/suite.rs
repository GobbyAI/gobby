//! Integration suite for `gobby-projects`.
//!
//! Each top-level test file is one module of this program, so the crate builds a
//! single integration test binary.

#[cfg(unix)]
#[path = "admission_refusal.rs"]
mod admission_refusal;
#[cfg(unix)]
#[path = "attachment_content_delete.rs"]
mod attachment_content_delete;
#[cfg(unix)]
#[path = "attachment_upload.rs"]
mod attachment_upload;
#[cfg(unix)]
#[path = "checkout_git.rs"]
mod checkout_git;
#[cfg(unix)]
#[path = "checkout_reads.rs"]
mod checkout_reads;
#[cfg(unix)]
#[path = "checkout_write.rs"]
mod checkout_write;
#[cfg(unix)]
#[path = "cwd_marker_checkout.rs"]
mod cwd_marker_checkout;
#[path = "family.rs"]
mod family;
#[cfg(unix)]
#[path = "files_migration.rs"]
mod files_migration;
#[path = "node_admission.rs"]
mod node_admission;
#[cfg(unix)]
#[path = "project_checkouts.rs"]
mod project_checkouts;
#[cfg(unix)]
#[path = "project_model_policy.rs"]
mod project_model_policy;
#[cfg(unix)]
#[path = "project_purge.rs"]
mod project_purge;
#[cfg(unix)]
#[path = "project_purge_lifecycle.rs"]
mod project_purge_lifecycle;
#[cfg(unix)]
#[path = "project_reads.rs"]
mod project_reads;
#[cfg(unix)]
#[path = "project_recovery.rs"]
mod project_recovery;
#[cfg(unix)]
#[path = "project_updates.rs"]
mod project_updates;
#[path = "user_document.rs"]
mod user_document;
#[cfg(unix)]
#[path = "verification_refresh.rs"]
mod verification_refresh;
#[cfg(unix)]
#[path = "verification_route.rs"]
mod verification_route;
