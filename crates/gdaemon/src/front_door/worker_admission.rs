//! Admission for one Rust-managed worker generation.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::http::{HeaderMap, Method, header::UPGRADE};
use gobby_core::recovery_step::RecoverySlot;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{OwnedRwLockReadGuard, RwLock, RwLockWriteGuard, watch};
use tokio::time::{Instant, timeout_at};

const HOOK_EXECUTE: &str = "/api/hooks/execute";
const HOOK_REPLAY: &str = "x-gobby-hook-replay";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AdmissionState {
    #[default]
    Unbound,
    Pending,
    Sealed {
        complete: bool,
    },
    /// A hold slot succeeded; public admission still waits for the supervisor's attachment.
    ReadyToServe,
    Open,
}

#[derive(Clone, Copy, Debug)]
pub struct Admission {
    pub generation: u64,
    pub state: AdmissionState,
    pub failing_slot: Option<RecoverySlot>,
    pub incomplete_generations: u64,
    /// Whether a worker that reached Open may still be alive. It starts true, since nothing
    /// proves a worker opened by an earlier supervisor process is gone, survives every reset,
    /// and clears only when this supervisor observes the exit of the worker it opened.
    pub opened_worker_live: bool,
    /// The generation whose worker this supervisor opened, until that worker's exit is seen.
    opened_generation: Option<u64>,
    retired: bool,
    // Survives the committed stop's close and replacement startup until admission opens.
    shutdown_committed: bool,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            generation: 0,
            state: AdmissionState::Unbound,
            failing_slot: None,
            incomplete_generations: 0,
            opened_worker_live: true,
            opened_generation: None,
            retired: false,
            shutdown_committed: false,
        }
    }
}

impl Admission {
    fn is_open(self) -> bool {
        self.state == AdmissionState::Open
    }

    fn open_worker(self, generation: u64) -> bool {
        self.generation == generation
            && self.is_open()
            && self.opened_generation == Some(generation)
    }

    fn retires_on_same_generation_reset(self) -> bool {
        self.retired || self.state != AdmissionState::Unbound
    }

    pub(crate) fn report(self) -> Value {
        let state = match self.state {
            AdmissionState::Unbound => "unbound",
            AdmissionState::Pending => "pending",
            AdmissionState::Sealed { .. } | AdmissionState::ReadyToServe => "sealed",
            AdmissionState::Open => "open",
        };
        json!({
            "generation": self.generation,
            "state": state,
            "failing_slot": self.failing_slot.map(RecoverySlot::name),
            "incomplete_generations": self.incomplete_generations,
            "opened_worker_live": self.opened_worker_live,
        })
    }
}

/// Read access to the generation seen by the front-door gate.
#[derive(Clone, Debug)]
pub struct AdmissionHandle(watch::Receiver<Admission>, Arc<InteractionCommits>);

/// The requested generation ended before the waiter could observe it open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superseded;

impl AdmissionHandle {
    #[cfg(test)]
    pub(crate) async fn lock_interaction_finalization(
        &self,
    ) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.1.gate.write().await
    }

    pub fn snapshot(&self) -> Admission {
        *self.0.borrow()
    }

    pub fn is_open(&self) -> bool {
        self.snapshot().is_open()
    }

    pub async fn wait_open(&self, generation: u64) -> Result<(), Superseded> {
        let mut rx = self.0.clone();
        let state = rx
            .wait_for(|state| state.generation != generation || state.retired || state.is_open())
            .await
            .map_err(|_| Superseded)?;
        if state.generation == generation && state.is_open() {
            Ok(())
        } else {
            Err(Superseded)
        }
    }
}

#[derive(Clone)]
pub struct AdmissionWriter(watch::Sender<Admission>, Arc<InteractionCommits>);

#[derive(Debug, Default)]
struct InteractionCommits {
    closed_through: AtomicU64,
    gate: Arc<RwLock<()>>,
}

impl AdmissionWriter {
    pub(crate) fn new() -> (Self, AdmissionHandle) {
        let (tx, rx) = watch::channel(Admission::default());
        let commits = Arc::new(InteractionCommits::default());
        (Self(tx, Arc::clone(&commits)), AdmissionHandle(rx, commits))
    }

    pub(crate) fn handle(&self) -> AdmissionHandle {
        AdmissionHandle(self.0.subscribe(), Arc::clone(&self.1))
    }

    pub(crate) fn commit_stop(&self) {
        self.0.send_modify(|state| state.shutdown_committed = true);
    }

    pub(crate) fn reset(&self, generation: u64) {
        self.close_for_reset(generation);
        self.transition(move |writer| writer.publish_reset(generation));
    }

    pub(crate) async fn reset_after_commits(&self, generation: u64, deadline: Instant) {
        self.close_for_reset(generation);
        let _exclusive = self.exclusive_until(deadline).await;
        self.publish_reset(generation);
    }

    pub(crate) fn close_interaction_finalization(&self, generation: u64) {
        self.1
            .closed_through
            .fetch_max(generation, Ordering::SeqCst);
    }

