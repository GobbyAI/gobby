//! Caller-facing driver declarations; no driver implementation or route activation.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use uuid::Uuid;

use super::pass::{Outcome, PassDriver};
use super::receipt_effects::StagedEffects;
use super::tool_class::ToolClassPolicy;
use super::{FactReads, TemplateRefusal};
use crate::condition::helpers::sessions::HelperQueries;
use crate::condition::rule_queries::TaskQueries;
use crate::event::{HookEvent, HookResponse};

/// Verified caller scope, never derived from event metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassProject {
    GlobalOnly,
    Project(Uuid),
}

/// The admission owner supplies an idempotent release handle and retains finalization ownership.
pub trait AdmissionRelease: Send + Sync {
    fn release(&mut self);
}

/// The session row a delivery was admitted for, in the row's own project. Its admission owner
/// builds it from the verified row; event data and metadata never supply it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionBinding {
    pub session_id: Uuid,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub source: String,
    pub external_id: String,
    /// Whether the delivery's verified agent, if any, is this row's own: same session, project
    /// and machine, and the same run when it names one. Only the door's rule driver sets it true.
    pub agent_matches: bool,
}

pub struct DriverInput<'a> {
    pub event: &'a mut HookEvent,
    /// Trusted caller capability for rendering model context on this delivery.
    pub supports_model_context: bool,
    /// Verified internal session identity. Absence permits no session writes.
    pub session_id: Option<Uuid>,
    /// The admitted row behind `session_id`. Absent, a claim merge is refused.
    pub session_binding: Option<SessionBinding>,
    pub project: PassProject,
    /// Machine scope verified at admission, independent of the hook payload.
    pub checkout_origin: EpochScope,
    pub tool_classes: &'a ToolClassPolicy,
    pub deadline: Instant,
    pub admission: &'a mut dyn AdmissionRelease,
    /// The before-tool ownership reads of this delivery. Absent, neither ownership fact is
    /// computed.
    pub ownership: Option<DeliveryOwnership<'a>>,
    /// The session reads this delivery's condition helpers answer from. Absent, each session
    /// helper answers that its reader is unavailable.
    pub session_queries: Option<&'a mut (dyn HelperQueries + Send)>,
    /// The task reads this delivery's task helpers answer from, within the admitted project.
    /// Absent, each task helper answers that its reader is unavailable.
    pub task_queries: Option<&'a mut (dyn TaskQueries + Send)>,
}

/// Ownership reads the caller built for one delivery, only after the project's checkout row
/// admitted the path.
pub struct DeliveryOwnership<'a> {
    pub reads: &'a dyn FactReads,
    /// The admitted checkout: the row's root, or its registered overlay spelling. It is kept
    /// apart from the event's `metadata.project_path`.
    pub project_path: String,
}

/// Stop analysis reads and execution metadata from the admitted delivery owner.
#[derive(Clone, Copy)]
pub struct StopAnalysisHost<'a> {
    pub reads: &'a dyn FactReads,
    pub project_path: Option<&'a str>,
    pub execution_home: Option<&'a str>,
    pub boot_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverError {
    DeadlineExceeded,
    DefinitionsUnavailable,
    StopLoadFailure,
    InputUnavailable,
    SeamUnavailable,
    /// The session's agent names tools it may not call, and its activation has not stored them.
    /// The same call is answered once it has.
    AgentLimitsUnknown,
    /// The stored session no longer matches the admitted binding, or none was given.
    SessionBindingRefused,
    /// The sandbox refused a rule template. A tool decision is blocked with Python's text.
    TemplateRefused(TemplateRefusal),
}

