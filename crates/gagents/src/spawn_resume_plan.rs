//! Compose a resumed seat's launch from the facts [`crate::spawn_resume_facts`] reads.
//!
//! The caller runs each step where Python does: [`admit_resume`] after reading
//! the target, [`resume_seat_context`] after reading the seat, and
//! [`resume_seat_placement`] only when it plans a resumed seat's placement.
//! Every function is pure; the caller re-authorizes what it returns.

use uuid::Uuid;

use crate::spawn_resume_admission::{ResumeDefinition, ResumeLaunchDefaults, ResumeRefusal};
use crate::spawn_resume_context::{ResumeContext, ResumeRequest};
use crate::spawn_resume_facts::{ResumeSeatFacts, ResumeTargetFacts};
use crate::spawn_resume_placement::{ResumePlacementPlan, ResumePlacementRefusal};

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
    _target: Option<&'a ResumeTargetFacts>,
    _request: &ResumeAdmissionRequest<'a>,
) -> Result<ResumeAdmission<'a>, ResumeRefusal> {
    Err(ResumeRefusal::MissingContext)
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResumeSeatContext<'a> {
    pub context: ResumeContext<'a>,
    /// The stored workspace path for a workspace fallback. The caller checks it
    /// is a directory inside the admitted project before launching there with
    /// checkout mode none.
    pub workspace_path: Option<&'a str>,
}

/// Resolve the task, claim and checkout the admitted seat inherits.
pub fn resume_seat_context<'a>(
    _target: &'a ResumeTargetFacts,
    _seat: &'a ResumeSeatFacts,
    request: &ResumeRequest<'a>,
) -> ResumeSeatContext<'a> {
    ResumeSeatContext {
        context: ResumeContext {
            task_id: request.task_id,
            claim: request.claim,
            checkout: crate::spawn_resume_context::ResumeCheckout::Unchanged,
        },
        workspace_path: None,
    }
}

/// Plan the admitted seat's placement from its recorded run history.
pub fn resume_seat_placement(
    _seat: &ResumeSeatFacts,
) -> Result<ResumePlacementPlan<'_>, ResumePlacementRefusal> {
    Ok(ResumePlacementPlan {
        placement: None,
        empty_tab_id: None,
    })
}
