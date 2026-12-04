//! Dormant files migration entry points for the operator and cutover owners.

use std::path::Path;

use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

/// The caller's held daemon maintenance singleton.
pub trait SingletonClaim: Sync {}

/// The files migrated, skipped, seeded, and reconciled.
#[derive(Debug)]
pub struct MigrationReport {
    pub status: String,
    pub published: Vec<String>,
    pub skipped: Vec<String>,
    pub seeded: Vec<String>,
    pub rewritten_attachments: usize,
    pub unrewritten_attachments: Vec<String>,
}

impl MigrationReport {
    /// The operator command's report envelope.
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status,
            "published": self.published,
            "skipped": self.skipped,
            "seeded": self.seeded,
            "rewritten_attachments": self.rewritten_attachments,
            "unrewritten_attachments": self.unrewritten_attachments,
        })
    }
}

/// A refusal or failure while migrating files.
#[derive(Debug, PartialEq, Eq)]
pub enum MigrationError {
    NotImplemented,
}

impl MigrationError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotImplemented => "not_implemented",
        }
    }

    pub fn published(&self) -> &[String] {
        &[]
    }
}

/// Imports legacy owner files under the maintenance claim.
pub async fn migrate(
    _home: &Path,
    _claim: &dyn SingletonClaim,
    _pool: Option<&Pool>,
) -> Result<MigrationReport, MigrationError> {
    Err(MigrationError::NotImplemented)
}

/// Relocates the existing files-home attachment tree under the maintenance claim.
pub async fn relocate_attachments(
    _home: &Path,
    _claim: &dyn SingletonClaim,
    _pool: &Pool,
) -> Result<MigrationReport, MigrationError> {
    Err(MigrationError::NotImplemented)
}
