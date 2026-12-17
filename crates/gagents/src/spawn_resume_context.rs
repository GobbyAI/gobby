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
    previous: Option<&ResumePreviousRun<'a>>,
) -> ResumeContext<'a> {
    let inherited_task = previous
        .filter(|run| run.task_actionable)
        .and_then(|run| present(run.task_id));
    let recorded_claim = previous
        .and_then(|run| run.resume_metadata)
        .and_then(|metadata| metadata.get("claim"))
        .is_none_or(truthy);
    ResumeContext {
        task_id: present(request.task_id).or(inherited_task),
        claim: request.claim && recorded_claim,
        checkout: resume_checkout(request, previous),
    }
}

fn resume_checkout<'a>(
    request: &ResumeRequest<'a>,
    previous: Option<&ResumePreviousRun<'a>>,
) -> ResumeCheckout<'a> {
    let implicit = matches!(request.checkout_mode, None | Some("none"))
        && present(request.worktree_id).is_none()
        && present(request.clone_id).is_none();
    if request.route == ResumeRoute::Remote || !implicit {
        return ResumeCheckout::Unchanged;
    }
    if request.project_path_explicit && present(request.project_path).is_some() {
        return ResumeCheckout::ExplicitProjectPath;
    }
    let worktree_id = previous.and_then(|run| present(run.worktree_id));
    let clone_id = previous.and_then(|run| present(run.clone_id));
    if worktree_id.is_none() && clone_id.is_none() {
        return ResumeCheckout::WorkspaceFallback;
    }
    ResumeCheckout::Saved {
        worktree_id,
        clone_id,
    }
}

/// Python truthiness for an optional string: empty counts as absent.
fn present(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// Python truthiness for a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}