    fn close_for_reset(&self, generation: u64) {
        let current = *self.0.borrow();
        if generation > current.generation
            || (generation == current.generation && current.retires_on_same_generation_reset())
        {
            self.close_interaction_finalization(current.generation);
        }
    }

    fn transition(&self, publish: impl FnOnce(&Self) + Send + 'static) {
        if let Ok(_exclusive) = self.1.gate.try_write() {
            publish(self);
        } else {
            let writer = self.clone();
            let deadline = Instant::now() + crate::lifecycle::stop::budget::TEARDOWN_END;
            tokio::spawn(async move {
                let _exclusive = writer.exclusive_until(deadline).await;
                publish(&writer);
            });
        }
    }

    async fn exclusive_until(&self, deadline: Instant) -> Option<RwLockWriteGuard<'_, ()>> {
        match timeout_at(deadline, self.1.gate.write()).await {
            Ok(permit) if Instant::now() < deadline => Some(permit),
            _ => {
                // Withdraw interaction finalization before publishing retirement without a permit.
                self.close_interaction_finalization(u64::MAX);
                tracing::warn!(target: "gobby.lifecycle", "interaction finalization did not drain before retirement cutoff");
                None
            }
        }
    }

    fn publish_reset(&self, generation: u64) {
        self.0.send_if_modified(|state| {
            if generation < state.generation {
                return false;
            }
            let retired =
                generation == state.generation && state.retires_on_same_generation_reset();
            if generation > state.generation || retired {
                // A deferred reset may see a different state than the early latch did.
                self.close_interaction_finalization(state.generation);
            }
            *state = Admission {
                generation,
                state: AdmissionState::Unbound,
                retired,
                ..*state
            };
            true
        });
    }

    pub(crate) fn bound(&self, generation: u64) {
        self.0.send_if_modified(|state| {
            if state.generation != generation
                || state.retired
                || state.state != AdmissionState::Unbound
            {
                return false;
            }
            state.state = AdmissionState::Pending;
            true
        });
    }

    pub(crate) fn carry_set(&self, generation: u64, complete: bool, cause: Option<RecoverySlot>) {
        let mut failure = None;
        self.0.send_if_modified(|state| {
            if state.generation != generation || state.state != AdmissionState::Pending {
                return false;
            }
            state.state = AdmissionState::Sealed { complete };
            if !complete {
                state.failing_slot = cause;
                state.incomplete_generations = state.incomplete_generations.saturating_add(1);
                failure = Some(*state);
            }
            true
        });
        if let Some(failure) = failure {
            tracing::error!(
                target: "gobby.lifecycle",
                generation,
                failing_slot = failure.failing_slot.map_or("unknown", RecoverySlot::name),
                incomplete_generations = failure.incomplete_generations,
                "worker admission sealed: hook replay barrier is incomplete"
            );
        }
    }

    /// Returns true only for the first qualifying hold slot in this generation.
    pub(crate) fn slot_ok(&self, generation: u64, slot: RecoverySlot) -> bool {
        if !matches!(
            slot,
            RecoverySlot::DeadHandoffResume
                | RecoverySlot::WakeReplayOpen
                | RecoverySlot::CompletionSubscriberRecovery
                | RecoverySlot::PipelineRecovery
        ) {
            return false;
        }
        self.0.send_if_modified(|state| {
            if state.generation != generation
                || state.state != (AdmissionState::Sealed { complete: true })
            {
                return false;
            }
            state.state = AdmissionState::ReadyToServe;
            true
        })
    }

    /// Publish public admission after the worker can receive requests from the front door.
    pub(crate) fn worker_serving(&self, generation: u64) -> bool {
        self.0.send_if_modified(|state| {
            if state.generation != generation || state.state != AdmissionState::ReadyToServe {
                return false;
            }
            state.state = AdmissionState::Open;
            state.failing_slot = None;
            state.incomplete_generations = 0;
            state.opened_worker_live = true;
            state.opened_generation = Some(generation);
            state.shutdown_committed = false;
            true
        })
    }

    /// The supervisor reaped the worker of `generation`. Only the exit of the worker this
    /// supervisor opened clears `opened_worker_live`; any other exit leaves it as it is.
    pub(crate) fn worker_exited(&self, generation: u64) {
        if self.0.borrow().opened_generation != Some(generation) {
            return;
        }
        self.1
            .closed_through
            .fetch_max(generation, Ordering::SeqCst);
        self.transition(move |writer| {
            writer.0.send_if_modified(|state| {
                if state.opened_generation != Some(generation) {
                    return false;
                }
                state.opened_generation = None;
                state.opened_worker_live = false;
                true
            });
        });
    }
}

/// The generation a gate decision was made under, carried to the leg it admitted.
///
/// Every spawn resets the watch to its new generation before the worker starts, so while the
/// generation is unchanged and not retired, the only worker that can hold the target address
/// is the one the decision admitted. A leg connected after that stops holding may have reached
/// a later worker, which the decision never admitted.
#[derive(Clone, Debug)]
pub(crate) struct LegFence {
    handle: AdmissionHandle,
    generation: u64,
}

