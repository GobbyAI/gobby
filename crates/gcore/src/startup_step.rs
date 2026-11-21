//! The typed way a family's start hook records a startup step.
//!
//! Names are `&'static str`, so a runtime string (an error's Display, a path) cannot be passed
//! here. A family's detail belongs in its own log line, never in a recorded step.

/// What happened to a recorded step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    Completed,
    Scheduled,
    Failed,
}

impl StepOutcome {
    /// The outcome text the recorder receives.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Scheduled => "scheduled",
            Self::Failed => "failed",
        }
    }
}

/// Records that `family` reached `step` with `outcome`.
#[cfg(feature = "route-family")]
pub fn record(
    recorder: &dyn crate::family::StartupRecorder,
    family: &'static str,
    step: &'static str,
    outcome: StepOutcome,
) {
    recorder.record_step(family, step, outcome.as_str());
}

#[cfg(all(test, feature = "route-family"))]
mod tests;
