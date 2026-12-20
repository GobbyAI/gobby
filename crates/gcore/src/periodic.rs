//! The native periodic step seam the daemon's driver and its family crates share.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use tokio::sync::watch;

use crate::family::{ConfigEpoch, FamilyContext};
use crate::write_fence::WriteFence;

/// What one native step run reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeOutcome {
    pub ok: bool,
    pub error: Option<String>,
    /// The step's explicit delay before its group's next start, counted from the iteration's
    /// finish. `None` leaves the group's cadence alone.
    pub next_delay: Option<Duration>,
    /// The number of items processed, when the step reports a count.
    pub count: Option<u64>,
}

/// The stop signal a native step run receives. It fires at drain and at lease loss, before
/// the driver's bounded join, so a step that owns a child process can kill and reap it.
#[derive(Debug, Clone)]
pub struct NativeStop(pub watch::Receiver<bool>);

impl NativeStop {
    /// Resolves once the driver asks the step to stop, or once the driver is gone.
    pub async fn stopped(&mut self) {
        let _ = self.0.wait_for(|stop| *stop).await;
    }
}

/// One run of a native step.
pub type NativeFuture = Pin<Box<dyn Future<Output = NativeOutcome> + Send>>;

/// The configuration epoch and UTC anchor the driver captures once per attempt and hands
/// to every native step of that attempt.
#[derive(Clone, Debug, PartialEq)]
pub struct AttemptContext {
    pub epoch: ConfigEpoch,
    pub utc_anchor: SystemTime,
}

/// A Rust step the driver runs as its own task, timed by the driver.
pub trait NativeStep: Send + Sync {
    fn run(&self, stop: NativeStop) -> NativeFuture;

    /// Run one attempt's step with the attempt's shared capture, when the lease captures
    /// one. A step outside every shared-capture cohort may ignore it.
    fn run_attempt(&self, stop: NativeStop, _context: Option<&AttemptContext>) -> NativeFuture {
        self.run(stop)
    }
}

/// What a lease gives each native step's constructor. It carries the lease's database URL,
/// so it has no `Debug`: a constructor reads the URL and never reports it.
pub struct NativeContext<'a> {
    /// The daemon's own database URL.
    pub database_url: &'a str,
    /// The daemon's home.
    pub home: &'a Path,
    /// The lease lifetime's write fence, which the step's writes run under.
    pub fence: Option<&'a WriteFence>,
    /// The daemon's family context: the configuration epoch and typed service lookup.
    /// `None` when the lease was built without one.
    pub family: Option<&'a FamilyContext>,
    /// The families the lease runs Native, the same set that gates which family steps bind.
    /// `None` when the lease supplied none.
    pub native_families: Option<&'a BTreeSet<&'static str>>,
    /// The wall clock the step's attempts anchor to. `None` when the lease supplied none.
    pub clock: Option<fn() -> SystemTime>,
}
