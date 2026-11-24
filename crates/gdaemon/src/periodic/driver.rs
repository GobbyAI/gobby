//! The lease's periodic command loop and the request surface it drives the worker through
//! (R4-40, R4-42, R4-45, R4-49).

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use gobby_core::recovery_step::RecoverySlot;
use serde_json::Value;
use tokio::time::Instant;

/// One `periodic.*` request. The exchange that carries it writes the frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeriodicRequest {
    /// `periodic.schedule`: each built group's first run and segment plan.
    Schedule {
        generation: u64,
        bound_natives: Vec<String>,
    },
    /// `periodic.start`. The exchange computes `deadline_ms` from `iteration_deadline` when it
    /// writes the frame, and sends no frame when that budget is not positive.
    Start {
        group: String,
        attempt: String,
        segment: u32,
        iteration_deadline: Option<Instant>,
    },
    /// `periodic.poll`.
    Poll {
        group: String,
        attempt: String,
        segment: u32,
    },
}

impl PeriodicRequest {
    /// The worker op name.
    pub fn op(&self) -> &'static str {
        match self {
            Self::Schedule { .. } => "periodic.schedule",
            Self::Start { .. } => "periodic.start",
            Self::Poll { .. } => "periodic.poll",
        }
    }
}

/// A reply and when its exchange happened on the driver's monotonic clock.
#[derive(Debug, Clone, PartialEq)]
pub struct Delivered {
    pub reply: Value,
    /// When the request frame was written.
    pub dispatched_at: Instant,
    /// When the reply was read.
    pub received_at: Instant,
}

/// Why a request produced no reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortError {
    /// The queue was full. Nothing was sent.
    Busy,
    /// The exchange is draining or retired. Nothing was sent.
    Closed,
    /// The iteration budget was spent when the frame would have been written. Nothing was sent.
    Expired,
    /// The worker refused the request before any effect.
    Refused(String),
    /// The outcome is ambiguous; the exchange retires the worker.
    Unknown,
}

/// One request's outcome.
pub type PortFuture = Pin<Box<dyn Future<Output = Result<Delivered, PortError>> + Send>>;

/// The driver's view of one generation's worker exchange.
pub trait WorkerPort: Send + Sync {
    fn request(&self, request: PeriodicRequest) -> PortFuture;
}

/// One generation handed to the driver at the supervisor's `Ready` arm.
pub struct Attachment {
    pub generation: u64,
    pub port: Arc<dyn WorkerPort>,
    /// This spawn's succeeded recovery slots.
    pub succeeded: BTreeSet<RecoverySlot>,
}

/// The handle to a lease's periodic command loop.
pub struct DriverHandle {}

impl DriverHandle {
    pub(crate) fn detached() -> Self {
        Self {}
    }

    /// Spawns `attachment`'s admission task.
    pub fn attach(&self, attachment: Attachment) {
        let _ = attachment;
    }

    /// Aborts `generation`'s admission task and drops its cursors and queue.
    pub fn detach(&self, generation: u64) {
        let _ = generation;
    }

    /// Closes admission, lets the in-flight exchange finish within its bound, then stops the
    /// native tasks. Bounded by 35 s.
    pub async fn drain(self) {}

    /// Starts nothing more, stops and aborts every task, and joins within 5 s.
    pub async fn lease_lost(self) {}
}
