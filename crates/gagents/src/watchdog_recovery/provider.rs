//! Dormant provider-specific recovery for the transcript watchdog.

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_sessions::tail_cursor::WatchdogSnapshot;

use super::Applied;
use crate::host::ComposerActivity;
use crate::runs::RunStatus;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderAction {
    RepromptCapacity,
    FailCapacity,
    FailCapacityDelivery,
    BlockInteractiveCapacity,
    InterruptReasoning { settle: Duration },
    Complete,
    FailQuota,
    FailProvider,
}

#[derive(Clone, Copy)]
pub enum Seat {
    Spawned { status: RunStatus },
    Interactive,
}

#[derive(Clone, Copy)]
pub struct ProviderObservation<'a> {
    pub seat: Seat,
    pub source: &'a str,
    pub transcript: &'a Path,
    pub snapshot: Option<&'a WatchdogSnapshot>,
    pub pane_capacity: bool,
    pub pane_active: bool,
    pub parked: bool,
    pub focused: bool,
    pub live_turn: bool,
    pub composer: Option<&'a ComposerActivity>,
    pub stale: bool,
    pub work_finished: bool,
    pub now: DateTime<Utc>,
    pub attempt_not_before: DateTime<Utc>,
    pub max_reprompt_attempts: usize,
    pub reasoning_settle: Option<Duration>,
}

#[derive(Default)]
pub struct ProviderRecovery;

impl ProviderRecovery {
    pub async fn recover(
        &mut self,
        _observed: ProviderObservation<'_>,
        _apply: impl AsyncFnMut(ProviderAction) -> Applied,
    ) -> Option<ProviderAction> {
        None
    }
}
