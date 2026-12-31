//! Adapter execution port: the door hands one admitted delivery to its CLI adapter.
//!
//! The binding owns the adapter work and everything behind it, the rule pass included
//! (Python's `adapter.handle_native(payload, hook_manager)`). The caller owns admission,
//! the adapter deadline and late finalization, so a binding never reports a timeout.

use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use gobby_core::admission::{AgentClaims, VerifiedSocketPeer};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_core::session_credential::SessionCredential;
use gobby_sessions::approval_policy::AdmittedWrite;
use gobby_workflows::engine::driver::AdmissionRelease;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::envelope::{AdapterDelivery, Envelope};

/// Process-local proof supplied by the native route owner. Ingress only carries it.
#[derive(Clone)]
pub struct InteractionAuthority(Arc<dyn std::any::Any + Send + Sync>);

impl InteractionAuthority {
    pub fn new<T: Send + Sync + 'static>(proof: T) -> Self {
        Self(Arc::new(proof))
    }

    pub fn proof<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }
}

/// Set by the Native HTTP gate only when the generation was Open at admission.
#[derive(Clone, Copy)]
pub enum OpenHookAdmission {
    Ungated,
    Generation(u64),
}

tokio::task_local! {
    pub(crate) static HTTP_OPEN_ADMISSION: Option<OpenHookAdmission>;
    pub(crate) static HTTP_HOOK_TIMING: HookTiming;
}

impl OpenHookAdmission {
    pub fn current() -> Option<Self> {
        HTTP_OPEN_ADMISSION
            .try_with(|admission| *admission)
            .ok()
            .flatten()
    }
}

/// Monotonic timing for the live HTTP hook worker. Off-request replays have no sample.
pub struct HookTiming {
    pub(crate) admission_started_at: Instant,
    pub(crate) same_session_wait_ms: u128,
    pub(crate) worker_entry_ms: u128,
}

impl HookTiming {
    /// Returns the session wait, worker entry and stage entry in milliseconds.
    /// Worker and stage entry are both relative to the start of the adapter budget.
    pub fn at(stage_started_at: Instant) -> Option<(u128, u128, u128)> {
        HTTP_HOOK_TIMING
            .try_with(|timing| {
                (
                    timing.same_session_wait_ms,
                    timing.worker_entry_ms,
                    stage_started_at
                        .saturating_duration_since(timing.admission_started_at)
                        .as_millis(),
                )
            })
            .ok()
    }
}

/// One admitted delivery, owned so its execution can outlive the request.
pub struct AdmittedDelivery {
    pub envelope: Envelope,
    /// The envelope id header admission accepted, before stripping.
    pub admitted_header: Option<String>,
    /// The validated live decision id; a live decision has no envelope header.
    pub live_decision_id: Option<String>,
    pub platform_session_id: Option<String>,
    /// The claims of the agent token the front door verified. `None` for every other
    /// caller, so nothing a header or the payload names stands in for them.
    pub verified_agent: Option<AgentClaims>,
    /// The machine of the API key the front door verified, for the session claim alone.
    /// `None` for every other caller, whose hook claims no session, as in Python
    /// (session_claim.py:46-52). The scope cannot stand in for it: it admits a caller
    /// without a key as the hub.
    pub key_machine: Option<String>,
    /// The agent-run header arrived with a value. Nothing verified it: it only skips the
    /// session claim, as Python's presence check does (session_claim.py:40), and never
    /// names a run.
    pub agent_run: bool,
    /// The hub runs this delivery from its inbox, and nobody waits for the answer. It vouches for no
    /// session, so its rules make no inline call.
    pub replayed: bool,
    /// The process behind the accepted socket, from the front door's kernel observation
    /// alone. `None` proves no caller. For a remote origin it is the process that forwarded
    /// the delivery, never the session's CLI.
    pub peer: Option<VerifiedSocketPeer>,
    /// The origin admission accepted. Every read the binding makes binds this machine,
    /// never a machine the payload names.
    pub scope: EpochScope,
    /// The hub machine id admission compared the envelope with, parsed. `None` when the
    /// hub's machine id file was missing, unreadable or not a UUID. Execution binds this
    /// one identity and never reads the file again.
    pub hub: Option<Uuid>,
    /// The caller's adapter deadline, which the rule pass must finish before.
    pub deadline: Instant,
    pub interaction_authority: Option<InteractionAuthority>,
    /// The session's admission, for the rule pass to give up before an external wait
    /// (Python's `release_session_admission_for_external_wait`). Releasing is idempotent,
    /// and the worker's end releases whatever is still held.
    pub admission: Box<dyn AdmissionRelease>,
}

