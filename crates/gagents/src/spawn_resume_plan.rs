//! Compose a resumed seat's launch from the facts [`crate::spawn_resume_facts`] reads.
//!
//! The caller runs each step where Python does: [`admit_resume`] after reading
//! the target, [`resume_seat_context`] after reading the seat, and
//! [`resume_seat_placement`] only when it plans a resumed seat's placement.
//! Every function is pure; the caller re-authorizes what it returns.

use std::collections::HashMap;

use serde_json::Value;
use uuid::Uuid;

use crate::spawn_resume_admission::{
    ResumeDefinition, ResumeLaunchDefaults, ResumeRefusal, ResumeTarget, admit_resume_target,
    resume_launch_defaults,
};
use crate::spawn_resume_context::{
    ResumeCheckout, ResumeContext, ResumePreviousRun, ResumeRequest, resolve_resume_context,
};
use crate::spawn_resume_facts::{ResumeSeatFacts, ResumeTargetFacts};
use crate::spawn_resume_placement::{
    ResumePlacementPane, ResumePlacementPlan, ResumePlacementRefusal, ResumePlacementRun,
    ResumePlacementTab, ResumePlacementWorkspace, plan_resume_placement,
};

/// The spawn request's admission inputs.
pub struct ResumeAdmissionRequest<'a> {
    pub project_id: Option<Uuid>,
    /// The concrete requested provider, if any.
    pub provider: Option<&'a str>,
    pub destination: Option<ResumeDefinition<'a>>,
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResumeAdmission<'a> {
    pub provider_thread: &'a str,
    pub defaults: ResumeLaunchDefaults<'a>,
}

/// Admit the stored target and choose its launch defaults.
/// `target` is `None` when the reference resolved to no stored session.
pub fn admit_resume<'a>(
    target: Option<&'a ResumeTargetFacts>,
    request: &ResumeAdmissionRequest<'a>,
) -> Result<ResumeAdmission<'a>, ResumeRefusal> {
    let destination_name = request
        .destination
        .as_ref()
        .map_or("default", |definition| definition.name);
    // Python's `stored or "default"` keeps a truthy non-string, which equals no
    // definition name. Admission compares strings, so the composer refuses it
    // after admission's other checks, where that comparison sits.
    let (stored_definition, unmatched_definition) =
        match target.and_then(|target| target.stored_definition.as_ref()) {
            Some(Value::String(name)) => (Some(name.as_str()), false),
            Some(value) if truthy(value) => (Some(destination_name), true),
            _ => (None, false),
        };
    let session_id = target.map(|target| target.session_id.to_string());
    let observed = target
        .zip(session_id.as_deref())
        .map(|(target, session_id)| ResumeTarget {
            session_id,
            project_id: target.project_id,
            provider: &target.provider,
            session_status: target.session_status.as_deref().unwrap_or(""),
            provider_thread: Some(&target.provider_thread),
            stored_definition,
            live_pane: target.live_pane,
            linked_run_status: target.linked_run_status.as_deref(),
        });
    let destination = request
        .destination
        .as_ref()
        .map(|definition| ResumeDefinition {
            name: definition.name,
            enabled: definition.enabled,
            accepts_retype: definition.accepts_retype,
        });
    admit_resume_target(
        request.project_id,
        observed.as_ref(),
        request.provider,
        destination,
    )?;
    let can_retype = request
        .destination
        .as_ref()
        .is_some_and(|definition| definition.enabled && definition.accepts_retype);
    if unmatched_definition && !can_retype {
        return Err(ResumeRefusal::DefinitionMismatch);
    }
    // Admission refuses a missing target first, so this branch is not reached.
    let Some(target) = target else {
        return Err(ResumeRefusal::MissingTarget);
    };
    Ok(ResumeAdmission {
        // Admission accepted the stored thread unchanged.
        provider_thread: &target.provider_thread,
        defaults: resume_launch_defaults(
            &target.provider,
            target.model.as_deref(),
            target.reasoning_effort.as_deref(),
            request.model,
            request.reasoning_effort,
        ),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResumeSeatContext<'a> {
    pub context: ResumeContext<'a>,
    /// The stored workspace path for a workspace fallback. The caller checks it
    /// is a directory before launching there with checkout mode none, and
    /// escapes it in any output.
    pub workspace_path: Option<&'a str>,
}

/// Resolve the task, claim and checkout the admitted seat inherits.
pub fn resume_seat_context<'a>(
    target: &'a ResumeTargetFacts,
    seat: &'a ResumeSeatFacts,
    request: &ResumeRequest<'a>,
) -> ResumeSeatContext<'a> {
    let previous = latest_run(seat).map(|run| ResumePreviousRun {
        task_id: seat.task_id.as_deref(),
        task_actionable: seat.task_actionable,
        worktree_id: seat.worktree_id.as_deref(),
        clone_id: seat.clone_id.as_deref(),
        resume_metadata: run.metadata.as_ref().and_then(Value::as_object),
    });
    let context = resolve_resume_context(request, previous.as_ref());
    let workspace_path = match context.checkout {
        ResumeCheckout::WorkspaceFallback => target
            .workspace_path
            .as_deref()
            .filter(|path| !path.is_empty()),
        _ => None,
    };
    ResumeSeatContext {
        context,
        workspace_path,
    }
}

