//! The daemon's start: which form it takes and the startup-progress state it reports.
//!
//! A family start hook that has slow work runs that work on its own task. `family_start::prepare`
//! awaits each `start` hook in order, and serve binds only after `prepare` and
//! [`progress::StartupProgress::finish`] return. A task a hook spawns is not joined before
//! `finish` or bind, so work that must precede admission belongs in the hook's own awaited body,
//! not in the task it spawns.

pub mod family;
pub mod hub;
pub mod progress;
pub mod readiness;
pub mod sequence;

/// How `gdaemon serve` starts the daemon's runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartForm {
    /// The supervisor starts the worker process and initializes it phase by phase.
    Worker,
    /// The daemon runs readiness and the hub step itself and starts no worker.
    NoWorker,
}

/// The compiled start form. Flipped only by a reviewed cutover commit, never by configuration.
pub const START_FORM: StartForm = StartForm::Worker;