impl fmt::Debug for AdmittedDelivery {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AdmittedDelivery")
            .field("envelope", &self.envelope)
            .field("admitted_header", &self.admitted_header)
            .field("live_decision_id", &self.live_decision_id)
            .field("platform_session_id", &self.platform_session_id)
            .field("verified_agent", &self.verified_agent)
            .field("key_machine", &self.key_machine)
            .field("agent_run", &self.agent_run)
            .field("replayed", &self.replayed)
            .field("peer", &self.peer.as_ref().map(|_| "verified"))
            .field("scope", &self.scope)
            .field("hub", &self.hub)
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

impl AdmittedDelivery {
    /// The adapter's view of this delivery.
    pub fn adapter_delivery(&self) -> AdapterDelivery<'_> {
        self.envelope.delivery(
            self.admitted_header.as_deref(),
            self.live_decision_id.as_deref(),
            self.platform_session_id.as_deref(),
        )
    }
}

/// The failures a binding reports, one per branch of Python's route around the adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AdapterExecutionError {
    /// No adapter execution service is bound. Fails closed: the caller answers a typed
    /// unavailable response and never treats it as an allow that skips the rule pass.
    Unavailable { message: String },
    /// `AgentRunIngressRetryableError`: 503 ingress backpressure,
    /// reason `agent_run_identity_pending`.
    AgentRunIdentityPending { reason: String },
    /// `DaemonNotReadyError`: 503 ingress backpressure, reason `daemon_not_ready`.
    DaemonNotReady { reason: String },
    /// `WorkflowEvaluationTimeout`: the rule pass ran out of time; 503 retry,
    /// retry kind `adapter_timeout`.
    EvaluationTimedOut { message: String },
    /// `ValueError`: the adapter refused the request; the CLI receives its exception response.
    InvalidRequest { message: String },
    /// Any other adapter failure; the CLI receives its exception response.
    Failed { message: String },
    /// The caller may not act for this session: 403 with `code` alone, and the claim is
    /// released.
    Forbidden { code: &'static str },
}

impl fmt::Display for AdapterExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable { message } => {
                write!(formatter, "adapter execution unavailable: {message}")
            }
            Self::AgentRunIdentityPending { reason } => {
                write!(formatter, "agent run identity pending: {reason}")
            }
            Self::DaemonNotReady { reason } => write!(formatter, "daemon not ready: {reason}"),
            Self::EvaluationTimedOut { message } => {
                write!(formatter, "rule evaluation timed out: {message}")
            }
            Self::InvalidRequest { message } => {
                write!(formatter, "invalid hook request: {message}")
            }
            Self::Failed { message } => write!(formatter, "hook execution failed: {message}"),
            Self::Forbidden { code } => write!(formatter, "hook delivery refused: {code}"),
        }
    }
}

impl std::error::Error for AdapterExecutionError {}

