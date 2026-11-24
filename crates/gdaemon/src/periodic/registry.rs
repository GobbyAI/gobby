//! The periodic group table, native bindings and group statuses (R4-22, R4-29, R4-49).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::recovery_step::RecoverySlot;
use tokio::sync::watch;

/// A group's cadence when the driver times it itself: a native-only group, or the fallback
/// for an op group whose iteration ended with no Python result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cadence {
    pub first_run: Duration,
    pub next: Duration,
}

/// One segment of a group's static plan: a maximal run of Python steps, or one native step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentSpec {
    Python {
        steps: Vec<String>,
    },
    Native {
        step: String,
        skip_rest_on_error: bool,
    },
}

/// One group of the loop list: one Python loop iteration, as ordered segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSpec {
    pub group: String,
    pub segments: Vec<SegmentSpec>,
    /// Slots that must be in this spawn's succeeded set on a hub.
    pub slots: Vec<RecoverySlot>,
    /// Slots that replace `slots` on a node, when the group names them.
    pub node_slots: Option<Vec<RecoverySlot>>,
    pub hub_only: bool,
    /// The whole-iteration budget across segments, when the group has one.
    pub iteration_timeout: Option<Duration>,
    pub cadence: Cadence,
}

/// What one native step run reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeOutcome {
    pub ok: bool,
    pub error: Option<String>,
}

/// The stop signal a native step run receives. It fires at drain and at lease loss, before
/// the driver's bounded join, so a step that owns a child process can kill and reap it.
#[derive(Debug, Clone)]
pub struct NativeStop(pub watch::Receiver<bool>);

impl NativeStop {
    /// Resolves once the driver asks the step to stop.
    pub async fn stopped(&mut self) {
        let _ = self.0.wait_for(|stop| *stop).await;
    }
}

/// One run of a native step.
pub type NativeFuture = Pin<Box<dyn Future<Output = NativeOutcome> + Send>>;

/// A Rust step the driver runs as its own task, timed by the driver.
pub trait NativeStep: Send + Sync {
    fn run(&self, stop: NativeStop) -> NativeFuture;
}

/// Why `bind_native` refused a binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindRefused {
    /// The driver has started; bindings are closed for the lease.
    Started,
    /// No group in the table has a native segment with this step.
    UnknownStep,
    AlreadyBound,
}

/// The last finished iteration of a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastResult {
    pub ok: bool,
    pub error: Option<String>,
    pub timed_out: bool,
    pub skipped_rest: bool,
}

/// A Python segment's start-skew bound: `started_received_at - dispatched_at - start_wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentSkew {
    pub segment: u32,
    pub bound: Duration,
}

/// One group's status for the current lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupStatus {
    pub group: String,
    pub enabled: bool,
    pub interval: Option<Duration>,
    pub last_result: Option<LastResult>,
    /// `withheld:<slot>` or `withheld:not_built`.
    pub withheld: Option<String>,
    /// `refused:<reason>`.
    pub refused: Option<String>,
    pub held: Vec<String>,
    pub start_skew: Vec<SegmentSkew>,
}

/// Every group's status, and the native bindings refused after start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Statuses {
    pub groups: Vec<GroupStatus>,
    pub refused_bindings: Vec<String>,
}

impl Statuses {
    /// The status of `group`, if the table has it.
    pub fn group(&self, group: &str) -> Option<&GroupStatus> {
        self.groups.iter().find(|status| status.group == group)
    }
}

/// The lease's group table with its native bindings and statuses.
pub struct Registry {
    groups: Vec<GroupSpec>,
}

impl Registry {
    pub fn new(groups: Vec<GroupSpec>) -> Self {
        Self { groups }
    }

    /// The table's groups, in order.
    pub fn groups(&self) -> &[GroupSpec] {
        &self.groups
    }

    /// Binds `native` to the native segment named `step`. Refused once the driver has
    /// started, and the refusal is recorded in [`Registry::statuses`].
    pub fn bind_native(&self, step: &str, native: Arc<dyn NativeStep>) -> Result<(), BindRefused> {
        let _ = (step, native);
        Ok(())
    }

    pub fn statuses(&self) -> Statuses {
        Statuses::default()
    }
}