/// Plan the admitted seat's placement from its recorded run history.
pub fn resume_seat_placement(
    seat: &ResumeSeatFacts,
) -> Result<ResumePlacementPlan<'_>, ResumePlacementRefusal> {
    let runs: HashMap<&str, ResumePlacementRun<'_>> = seat
        .runs
        .iter()
        .map(|run| {
            (
                run.id.as_str(),
                ResumePlacementRun {
                    agent_name: run.agent_name.as_deref(),
                    metadata: run.metadata.as_ref(),
                },
            )
        })
        .collect();
    let own_pane = seat.own_pane.as_ref().map(|pane| ResumePlacementPane {
        id: &pane.id,
        tab_id: &pane.tab_id,
        label: pane.label.as_deref(),
    });
    let tabs: Vec<ResumePlacementTab<'_>> = seat
        .workspace
        .iter()
        .flat_map(|workspace| &workspace.tabs)
        .map(|tab| ResumePlacementTab {
            id: &tab.id,
            title: tab.title.as_deref(),
        })
        .collect();
    let panes: Vec<ResumePlacementPane<'_>> = seat
        .workspace
        .iter()
        .flat_map(|workspace| &workspace.panes)
        .map(|pane| ResumePlacementPane {
            id: &pane.id,
            tab_id: &pane.tab_id,
            label: pane.label.as_deref(),
        })
        .collect();
    let workspaces: Vec<ResumePlacementWorkspace<'_>> = seat
        .workspace
        .iter()
        .map(|workspace| ResumePlacementWorkspace {
            id: &workspace.id,
            tabs: &tabs,
            panes: &panes,
        })
        .collect();
    let plan = plan_resume_placement(
        seat.latest_run_id.as_deref(),
        &runs,
        own_pane.as_ref(),
        &workspaces,
    )?;
    // Re-borrow the selected tab id from the seat facts the plan was read from.
    let empty_tab_id = plan.empty_tab_id.and_then(|id| {
        seat.workspace
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .find(|tab| tab.id == id)
            .map(|tab| tab.id.as_str())
    });
    Ok(ResumePlacementPlan {
        placement: plan.placement,
        empty_tab_id,
    })
}

fn latest_run(seat: &ResumeSeatFacts) -> Option<&crate::spawn_resume_facts::ResumeSeatRun> {
    let latest = seat.latest_run_id.as_deref()?;
    seat.runs.iter().find(|run| run.id == latest)
}

/// Python truthiness for a JSON value.
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}
