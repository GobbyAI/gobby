//! Explicit fixture composition for scanned Skills installation.

use std::collections::BTreeMap;
use std::future::Future;

use gobby_core::domain_error::DomainError;
use serde_json::Value;
use uuid::Uuid;

use crate::parser::ParsedSkill;
use crate::scanner::Scanner;

#[derive(Debug, PartialEq, Eq)]
pub enum InstallSource {
    Import(String),
    Hub {
        hub_name: String,
        slug: String,
        version: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallOrigin {
    Local,
    Github,
    Zip,
    Hub,
}

pub struct InstallSnapshot {
    pub skill: ParsedSkill,
    pub files: BTreeMap<String, Vec<u8>>,
    pub origin: InstallOrigin,
    pub source_path: String,
    pub source_ref: Option<String>,
}

pub struct InstallReceipt {
    pub id: Uuid,
    pub record: Value,
}

/// Acquisition, scan and publication supplied only by fixture composition.
pub struct InstallFixture;

impl InstallFixture {
    pub fn new<Acquire, Acquisition, Publish, Publication>(
        _scanner: Scanner,
        _acquire: Acquire,
        _publish: Publish,
    ) -> Self
    where
        Acquire: Fn(InstallSource, Option<Uuid>) -> Acquisition + Send + Sync + 'static,
        Acquisition: Future<Output = Result<Vec<InstallSnapshot>, DomainError>> + Send + 'static,
        Publish: Fn(InstallSnapshot, Option<Uuid>) -> Publication + Send + Sync + 'static,
        Publication: Future<Output = Result<InstallReceipt, DomainError>> + Send + 'static,
    {
        Self
    }
}