impl DriverError {
    /// What a gateway answers and audits for a failed pass, as Python's `str(error)`
    /// (result_handling.py:183).
    pub fn text(&self) -> String {
        match self {
            Self::TemplateRefused(refusal) => refusal.0.clone(),
            other => format!("{other:?}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleResult {
    Allow,
    Block,
}

/// Rule-evaluation telemetry in the existing line schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleAuditRecord {
    pub rule_name: String,
    pub result: RuleResult,
    pub event: String,
    pub session_id: String,
    pub latency_ms: f64,
}

pub struct DriverOutcome {
    pub response: HookResponse,
    pub eager_changes: Map<String, Value>,
    pub staged_effects: StagedEffects,
    pub outcome: Outcome,
    pub audit_records: Vec<RuleAuditRecord>,
    /// The task id a claim observer saw this event (observers.py:256), for the persistence
    /// fence (hooks.py:849).
    pub observed_claim_task_id: Option<String>,
}

/// DR8's mutually exclusive per-event outcome counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeCounts {
    pub zero_match: u64,
    pub matched_allow: u64,
    pub mutating: u64,
    pub block: u64,
}

/// Aggregate counts keyed by the event's stable wire value.
pub type OutcomeSnapshot = BTreeMap<String, OutcomeCounts>;

/// The time one hook's blocking effects share (effect_deadline.py:6).
const BLOCKING_EFFECT_BUDGET: Duration = Duration::from_secs(20);

/// The end of one hook's shared blocking effect time (effect_deadline.py:9-22).
///
/// Command effects draw on it too (run_command_effects.py:126): whoever binds their host fills
/// `RunCommandScope::blocking_deadline` from [`Self::instant`].
///
/// The reserve (`hooks.blocking_call_reserve`) is the time kept free at the end of the hook's
/// deadline for its answer, so an effect that uses up its time still ends in an answer, never a
/// timed-out hook. Python declares the key and never reads it: this native difference is chosen,
/// not measured.
#[derive(Debug)]
pub struct BlockingBudget {
    end: Mutex<Instant>,
    reserve: Mutex<Duration>,
}

impl BlockingBudget {
    /// The budget of a hook whose handling starts at `now`, with nothing reserved.
    pub fn starting(now: Instant) -> Self {
        Self {
            end: Mutex::new(now + BLOCKING_EFFECT_BUDGET),
            reserve: Mutex::new(Duration::ZERO),
        }
    }

    /// Exclude time the hook spent on no effect.
    pub fn extend(&self, waited: Duration) {
        *self.end.lock().unwrap_or_else(PoisonError::into_inner) += waited;
    }

    /// Keep `reserve` free at the end of the hook's deadline, as the active config sets it.
    pub fn reserve(&self, reserve: Duration) {
        *self.reserve.lock().unwrap_or_else(PoisonError::into_inner) = reserve;
    }

    /// The instant every blocking effect of the hook stops at: the end of the shared time, and
    /// never later than the hook's own deadline less the reserve. A reserve that leaves nothing
    /// gives an instant already passed, so no effect starts.
    pub fn instant(&self, hook_deadline: Instant) -> Instant {
        let reserve = *self.reserve.lock().unwrap_or_else(PoisonError::into_inner);
        let usable = hook_deadline
            .checked_sub(reserve)
            .unwrap_or_else(Instant::now);
        (*self.end.lock().unwrap_or_else(PoisonError::into_inner)).min(usable)
    }
}

pub trait RuleDriver: Send + Sync {
    /// Run one pass. Implementations must discard staged updates and release their FIFO
    /// ownership on cancellation, including when the returned future is dropped.
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>>;

    /// Run one pass whose blocking effects share `budget` with the hook's other effects.
    ///
    /// A driver that wraps another must implement this and forward `budget`. The default drops
    /// it, and each effect of the wrapped pass then runs to the hook's deadline.
    fn evaluate_within<'a>(
        &'a self,
        input: DriverInput<'a>,
        _budget: Option<&'a BlockingBudget>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.evaluate(input)
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot;

    /// The compiled pass this driver evaluates, which a host reads to classify a call the way
    /// the pass would. A wrapper a host binds as its rule pass must forward it; the default has
    /// none.
    fn installed_pass(&self) -> Option<Arc<PassDriver>> {
        None
    }
}
