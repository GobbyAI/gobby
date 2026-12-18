//! Resolve a resume inside one transaction, in Python's order.
//!
//! [`resolve_resume`] reads the target, admits it, and only then reads the
//! admitted seat. It writes nothing and claims nothing. The caller resolves the
//! provider and project before calling, and plans placement with
//! [`crate::spawn_resume_plan::resume_seat_placement`] where Python does.

use std::{error::Error, fmt};

use gobby_core::postgres_pool::Transaction;
use gobby_sessions::refs::SessionReference;

use crate::spawn_resume_admission::{ResumeLaunchDefaults, ResumeRefusal, resume_launch_defaults};
use crate::spawn_resume_context::ResumeRequest;
use crate::spawn_resume_facts::{
    ResumeFactReadError, ResumeSeatFacts, ResumeTargetFacts, ResumeTargetLookup, read_resume_seat,
    read_resume_target,
};
use crate::spawn_resume_plan::{
    ResumeAdmissionRequest, ResumeSeatContext, admit_resume, resume_seat_context,
};

/// An admitted resume's stored facts.
#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedResume {
    pub target: Box<ResumeTargetFacts>,
    pub seat: ResumeSeatFacts,
}

impl ResolvedResume {
    /// The admitted seat's provider, model and reasoning effort.
    pub fn launch_defaults<'a>(
        &'a self,
        request: &ResumeAdmissionRequest<'a>,
    ) -> ResumeLaunchDefaults<'a> {
        resume_launch_defaults(
            &self.target.provider,
            self.target.model.as_deref(),
            self.target.reasoning_effort.as_deref(),
            request.model,
            request.reasoning_effort,
        )
    }

    /// The task, claim and checkout the admitted seat inherits.
    pub fn seat_context<'a>(&'a self, request: &ResumeRequest<'a>) -> ResumeSeatContext<'a> {
        resume_seat_context(&self.target, &self.seat, request)
    }
}

#[derive(Debug)]
pub enum ResumeResolveError {
    /// Admission refused. `reference` keeps a reference that named no single session.
    Refused {
        refusal: ResumeRefusal,
        reference: Option<SessionReference>,
    },
    Read(ResumeFactReadError),
}

impl fmt::Display for ResumeResolveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { refusal, .. } => write!(formatter, "resume refused: {refusal:?}"),
            Self::Read(error) => error.fmt(formatter),
        }
    }
}

impl Error for ResumeResolveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Refused { .. } => None,
            Self::Read(error) => Some(error),
        }
    }
}

/// Resolve `reference` in the request's project, admit it, then read its seat.
/// `host_epoch` is the running host's epoch, when known.
pub async fn resolve_resume(
    tx: &Transaction<'_>,
    reference: &str,
    host_epoch: Option<&str>,
    request: &ResumeAdmissionRequest<'_>,
) -> Result<ResolvedResume, ResumeResolveError> {
    // Python refuses a missing project before it resolves the reference.
    let Some(project_id) = request.project_id else {
        return Err(no_target(request, None));
    };
    let target = match read_resume_target(tx, reference, project_id, host_epoch)
        .await
        .map_err(ResumeResolveError::Read)?
    {
        ResumeTargetLookup::Found(target) => target,
        ResumeTargetLookup::Unresolved(reference) => {
            return Err(no_target(request, Some(reference)));
        }
        ResumeTargetLookup::Missing => return Err(no_target(request, None)),
    };
    admit_resume(Some(&target), request).map_err(|refusal| ResumeResolveError::Refused {
        refusal,
        reference: None,
    })?;
    let seat = read_resume_seat(tx, target.agent_run_id)
        .await
        .map_err(ResumeResolveError::Read)?;
    Ok(ResolvedResume { target, seat })
}

/// Admission's refusal for a request with no stored target.
fn no_target(
    request: &ResumeAdmissionRequest<'_>,
    reference: Option<SessionReference>,
) -> ResumeResolveError {
    ResumeResolveError::Refused {
        refusal: admit_resume(None, request)
            .err()
            .unwrap_or(ResumeRefusal::MissingTarget),
        reference,
    }
}
