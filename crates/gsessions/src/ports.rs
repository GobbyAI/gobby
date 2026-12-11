//! Read capabilities supplied by owners outside the Sessions store.

use std::collections::BTreeMap;
use std::path::PathBuf;

use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::model::{SessionRow, TaskRefs};

type Read<'a, T> = BoxFut<'a, Result<T, DomainError>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProjectScope {
    Unconfined,
    Confined(Uuid),
}

#[derive(Debug)]
pub struct Worktree {
    pub id: Uuid,
    pub project_id: Uuid,
    pub machine_id: Uuid,
    pub path: PathBuf,
}

pub trait AgentsRead: Send + Sync {
    fn active_run_sessions<'a>(&'a self, session_ids: &'a [Uuid]) -> Read<'a, Vec<Uuid>>;

    fn session_run_parent(&self, run_id: Uuid) -> Read<'_, Option<Uuid>>;

    fn session_worktrees<'a>(
        &'a self,
        session_ids: &'a [Uuid],
        scope: ProjectScope,
    ) -> Read<'a, BTreeMap<Uuid, Worktree>>;
}

pub trait TaskRead: Send + Sync {
    fn task_refs_by_session<'a>(
        &'a self,
        session_ids: &'a [Uuid],
        scope: ProjectScope,
    ) -> Read<'a, BTreeMap<Uuid, TaskRefs>>;

    fn sessions_with_task_refs(&self, task_ref: i32, scope: ProjectScope) -> Read<'_, Vec<Uuid>>;

    fn closed_task_count(&self, session_id: Uuid, scope: ProjectScope) -> Read<'_, i64>;

    fn checkout_worktree(
        &self,
        session_id: Uuid,
        scope: ProjectScope,
    ) -> Read<'_, Option<Worktree>>;
}

pub trait MemoryRead: Send + Sync {
    fn memories_created(&self, session_id: Uuid, scope: ProjectScope) -> Read<'_, i64>;
}

pub trait SkillsRead: Send + Sync {
    fn skills_used(&self, session_id: Uuid, scope: ProjectScope) -> Read<'_, i64>;
}

pub trait WorkflowAuditRead: Send + Sync {
    fn audit_events(&self, session_id: Uuid) -> Read<'_, Vec<Value>>;
}

pub trait StepInstancesRead: Send + Sync {
    fn active_step_instances(&self, session_id: Uuid) -> Read<'_, Vec<Value>>;
}

pub struct WebChatResume {
    pub active: bool,
    pub resumable: bool,
    pub acp: Option<Map<String, Value>>,
}

pub trait WebChatRead: Send + Sync {
    fn resume_candidates<'a>(
        &'a self,
        sessions: &'a [SessionRow],
    ) -> Read<'a, BTreeMap<Uuid, WebChatResume>>;
}

pub trait PipelinesRead: Send + Sync {
    fn active_execution_sessions<'a>(&'a self, session_ids: &'a [Uuid]) -> Read<'a, Vec<Uuid>>;
}

pub trait VariableDefaultsRead: Send + Sync {
    fn defaults<'a>(&'a self, session: &'a SessionRow) -> Read<'a, Map<String, Value>>;
}

pub trait SessionVariablesRead: Send + Sync {
    fn stored_variables(&self, session_id: Uuid) -> Read<'_, Map<String, Value>>;
}