impl LegFence {
    pub(super) fn capture(handle: &AdmissionHandle) -> Self {
        Self {
            handle: handle.clone(),
            generation: handle.snapshot().generation,
        }
    }

    pub(crate) fn allows_interaction(&self) -> bool {
        let now = self.handle.snapshot();
        now.generation == self.generation
            && now.is_open()
            && now.opened_worker_live
            && self.generation > self.handle.1.closed_through.load(Ordering::SeqCst)
    }

    pub(crate) async fn finalize_interaction(
        &self,
        deadline: Instant,
    ) -> Option<OwnedRwLockReadGuard<()>> {
        let permit = timeout_at(deadline, Arc::clone(&self.handle.1.gate).read_owned())
            .await
            .ok()?;
        self.allows_interaction().then_some(permit)
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether the admitted generation's worker is still the one at the target.
    pub(crate) fn holds(&self) -> bool {
        let now = self.handle.snapshot();
        now.generation == self.generation && now.state != AdmissionState::Unbound
    }
}

/// Connects a worker leg admitted under `fence`, refusing it when the admitted generation
/// ended before the connection was made.
pub(crate) async fn connect_leg(
    target: SocketAddr,
    fence: Option<&LegFence>,
) -> io::Result<TcpStream> {
    let stream = TcpStream::connect(target).await?;
    if fence.is_some_and(|fence| !fence.holds()) {
        return Err(generation_ended());
    }
    Ok(stream)
}

/// The connect error for a leg whose admitted generation ended before it connected.
pub(crate) fn generation_ended() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionRefused,
        "the admitted worker generation ended before the leg connected",
    )
}

/// The single worker-leg predicate. Paths come from `Uri::path` before any decoding. An
/// admitted request gets the fence its leg must hold, or `None` when no watch gates the door.
pub(crate) fn admit(
    handle: Option<&AdmissionHandle>,
    method: &Method,
    raw_path: &str,
    headers: &HeaderMap,
) -> Result<Option<LegFence>, Admission> {
    let Some(handle) = handle else {
        return Ok(None);
    };
    let snapshot = handle.snapshot();
    check_admission(snapshot, method, raw_path, headers)?;
    Ok(Some(LegFence {
        handle: handle.clone(),
        generation: snapshot.generation,
    }))
}

fn check_admission(
    snapshot: Admission,
    method: &Method,
    raw_path: &str,
    headers: &HeaderMap,
) -> Result<(), Admission> {
    if snapshot.is_open() {
        return Ok(());
    }
    if snapshot.state == AdmissionState::Unbound || headers.contains_key(UPGRADE) {
        return Err(snapshot);
    }
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Ok(());
    }
    if snapshot.state == AdmissionState::Pending
        && *method == Method::POST
        && raw_path == HOOK_EXECUTE
    {
        let mut marker = headers.get_all(HOOK_REPLAY).iter();
        if marker.next().is_some_and(|value| value.as_bytes() == b"1") && marker.next().is_none() {
            return Ok(());
        }
    }
    Err(snapshot)
}

/// Live worker-form hook execution is unavailable from committed close until Open.
pub(super) fn hook_shutdown_gap(
    handle: Option<&AdmissionHandle>,
    method: &Method,
    raw_path: &str,
    headers: &HeaderMap,
) -> bool {
    *method == Method::POST
        && raw_path == HOOK_EXECUTE
        && !headers.contains_key(HOOK_REPLAY)
        && !headers.contains_key(UPGRADE)
        && handle.is_some_and(|handle| {
            let snapshot = handle.snapshot();
            snapshot.shutdown_committed && !snapshot.open_worker(snapshot.generation)
        })
}

/// The hooks family's Native gate: its rows answer only a request a forward to the worker
/// would admit, and refuse the rest with the forward's own 503. Hook ingress opens no worker
/// leg, so only the decision applies. Like the forward's gate it reads the raw path and
/// follows front-door authentication, and it precedes the family's admission, the body and
/// any session check.
pub(crate) fn hooks_refusal(
    state: &super::FrontDoorState,
    family: &str,
    method: &Method,
    raw_path: &str,
    headers: &HeaderMap,
) -> Option<axum::http::Response<axum::body::Body>> {
    hooks_admission(state, family, method, raw_path, headers)
        .err()
        .map(|_| state.backend_unavailable())
}

pub(super) fn hooks_admission(
    state: &super::FrontDoorState,
    family: &str,
    method: &Method,
    raw_path: &str,
    headers: &HeaderMap,
) -> Result<Option<gobby_ingress::adapter_execution::OpenHookAdmission>, Admission> {
    use gobby_ingress::adapter_execution::OpenHookAdmission;

    if family != gobby_ingress::family::HOOKS_FAMILY {
        return Ok(None);
    }
    let Some(handle) = state.admission.as_ref() else {
        return Ok(Some(OpenHookAdmission::Ungated));
    };
    let snapshot = handle.snapshot();
    check_admission(snapshot, method, raw_path, headers)?;
    Ok(snapshot
        .is_open()
        .then_some(OpenHookAdmission::Generation(snapshot.generation)))
}
