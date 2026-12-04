//! The daemon's start: which form it takes, the order it runs in, and the startup-progress state
//! it reports.
//!
//! # Start order
//!
//! A hub or standalone bootstrap takes the PID singleton in `RuntimeState::prepare` and then
//! makes one call, [`sequence::before_bind`]. A node keeps its own preparation.
//!
//! The no-worker form runs, in order:
//! 1. The hub step ([`hub`]): connect with the startup retry delays; verify first when the hub
//!    is already at or past this build's schema, then apply and verify; assert the runtime role;
//!    then upsert the personal project, upsert the machine row under the sole user, adopt the
//!    local API key and create the system session. It records `PostgreSQL hub initialized` on
//!    the row.
//! 2. The configuration read and the datastore readiness check ([`readiness`]).
//! 3. The content phase, an ordered list of native steps.
//! 4. The family start hooks (`family_start::prepare`), which read the initial config epoch
//!    before any hook runs.
//! 5. [`progress::StartupProgress::finish`], then bind.
//! 6. The lease lifetime with no backend child: the services run, the lease heartbeats, no
//!    worker is spawned and nothing is forwarded to the backend target.
//!
//! The worker form runs, in order:
//! 1. Under the Rust runner mode only, the configuration read and the readiness check. The
//!    Python mode reads no configuration and probes nothing.
//! 2. The family start hooks.
//! 3. Bind. Under the Rust runner mode the startup-progress row answers natively while the
//!    worker starts; every other proxied row answers 503 starting until the backend is healthy.
//! 4. The supervisor's lifetime: the lease, the services, then the worker spawn and its
//!    initialize phases, whose storage phase applies, verifies and writes identity.
//!
//! Under the Rust runner mode either form first publishes the break-glass credential
//! (`gobby_core::break_glass`), before every step above; a start that cannot write it is a sticky
//! refusal. The Python mode writes none: its worker writes its own.
//!
//! Next, also under the Rust runner mode only, either form creates the capability signing key
//! (`gobby_core::capability_signing_key`) when the home has none. A key that cannot be created or
//! read is a warning, and agent tokens are refused until it can be read.
//!
//! In either form a decided refusal from `before_bind` is published before any listener serves,
//! and only a full restart retries it.
//!
//! # Steps that later work inserts
//!
//! The startup predecessor gate is not one of them: it runs in the supervisor's lifetime, on the
//! held lease's own session after its entry heartbeat and before services are admitted, and in
//! the Rust worker form the read-only schema verify runs before the readiness check.
//!
//! Each later step takes its place without moving the steps above:
//! - the other pre-spawn steps run after the readiness check, and in the worker form before each
//!   spawn in the supervisor;
//! - the content phase, empty today, gains the native bundled template sync, the native import
//!   of landed definition files and the project skill folder sync, in that order.
//!
//! # Slow work in a start hook
//!
//! A family start hook that has slow work runs that work on its own task. `family_start::prepare`
//! awaits each `start` hook in order, and serve binds only after `prepare` returns. In the
//! no-worker form [`progress::StartupProgress::finish`] also runs after `prepare` and before
//! bind. In the worker form bind comes first and `finish` runs at the end of the worker's
//! initialize phases. A task a hook spawns is not joined before bind or `finish`, so work that
//! must precede admission belongs in the hook's own awaited body, not in the task it spawns.

pub mod family;
pub mod gate;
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

/// The compiled start form, the worker form. No configuration or environment value changes it.
pub const START_FORM: StartForm = StartForm::Worker;
