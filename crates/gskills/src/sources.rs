use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::domain_error::{DomainError, DomainErrorClass};

use crate::parser::ParsedSkill;

#[derive(Debug, PartialEq, Eq)]
pub enum SkillSource {
    Local(PathBuf),
    Zip(PathBuf),
    GitHub(GitHubSource),
}

#[derive(Debug, PartialEq, Eq)]
pub struct GitHubSource {
    owner: String,
    repository: String,
    reference: Option<String>,
    path: Option<PathBuf>,
}

impl GitHubSource {
    pub fn parse(_input: &str) -> Result<Self, DomainError> {
        Ok(Self {
            owner: String::new(),
            repository: String::new(),
            reference: None,
            path: None,
        })
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn repository(&self) -> &str {
        &self.repository
    }

    pub fn reference(&self) -> Option<&str> {
        self.reference.as_deref()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

#[derive(Debug)]
pub struct GitHubSnapshot {
    pub skill: ParsedSkill,
    pub source: GitHubSource,
}

pub fn classify_source(
    _working_directory: &Path,
    _input: &str,
) -> Result<SkillSource, DomainError> {
    Err(unavailable())
}

pub fn acquire_github_snapshot(
    _stage_parent: &Path,
    _source: GitHubSource,
    _cancelled: impl Fn() -> bool,
    _checkout: impl FnOnce(&Path, &GitHubSource, Duration) -> Result<(), DomainError>,
) -> Result<GitHubSnapshot, DomainError> {
    Err(unavailable())
}

fn unavailable() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "GitHub acquisition unavailable",
    )
}
