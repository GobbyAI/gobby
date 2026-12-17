//! Explicit fixture composition for scanned Skills installation.

use std::collections::BTreeMap;
use std::future::Future;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

use crate::parser::ParsedSkill;
use crate::scanner::{ScanError, ScanFile, Scanner};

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

impl InstallOrigin {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Github => "github",
            Self::Zip => "zip",
            Self::Hub => "hub",
        }
    }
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
pub struct InstallFixture {
    scanner: Scanner,
    acquire: Box<AcquireSnapshot>,
    publish: Box<PublishSnapshot>,
}

type AcquireSnapshot = dyn Fn(InstallSource, Option<Uuid>) -> BoxFut<'static, Result<Vec<InstallSnapshot>, DomainError>>
    + Send
    + Sync;
type PublishSnapshot = dyn Fn(InstallSnapshot, Option<Uuid>) -> BoxFut<'static, Result<InstallReceipt, DomainError>>
    + Send
    + Sync;

pub(crate) enum InstallFailure {
    Acquire(DomainErrorClass),
    Publish(DomainErrorClass),
    InvalidSnapshot,
    Scan(ScanError),
}

impl InstallFailure {
    pub(crate) fn public_error(self) -> DomainError {
        use DomainErrorClass as Class;
        let (class, message) = match self {
            Self::Acquire(Class::Missing) => (Class::Missing, "Skill source not found"),
            Self::Acquire(Class::Validation) => (Class::Validation, "Invalid skill source"),
            Self::Acquire(Class::Forbidden) => (
                Class::Forbidden,
                "Skill source is unavailable to this caller",
            ),
            Self::Acquire(Class::Unavailable | Class::Capacity) => {
                (Class::Unavailable, "Skill source unavailable")
            }
            Self::Publish(Class::Conflict) => (Class::Conflict, "Skill already exists"),
            Self::Publish(Class::Validation) | Self::InvalidSnapshot => {
                (Class::Validation, "Invalid skill snapshot")
            }
            Self::Scan(ScanError::Unsafe { .. }) => {
                (Class::Validation, "Skill failed security scan")
            }
            Self::Scan(ScanError::Unavailable) => {
                (Class::Unavailable, "Security scanner unavailable")
            }
            Self::Acquire(_) | Self::Publish(_) | Self::Scan(ScanError::Unexpected) => {
                (Class::Internal, "Internal server error")
            }
        };
        DomainError::new(class, message)
    }
}

impl InstallFixture {
    pub fn new<Acquire, Acquisition, Publish, Publication>(
        scanner: Scanner,
        acquire: Acquire,
        publish: Publish,
    ) -> Self
    where
        Acquire: Fn(InstallSource, Option<Uuid>) -> Acquisition + Send + Sync + 'static,
        Acquisition: Future<Output = Result<Vec<InstallSnapshot>, DomainError>> + Send + 'static,
        Publish: Fn(InstallSnapshot, Option<Uuid>) -> Publication + Send + Sync + 'static,
        Publication: Future<Output = Result<InstallReceipt, DomainError>> + Send + 'static,
    {
        Self {
            scanner,
            acquire: Box::new(move |source, project| Box::pin(acquire(source, project))),
            publish: Box::new(move |snapshot, project| Box::pin(publish(snapshot, project))),
        }
    }

    pub(crate) async fn acquire(
        &self,
        source: InstallSource,
        project: Option<Uuid>,
    ) -> Result<Vec<InstallSnapshot>, InstallFailure> {
        (self.acquire)(source, project)
            .await
            .map_err(|error| InstallFailure::Acquire(error.class()))
    }

    pub(crate) async fn acquire_one(
        &self,
        source: InstallSource,
        project: Option<Uuid>,
    ) -> Result<InstallSnapshot, InstallFailure> {
        let [snapshot] = self
            .acquire(source, project)
            .await?
            .try_into()
            .map_err(|_| InstallFailure::InvalidSnapshot)?;
        Ok(snapshot)
    }

    fn scan(&self, snapshot: &InstallSnapshot) -> Result<(), InstallFailure> {
        let files = snapshot
            .files
            .iter()
            .map(|(path, content)| {
                let content =
                    std::str::from_utf8(content).map_err(|_| InstallFailure::InvalidSnapshot)?;
                Ok(ScanFile { path, content })
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.scanner
            .scan_for_publish(&snapshot.skill.name, &snapshot.skill.body, &files)
            .map_err(InstallFailure::Scan)?;
        Ok(())
    }

    pub(crate) async fn publish(
        &self,
        snapshot: InstallSnapshot,
        project: Option<Uuid>,
    ) -> Result<InstallReceipt, InstallFailure> {
        self.scan(&snapshot)?;
        (self.publish)(snapshot, project)
            .await
            .map_err(|error| InstallFailure::Publish(error.class()))
    }
}
