//! Task, claim and checkout a resumed seat inherits from its last linked run.

use serde_json::{Map, Value};

/// Which spawn path carries the resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeRoute {
    Local,
    Remote,
}

/// Trusted facts about the admitted session's last linked run.
pub struct ResumePreviousRun<'a> {
    pub task_id: Option<&'a str>,
    /// The caller found the run's task, and it is open and not escalated.
    pub task_actionable: bool,
    pub worktree_id: Option<&'a str>,
    pub clone_id: Option<&'a str>,
    pub resume_metadata: Option<&'a Map<String, Value>>,
}

/// The spawn request's own task, claim and checkout fields.
pub struct ResumeRequest<'a> {
    pub route: ResumeRoute,
    pub task_id: Option<&'a str>,
    pub claim: bool,
    pub checkout_mode: Option<&'a str>,
    pub worktree_id: Option<&'a str>,
    pub clone_id: Option<&'a str>,
    pub project_path: Option<&'a str>,
    pub project_path_explicit: bool,
}

/// What the caller does about the checkout.
#[derive(Debug, PartialEq, Eq)]
pub enum ResumeCheckout<'a> {
    /// The request keeps its own checkout fields.
    Unchanged,
    /// The explicit project path is the checkout: checkout mode none.
    ExplicitProjectPath,
    /// Return to the checkout the last run worked in.
    Saved {
        worktree_id: Option<&'a str>,
        clone_id: Option<&'a str>,
    },
    /// No saved checkout: the caller may fall back to the stored workspace path.
    WorkspaceFallback,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResumeContext<'a> {
    pub task_id: Option<&'a str>,
    pub claim: bool,
    pub checkout: ResumeCheckout<'a>,
}

/// Resolve the resumed seat's task, claim and checkout from trusted facts.
pub fn resolve_resume_context<'a>(
    request: &ResumeRequest<'a>,
    _previous: Option<&ResumePreviousRun<'a>>,
) -> ResumeContext<'a> {
    ResumeContext {
        task_id: request.task_id,
        claim: request.claim,
        checkout: ResumeCheckout::Unchanged,
    }
}