/// What one adapter run returns.
#[derive(Debug, Clone, PartialEq)]
pub struct AdapterOutcome {
    /// The CLI response the adapter produced.
    pub response: Map<String, Value>,
    /// True when the rule pass reached a verdict for this tool decision delivery: Python
    /// sets it once the hook manager has handled a matching decision event with a platform
    /// session (`hook_manager.py:759-760`). The door alone turns its absence into the
    /// `no_verdict` retry and its presence into the evaluated verdict header.
    pub evaluated: bool,
    /// The session credential minted for this delivery. It stays apart from `response`, so
    /// the stored envelope never holds it: the door adds it to the live answer only.
    pub credential: Option<SessionCredential>,
    /// The interactive hold this answer still waits on. While it is here, `response` is no
    /// final answer: the door neither sends nor stores it before the hold has answered.
    pub hold: Option<PendingHold>,
    /// One line for the person at the CLI. It stays apart from `response` as `credential`
    /// does: the door adds it to the live answer only, and no record or replay holds it.
    pub notice: Option<AnswerNotice>,
}

/// A line for the live answer's system message, and what follows once that answer is out.
pub trait LiveNotice: Send + Sync {
    fn line(&self) -> String;
    /// The door built the live answer. A notice whose answer is never sent hears nothing.
    fn sent(&self);
}

/// The notice an outcome carries. It prints nothing of its line, and two are equal when they
/// are the same notice.
#[derive(Clone)]
pub struct AnswerNotice(pub Arc<dyn LiveNotice>);

impl fmt::Debug for AnswerNotice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AnswerNotice")
    }
}

impl PartialEq for AnswerNotice {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// An interactive decision that may replace a translated answer (hooks.py:607-646). The door
/// runs it after the adapter has ended, outside the adapter deadline, while the envelope's
/// claim still renews.
pub trait AnswerHold: Send + Sync {
    /// The answer that replaces `response`, or `None` to keep it. An error is never an
    /// allow: the door releases the claim and answers a retry.
    fn hold<'a>(
        &'a self,
        response: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<Option<Map<String, Value>>, AdapterExecutionError>>;
}

/// The hold an outcome carries. The outcome brings the hold itself, so no binding can ask
/// for one that it cannot run. Two are equal when they are the same hold.
#[derive(Clone)]
pub struct PendingHold(pub Arc<dyn AnswerHold>);

impl fmt::Debug for PendingHold {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PendingHold")
    }
}

impl PartialEq for PendingHold {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// What the in-process chat runtime alone vouches for in one lifecycle delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleIdentity {
    pub session: Uuid,
    /// The chat's mode when the event fired.
    pub chat_mode: Option<String>,
}

/// What one web-chat lifecycle run returns.
pub struct LifecycleRun {
    pub outcome: AdapterOutcome,
    /// The pass's staged effects, handed back once.
    pub staged: Option<StagedEffects>,
    /// The rule pass's `HookResponse::plan_write`. It stays apart from the answer, so nothing
    /// stores it or sends it out.
    pub plan_write: Option<AdmittedWrite>,
}

/// Runs one admitted delivery through its CLI adapter and returns its outcome.
pub trait AdapterExecution: Send + Sync {
    fn execute(
        &self,
        delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>>;

    /// Runs one web-chat lifecycle delivery for `trusted`, the session and mode the in-process
    /// chat runtime owns, and hands back the pass's staged effects once. Only the daemon's own
    /// lifecycle port calls it: no route, header or payload field reaches it. A binding without
    /// a lifecycle route runs the delivery as any other and stages nothing.
    fn execute_lifecycle(
        &self,
        delivery: AdmittedDelivery,
        _trusted: LifecycleIdentity,
    ) -> BoxFut<'_, Result<LifecycleRun, AdapterExecutionError>> {
        let run = self.execute(delivery);
        Box::pin(async move {
            run.await.map(|outcome| LifecycleRun {
                outcome,
                staged: None,
                plan_write: None,
            })
        })
    }
}

/// Explicit dormant binding. No adapter execution service is available.
pub struct UnboundAdapterExecution;

impl AdapterExecution for UnboundAdapterExecution {
    fn execute(
        &self,
        _delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        Box::pin(async {
            Err(AdapterExecutionError::Unavailable {
                message: "adapter execution is not bound".to_owned(),
            })
        })
    }
}

/// The context extension that carries the bound port; an absent handle reads as Unbound.
#[derive(Clone)]
pub struct AdapterExecutionPort(pub Arc<dyn AdapterExecution>);
