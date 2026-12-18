//! The scope a memory tool call is held to, taken only from the gateway-verified caller.

use gobby_core::mcp::{ToolCaller, ToolContext};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const UNVERIFIED: &str = "Memory tools require a verified caller";

/// `gobby_core::project::PERSONAL_PROJECT_ID`, the project Python falls back to.
const PERSONAL_PROJECT: Uuid = Uuid::from_u128(0x0006_0887);

/// The verified caller's scope and the session its provenance is derived from. No tool
/// argument widens it.
pub(crate) struct ToolScope {
    /// Session and agent bearers are held to their verified project and session.
    pub confined: bool,
    /// Python's `get_current_project_id()`: the confined caller's project, else the
    /// context's. `None` resolves references in every project.
    pub current_project: Option<Uuid>,
    /// The verified calling session, never an argument.
    pub session_id: Option<Uuid>,
    /// A pipeline step names only its run session: any other session reference is refused
    /// without being resolved.
    pub session_exact: bool,
}

impl ToolScope {
    /// A missing or daemon-owned caller, or malformed verified claims, are refused, never
    /// unconfined.
    pub(crate) fn of(context: &ToolContext) -> Result<Self, Value> {
        let refused = || json!({"success":false,"error":UNVERIFIED});
        match context.caller.as_ref().ok_or_else(refused)? {
            ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. } => Ok(Self {
                confined: false,
                // An unusable context project is no project, as Python's
                // `get_current_project_id` gives none (memory_scope.py:18-25); never a refusal.
                current_project: context
                    .project_id
                    .as_deref()
                    .and_then(|id| Uuid::parse_str(id).ok()),
                session_id: context
                    .session_id
                    .as_deref()
                    .and_then(|id| Uuid::parse_str(id).ok()),
                session_exact: false,
            }),
            ToolCaller::Session {
                session_id,
                project_id,
                ..
            }
            | ToolCaller::Agent {
                session_id,
                project_id,
                ..
            } => Ok(Self {
                confined: true,
                current_project: Some(Uuid::parse_str(project_id).map_err(|_| refused())?),
                session_id: Some(Uuid::parse_str(session_id).map_err(|_| refused())?),
                session_exact: false,
            }),
            // Daemon-owned work reaches only the write tools, through `of_write`.
            ToolCaller::DaemonOwned { .. } => Err(refused()),
        }
    }

    /// The scope of a write tool call: [`ToolScope::of`], except that a pipeline step,
    /// a daemon-owned caller carrying its verified run fact, is held to that run's project
    /// and the run session the gateway dispatched it for, and names no other session.
    /// The gateway admits such a call only under its memory write policy.
    pub(crate) fn of_write(context: &ToolContext) -> Result<Self, Value> {
        let Some(ToolCaller::DaemonOwned { launcher }) = context.caller.as_ref() else {
            return Self::of(context);
        };
        let refused = || json!({"success":false,"error":UNVERIFIED});
        let fact = launcher.run_fact().ok_or_else(refused)?;
        if context.project_id.as_deref() != Some(fact.project_id()) {
            return Err(refused());
        }
        let session = context.session_id.as_deref().ok_or_else(refused)?;
        Ok(Self {
            confined: true,
            current_project: Some(Uuid::parse_str(fact.project_id()).map_err(|_| refused())?),
            session_id: Some(Uuid::parse_str(session).map_err(|_| refused())?),
            session_exact: true,
        })
    }

    /// Python's `get_current_project_id() or PERSONAL_PROJECT_ID`: the project a create
    /// writes to and the only owner a row may have for the ID tools, for every caller.
    pub(crate) fn project(&self) -> Uuid {
        self.current_project.unwrap_or(PERSONAL_PROJECT)
    }

    /// Whether a confined caller may write into `project_id`. Unconfined callers may.
    pub(crate) fn may_target(&self, project_id: &str) -> bool {
        !self.confined || Uuid::parse_str(project_id).ok() == self.current_project
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_project_is_the_shared_constant() {
        assert_eq!(
            PERSONAL_PROJECT.to_string(),
            gobby_core::project::PERSONAL_PROJECT_ID
        );
    }

    #[test]
    fn only_verified_callers_get_a_scope() {
        let project = "5e55a0f1-0000-4000-8000-0000000000d1";
        let session = "5e55a0f1-0000-4000-8000-000000000001";
        let confined = ToolScope::of(&ToolContext {
            caller: Some(ToolCaller::Session {
                session_id: session.into(),
                user_id: None,
                project_id: project.into(),
            }),
            // The dispatch context never widens the verified claims.
            project_id: Some("5e55a0f1-0000-4000-8000-0000000000d2".into()),
            ..ToolContext::default()
        })
        .expect("verified session scope");
        assert!(confined.confined);
        assert_eq!(confined.project().to_string(), project);
        assert_eq!(
            confined.session_id.map(|id| id.to_string()).as_deref(),
            Some(session)
        );
        assert!(confined.may_target(project));
        assert!(!confined.may_target("5e55a0f1-0000-4000-8000-0000000000d2"));

        for project_id in [None, Some("not-a-project-id".to_owned())] {
            let operator = ToolScope::of(&ToolContext {
                caller: Some(ToolCaller::ApiKey {
                    user_id: "user".into(),
                }),
                project_id,
                ..ToolContext::default()
            })
            .expect("unconfined scope");
            assert_eq!(operator.current_project, None);
            assert_eq!(operator.project(), PERSONAL_PROJECT);
            assert!(operator.may_target("5e55a0f1-0000-4000-8000-0000000000d2"));
        }

        for refused in [
            ToolContext::default(),
            ToolContext {
                caller: Some(ToolCaller::Agent {
                    session_id: session.into(),
                    user_id: None,
                    project_id: "not-a-project".into(),
                    agent_run_id: None,
                }),
                ..ToolContext::default()
            },
        ] {
            assert_eq!(
                ToolScope::of(&refused).err(),
                Some(json!({"success":false,"error":UNVERIFIED}))
            );
        }
    }
}
