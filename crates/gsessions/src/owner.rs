//! Owner capabilities for session read projections.

use std::fmt::Display;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::route_family::BoxFut;

use crate::model::SessionRow;
use crate::ports::{
    AgentsRead, MemoryRead, PipelinesRead, ProjectScope, SessionVariablesRead, SkillsRead,
    TaskRead, VariableDefaultsRead, WebChatRead,
};

pub struct ListOwners<'a> {
    pub agents: &'a dyn AgentsRead,
    pub tasks: &'a dyn TaskRead,
    pub pipelines: &'a dyn PipelinesRead,
    pub web_chat: &'a dyn WebChatRead,
}

pub trait CommitCountRead: Send + Sync {
    fn commit_count<'a>(
        &'a self,
        session: &'a SessionRow,
        scope: ProjectScope,
    ) -> BoxFut<'a, Result<i64, DomainError>>;
}

pub struct DetailOwners<'a> {
    pub tasks: &'a dyn TaskRead,
    pub memory: &'a dyn MemoryRead,
    pub skills: &'a dyn SkillsRead,
    pub variable_defaults: &'a dyn VariableDefaultsRead,
    pub variables: &'a dyn SessionVariablesRead,
    pub commits: &'a dyn CommitCountRead,
}

/// The shared internal failure, with Python's 500 detail as its message. The cause is
/// logged here and never answered.
pub(crate) fn internal(action: &'static str, error: impl Display) -> DomainError {
    tracing::error!(%error, "{action} failed");
    DomainError::new(DomainErrorClass::Internal, "Internal server error")
}
